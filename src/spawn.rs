use std::error::Error;
use std::fmt::Display;
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::task::{Context, Poll};

use async_task::Runnable;
/// Re-export of [`async_task::Task`]. Returned by [`spawn()`] as the handle for a
/// top-level task. For request-bound tasks see [`RequestTask`].
pub use async_task::Task;
use crossbeam_channel::{Receiver, Sender, unbounded};
use nginx_sys::{NGX_LOG_ALERT, ngx_event_t};
use ngx::http::Request;
use ngx::log::ngx_cycle_log;
use ngx::{ngx_log_debug, ngx_log_error};

use crate::anchor::{Anchored, Slot};
use crate::notify::*;

static BATCH_SIZE: AtomicU32 = AtomicU32::new(8);

/// Set the maximum number of runnables processed per wakeup. Higher values reduce
/// scheduling overhead at the cost of fairness with nginx's own I/O events.
///
/// Under saturation, the non-coalesced eventfd-write rate is at least `1/batch_size`
/// — one forced write per limit-hit drain. Below saturation, the rate is determined
/// by the workload's natural burst depth.
///
/// See also: [Fairness](`crate#fairness`)
///
/// Default: 8
pub fn set_batch_size(value: u32) {
    BATCH_SIZE.store(value, Ordering::Relaxed);
}

// `true` while a tickle is pending in nginx's event queue (we wrote to eventfd, the read event
// will fire and run `async_handler`).
static TICKLED: AtomicBool = AtomicBool::new(false);

pub(crate) extern "C" fn async_handler(_ev: *mut ngx_event_t) {
    on_tickled();
    // order matters: clearing TICKLED before ack'ing the eventfd would open a lost-wakeup window
    TICKLED.store(false, Ordering::Relaxed);

    let limit = BATCH_SIZE.load(Ordering::Relaxed);

    let scheduler = scheduler();

    if scheduler.rx.is_empty() {
        return;
    }
    let mut cnt = 0;
    while let Ok(r) = scheduler.rx.try_recv() {
        r.run();
        cnt += 1;
        if cnt >= limit {
            ngx_log_debug!(
                ngx_cycle_log().as_ptr(),
                "tickle: suspend processing after {limit} items"
            );
            // re-schedule ourselves
            tickle();
            return;
        }
    }
    ngx_log_debug!(ngx_cycle_log().as_ptr(), "tickle: processed {cnt} items");
}

struct Scheduler {
    rx: Receiver<Runnable>,
    tx: Sender<Runnable>,
}

impl Scheduler {
    fn new() -> Self {
        let (tx, rx) = unbounded();
        Scheduler { tx, rx }
    }
}

static SCHEDULER: OnceLock<Scheduler> = OnceLock::new();

fn scheduler() -> &'static Scheduler {
    SCHEDULER.get_or_init(Scheduler::new)
}

/// Always queue + tickle. Wakes never poll a task inline; runnables are drained from
/// the queue by `async_handler` on the nginx main thread. This avoids re-entrancy
/// hazards (e.g. a `Waker::wake()` invoked from inside another task's poll, while a
/// non-reentrant lock like `std::Mutex` is held — a common pattern in connection-pool
/// `Drop` impls).
fn schedule(runnable: Runnable) {
    if let Err(e) = scheduler().tx.send(runnable) {
        ngx_log_error!(
            NGX_LOG_ALERT,
            ngx_cycle_log().as_ptr(),
            "tickle: error scheduling Runnable: {e:?}"
        );
        return;
    }
    // Tickle coalescing: only the thread that flips `false → true` writes to eventfd; subsequent
    // schedules with TICKLED already `true` skip the syscall — nginx already has a pending event
    // that will drain the channel.
    if TICKLED
        .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        tickle();
    }
}

/// Spawn a top-level task on the nginx event loop. Returns a [`Task<T>`] handle.
///
/// The future must be `'static`. Use this for background work that outlives the
/// originating request (e.g. caches set up from `init_process`) or for futures that
/// don't need to borrow request data. For most in-request async work, prefer
/// [`RequestSpawn::spawn`] which handles request-bound lifetimes for you.
pub fn spawn<F, T>(future: F) -> Task<T>
where
    F: Future<Output = T> + 'static,
    T: 'static,
{
    ngx_log_debug!(ngx_cycle_log().as_ptr(), "tickle: spawning new task");
    let (runnable, task) = unsafe { async_task::spawn_unchecked(future, schedule) };
    runnable.schedule();
    task
}

#[derive(Debug)]
pub struct AllocationFailed;

impl Display for AllocationFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unable to allocate Task in request pool")
    }
}

impl Error for AllocationFailed {}

