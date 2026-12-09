//! Storage for the future of a request-bound task.
//!
//! `async_task` drops the future of a cancelled task lazily: dropping the `Task` handle of a
//! suspended task only marks it closed and schedules it once more, and the future goes when the
//! executor gets to that runnable. For a task tied to an nginx request that is too late, the
//! request pool is gone by then.
//!
//! So the future does not live in the task. It lives in a [`Slot`] that the pool owns, and the
//! task runs an [`Anchored`] that polls through a pointer to it. Dropping the slot drops the
//! future on the spot; a closed task is never polled again, so the pointer is not followed after
//! that.

use std::cell::Cell;
use std::future::Future;
use std::mem;
use std::pin::Pin;
use std::ptr;
use std::task::{Context, Poll};

type BoxFuture<T> = Pin<Box<dyn Future<Output = T>>>;

pub(crate) struct Slot<T> {
    fut: Option<BoxFuture<T>>,
    // Set while a poll runs, null otherwise. Points at the poller's `orphaned` flag, which is
    // how the slot tells that poll it is gone.
    polling: *const Cell<bool>,
    cancelled: bool,
}

impl<T> Slot<T> {
    /// # Safety
    ///
    /// The slot must be dropped, or [`cancel`](Self::cancel)led, before anything `fut` borrows
    /// goes away.
    pub(crate) unsafe fn new<'a>(fut: impl Future<Output = T> + 'a) -> Self {
        let fut: Pin<Box<dyn Future<Output = T> + 'a>> = Box::pin(fut);
        Slot {
            fut: Some(unsafe {
                mem::transmute::<Pin<Box<dyn Future<Output = T> + 'a>>, BoxFuture<T>>(fut)
            }),
            polling: ptr::null(),
            cancelled: false,
        }
    }

    /// Drop the future now. Called from inside its own poll, it is dropped when that poll returns.
    pub(crate) fn cancel(&mut self) {
        self.cancelled = true;
        self.fut = None;
    }
}

impl<T> Drop for Slot<T> {
    fn drop(&mut self) {
        // `as_ref()` on a null pointer is `None`: no poll is running. Otherwise the slot is
        // being dropped from inside the future's own poll, which has the future and keeps it.
        if let Some(orphaned) = unsafe { self.polling.as_ref() } {
            orphaned.set(true);
        }
    }
}

pub(crate) struct Anchored<T> {
    slot: *mut Slot<T>,
    orphaned: Cell<bool>,
}

impl<T> Anchored<T> {
    /// # Safety
    ///
    /// The task running this future must be closed (its `Task` dropped or cancelled) before
    /// `slot` is freed, unless that happens from inside the poll.
    pub(crate) unsafe fn new(slot: *mut Slot<T>) -> Self {
        Anchored {
            slot,
            orphaned: Cell::new(false),
        }
    }
}

impl<T> Future for Anchored<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let this = self.get_mut();
        let slot = this.slot;

        // SAFETY: this task is not closed, or it would not be polled, so the slot is alive.
        let Some(mut fut) = (unsafe { (*slot).fut.take() }) else {
            return Poll::Pending;
        };
        unsafe { (*slot).polling = &this.orphaned };

        let result = fut.as_mut().poll(cx);

        if this.orphaned.get() {
            // The slot was dropped during the poll, which closed the task.
            return Poll::Pending;
        }
        // SAFETY: not orphaned, so the slot is still alive.
        unsafe {
            (*slot).polling = ptr::null();
            if result.is_pending() && !(*slot).cancelled {
                (*slot).fut = Some(fut);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::future::pending;
    use std::rc::Rc;

    use async_task::{Runnable, Task};

    use super::*;

    #[derive(Default)]
    struct Queue(RefCell<Vec<Runnable>>);

    impl Queue {
        fn run(&self) {
            loop {
                let Some(runnable) = self.0.borrow_mut().pop() else {
                    break;
                };
                runnable.run();
            }
        }
    }

    /// When the probe was dropped, relative to the pool it stands next to.
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    enum Dropped {
        #[default]
        NotYet,
        WhilePoolAlive,
        AfterPoolFreed,
    }

    /// Stands in for a request pool: `alive` until it is "freed".
    #[derive(Clone, Default)]
    struct Pool {
        alive: Rc<Cell<bool>>,
        probe: Rc<Cell<Dropped>>,
    }

    /// Stands in for something a future owns that reaches into the pool when dropped.
    struct Probe(Pool);

    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.probe.set(if self.0.alive.get() {
                Dropped::WhilePoolAlive
            } else {
                Dropped::AfterPoolFreed
            });
        }
    }

    impl Pool {
        fn new() -> Self {
            let pool = Pool::default();
            pool.alive.set(true);
            pool
        }

        fn probe(&self) -> Probe {
            Probe(self.clone())
        }

        fn dropped(&self) -> Dropped {
            self.probe.get()
        }
    }

    fn spawn<T: 'static>(
        queue: &Rc<Queue>,
        fut: impl Future<Output = T> + 'static,
    ) -> (*mut Slot<T>, Task<T>) {
        let slot = Box::into_raw(Box::new(unsafe { Slot::new(fut) }));
        let queue = queue.clone();
        let schedule = move |runnable| queue.0.borrow_mut().push(runnable);
        let (runnable, task) =
            unsafe { async_task::spawn_unchecked(Anchored::new(slot), schedule) };
        runnable.schedule();
        (slot, task)
    }

    /// What `ngx_destroy_pool` does: cleanups in reverse order of allocation, then the memory.
    fn destroy<T>(pool: &Pool, slot: *mut Slot<T>, task: Task<T>) {
        drop(task);
        drop(unsafe { Box::from_raw(slot) });
        pool.alive.set(false);
    }

    /// Why this module exists: a suspended future that lives in the task itself outlives the
    /// drop of its `Task`.
    #[test]
    fn async_task_alone_drops_a_suspended_future_late() {
        let queue = Rc::new(Queue::default());
        let pool = Pool::new();
        let probe = pool.probe();
        let schedule = {
            let queue = queue.clone();
            move |runnable| queue.0.borrow_mut().push(runnable)
        };
        let (runnable, task) = unsafe {
            async_task::spawn_unchecked(
                async move {
                    let _probe = probe;
                    pending::<()>().await
                },
                schedule,
            )
        };
        runnable.schedule();
        queue.run();

        drop(task);
        pool.alive.set(false);
        assert_eq!(pool.dropped(), Dropped::NotYet);
        queue.run();
        assert_eq!(pool.dropped(), Dropped::AfterPoolFreed);
    }

    #[test]
    fn suspended_future_is_dropped_with_the_pool() {
        let queue = Rc::new(Queue::default());
        let pool = Pool::new();
        let probe = pool.probe();
        let (slot, task) = spawn(&queue, async move {
            let _probe = probe;
            pending::<()>().await
        });
        queue.run();
        assert_eq!(pool.dropped(), Dropped::NotYet);

        destroy(&pool, slot, task);
        assert_eq!(pool.dropped(), Dropped::WhilePoolAlive);
        // the closed task is still in the queue; running it must not reach for the slot
        queue.run();
    }

    #[test]
    fn unpolled_future_is_dropped_with_the_pool() {
        let queue = Rc::new(Queue::default());
        let pool = Pool::new();
        let probe = pool.probe();
        let (slot, task) = spawn(&queue, async move {
            let _probe = probe;
        });

        destroy(&pool, slot, task);
        assert_eq!(pool.dropped(), Dropped::WhilePoolAlive);
        queue.run();
    }

    #[test]
    fn output_is_delivered() {
        let queue = Rc::new(Queue::default());
        let pool = Pool::new();
        let probe = pool.probe();
        let (slot, mut task) = spawn(&queue, async move {
            let _probe = probe;
            7
        });
        queue.run();
        assert_eq!(pool.dropped(), Dropped::WhilePoolAlive);

        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert_eq!(Pin::new(&mut task).poll(&mut cx), Poll::Ready(7));
        destroy(&pool, slot, task);
    }

    #[test]
    fn cancel_drops_the_future_at_once() {
        let queue = Rc::new(Queue::default());
        let pool = Pool::new();
        let probe = pool.probe();
        let (slot, task) = spawn(&queue, async move {
            let _probe = probe;
            pending::<()>().await
        });
        queue.run();

        unsafe { (*slot).cancel() };
        assert_eq!(pool.dropped(), Dropped::WhilePoolAlive);
        destroy(&pool, slot, task);
        queue.run();
    }

    #[test]
    fn pool_destroyed_inside_the_poll_leaves_the_future_to_the_poll() {
        let queue = Rc::new(Queue::default());
        let pool = Pool::new();
        let probe = pool.probe();
        type Teardown = Box<dyn FnOnce()>;
        let teardown: Rc<RefCell<Option<Teardown>>> = Rc::default();

        let (slot, task) = spawn(&queue, {
            let teardown = teardown.clone();
            async move {
                let _probe = probe;
                let teardown = teardown.borrow_mut().take().expect("teardown");
                teardown();
                pending::<()>().await
            }
        });
        *teardown.borrow_mut() = Some(Box::new({
            let pool = pool.clone();
            move || destroy(&pool, slot, task)
        }));

        queue.run();
        // not dropped by the slot, but once its poll returned
        assert_eq!(pool.dropped(), Dropped::AfterPoolFreed);
    }
}