/// Spawn a request-bound task. The task is anchored in the request pool and is
/// cancelled when the request is torn down: its future is dropped by the pool's cleanup,
/// while the request and everything else in the pool is still valid.
///
/// Returns a `&mut RequestTask` handle that, while alive, holds the borrow of the
/// request — so you can't touch the request directly until the handle goes out of
/// scope, is awaited, or is cancelled.
///
/// Two intended usage patterns:
///
/// - **Main task (from a sync entry point)**: spawn from `http_request_handler!` and
///   ignore the handle. The task continues running, anchored in the pool, and tears
///   down with the request.
/// - **Subtask (from inside another task)**: await the handle for the result, or call
///   [`RequestTask::cancel`] to abort early.
///
/// Returns `Err(AllocationFailed)` only if the request pool refuses to register the
/// cleanup (effectively OOM).
///
/// # Examples
///
/// ```ignore
/// async fn handler(req: &mut Request) -> Status { Status::NGX_OK }
///
/// // Main task: ignore the handle, return NGX_AGAIN.
/// http_request_handler!(my_handler, |request: &mut http::Request| {
///     if request.spawn(handler).is_err() {
///         return Status::NGX_ERROR;
///     }
///     Status::NGX_AGAIN
/// });
///
/// // Subtask: await for the result.
/// async fn outer(request: &mut Request) {
///     let result = request.spawn(handler).unwrap().await;
/// }
/// ```
///
/// # Notes
///
/// Pool cleanups run LIFO, so the future is dropped after everything that registered a
/// cleanup later than the spawn, such as a value the task itself put into the pool with
/// `Pool::allocate`. A `Drop` of something the future owns must not reach into those.
/// References into the pool, and collections that use the pool as their allocator, are fine.
///
/// Do not tear the request down from inside its own task (a direct
/// `ngx_http_finalize_request` that frees the request): the future is then dropped only
/// once its poll returns, after the pool is gone. Use [`finalize_request`](crate::finalize_request).
pub trait RequestSpawn {
    /// Spawn a request-bound task. See the [trait docs](RequestSpawn) for usage
    /// patterns and lifetime semantics.
    fn spawn<F, T>(&mut self, f: F) -> Result<&mut RequestTask<T>, AllocationFailed>
    where
        F: AsyncFnOnce(&mut Self) -> T;
}

impl RequestSpawn for Request {
    fn spawn<F, T>(&mut self, f: F) -> Result<&mut RequestTask<T>, AllocationFailed>
    where
        F: AsyncFnOnce(&mut Self) -> T,
    {
        ngx_log_debug!(
            ngx_cycle_log().as_ptr(),
            "tickle: spawning new request-bound task"
        );
        let pool = self.pool();
        // The future lives in the pool, not in the task: pool cleanup drops it while the request
        // is still there. See `anchor`.
        // SAFETY: whatever the future borrows of the request lives in the pool the slot is in.
        let slot = pool.allocate(unsafe { Slot::new(f(self)) });
        if slot.is_null() {
            return Err(AllocationFailed);
        }
        // SAFETY: the handle is allocated after the slot, so its cleanup runs first and closes
        // the task before the slot is dropped.
        let (runnable, task) =
            unsafe { async_task::spawn_unchecked(Anchored::new(slot), schedule) };
        let handle = pool.allocate(RequestTask {
            task: Some(task),
            slot,
        });
        if handle.is_null() {
            unsafe { (*slot).cancel() };
            return Err(AllocationFailed);
        }
        runnable.schedule();
        Ok(unsafe { &mut *handle })
    }
}

/// Handle to a request-bound task spawned via [`RequestSpawn::spawn`].
///
/// While the handle (`&mut RequestTask`) is in scope, it holds the borrow of the
/// request — visible to the type system through the lifetime on the reference. The
/// request cannot be touched directly until the handle goes out of scope.
///
/// Dropping the handle (letting it go out of scope) does **not** cancel the task:
/// the `RequestTask` value lives in the request pool. The task either runs to
/// completion or is cancelled at request teardown. To cancel earlier, use
/// [`cancel`](Self::cancel).
pub struct RequestTask<T> {
    // `Option` so that `cancel(&mut self)` can move the `Task` out by value
    // (`Task::cancel` consumes self) without leaving the field in a moved-out
    // state that would be double-dropped. Niche-optimized: same size as `Task<T>`.
    task: Option<Task<T>>,
    slot: *mut Slot<T>,
}

// `async_task::Task` is a small handle (a `NonNull` plus phantoms), not a state
// machine — `Unpin`. We forward that.
impl<T> Unpin for RequestTask<T> {}

impl<T> RequestTask<T> {
    /// `true` once the task has completed or been cancelled.
    pub fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(Task::is_finished)
    }

    /// Cancel the task. Returns the output if it happened to complete before the
    /// cancellation took effect. After this returns, awaiting the handle panics.
    pub async fn cancel(&mut self) -> Option<T> {
        match self.task.take() {
            Some(t) => {
                // SAFETY: the slot is in the same pool as this handle
                unsafe { (*self.slot).cancel() };
                t.cancel().await
            }
            None => None,
        }
    }
}

impl<T> Future for RequestTask<T> {
    type Output = T;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let task = self
            .get_mut()
            .task
            .as_mut()
            .expect("RequestTask polled after cancel");
        Pin::new(task).poll(cx)
    }
}
