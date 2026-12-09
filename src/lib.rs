#![warn(rustdoc::broken_intra_doc_links)]
#![warn(missing_docs)]
#![doc = include_str!("../README.md")]
//!
//! # Initialization
//!
//! Call [`init()`] once per worker, before the first spawn, from your module's
//! `init_process` handler. See [`init()`] for why this is required and a wiring example.
//!
//! # Spawning tasks
//!
//! Most users will want `use ngx_tickle::prelude::*;` to bring the common items into
//! scope.
//!
//! Two complementary APIs:
//!
//! - [`crate::RequestSpawn::spawn()`] — `request.spawn(handler)` for *request-bound* tasks. The
//!   handler may borrow `&mut Request` directly, no unsafe `'static` lift required. The task is
//!   anchored in the request pool and cancelled at request teardown. This is the recommended entry
//!   point for in-request async work, including from sync `http_request_handler!` bodies.
//!   See the [trait docs](crate::RequestSpawn) for usage patterns and examples.
//!
//! - [`crate::spawn()`] — top-level spawn. Returns a [`crate::Task<T>`] handle. The future must be
//!   `'static`. Use this for background work that outlives the originating request
//!   (e.g. caches set up from `init_process`), or for futures that don't need to
//!   borrow request data.
//!
//! # Tokio integration
//!
//! Many useful async crates ([`reqwest`], [`hyper`], …) expect a [`tokio`] runtime to
//! be available. ngx-tickle's executor is not tokio, so you have to bring tokio context
//! in. There are two common approaches:
//!
//! ## async-compat
//!
//! [`async-compat`] transparently provides [`tokio`] and [`futures`] contexts, letting
//! you use crates that expect either directly. Note that it provides these *runtimes*,
//! without using their *executors*. All futures are still polled on the ngx-tickle
//! executor, on the nginx main thread.
//!
//! ### Advantages
//!
//! - easier to use; just wrap your future via `Compat::new(fut)` or `fut.compat()`
//!   (both from [`async-compat`]).
//!
//! ### Disadvantages
//!
//! - compute-heavy tasks block nginx and can starve its I/O.
//!
//! ## Sidecar runtime
//!
//! Run I/O or CPU-bound work on a separate [`tokio`] runtime, then process results back
//! on the main thread.
//!
//! ### Advantages
//!
//! - more control.
//! - allows running compute-intensive tasks off-main-thread, concurrently with nginx.
//!
//! ### Disadvantages
//!
//! - more complexity.
//! - sidecar futures can't be `!Send` and can't reference nginx-owned data; you have to
//!   copy data in and copy results out.
//!
//! Both approaches (and a combination of the two) are demonstrated in the [`compat`
//! example]. The sidecar pattern alone is shown in the [`sidecar` example].
//!
//! If unsure, start with [`async-compat`].
//!
//! # Fairness
//!
//! Runnables are drained from the wakeup queue in bounded batches (default 8,
//! configurable via [`set_batch_size`]). This ensures nginx's own
//! I/O events don't starve when async tasks produce wakeups in quick succession, but sets an upper
//! limit for the amount of "tickle coalescing" that can be done.
//!
//! Tickle coalescing avoids an eventfd/self-pipe write when notifying nginx is not necessary, and
//! keeps the scheduling syscall-free.
//!
//! See the [`yielding` example](https://github.com/pschyska/ngx-tickle/blob/main/examples/yielding.rs)
//! for a demonstration.
//!
//! # Feature flags
//!
//! | Feature | Default | Description |
//! |---------|---------|-------------|
//! | `selfpipe` | no | Force the self-pipe notify mechanism (instead of `eventfd` on Linux) |
//!
//! [`sidecar` example]: https://github.com/pschyska/ngx-tickle/blob/main/examples/sidecar.rs
//! [`futures`]: https://docs.rs/futures/latest/futures/
//! [`reqwest`]: https://docs.rs/reqwest/latest/reqwest/
//! [`hyper`]: https://docs.rs/hyper/latest/hyper/
//! [`compat` example]: https://github.com/pschyska/ngx-tickle/blob/main/examples/compat.rs
//! [`yielding` example]: https://github.com/pschyska/ngx-tickle/blob/main/examples/yielding.rs

mod anchor;
mod finalize;
pub use finalize::finalize_request;
mod notify;
mod spawn;
pub use spawn::{RequestSpawn, RequestTask, Task, set_batch_size, spawn};
pub mod prelude;

/// Initialize ngx-tickle for the current worker process.
///
/// Call this **once per worker, before the first [`spawn()`] / [`RequestSpawn::spawn()`]**,
/// from your module's `init_process` handler. nginx runs `init_process` on the worker's
/// main thread right after `fork()` — the only safe place to register ngx-tickle's wakeup
/// fd (an `eventfd`, or a self-pipe) on *this* worker's event loop.
///
/// Once `init()` has run, spawning Tasks (and consuming Wakers) is safe from any thread.
///
/// # Example
///
/// ```ignore
/// use ngx::core::Status;
/// use ngx::ffi::{ngx_cycle_t, ngx_int_t, ngx_module_t};
///
/// extern "C" fn init_process(_cycle: *mut ngx_cycle_t) -> ngx_int_t {
///     ngx_tickle::init();
///     Status::NGX_OK.into()
/// }
///
/// #[used]
/// #[allow(non_upper_case_globals)]
/// pub static mut ngx_http_your_module: ngx_module_t = ngx_module_t {
///     init_process: Some(init_process),
///     // … the rest of your module definition …
///     ..ngx_module_t::default()
/// };
/// ```
pub fn init() {
    let process = unsafe { nginx_sys::ngx_process } as u32;
    if !matches!(
        process,
        nginx_sys::NGX_PROCESS_SINGLE | nginx_sys::NGX_PROCESS_WORKER
    ) {
        crate::tickle_abort!(
            "tickle: ngx_tickle::init() must be called from a worker process (your module's init_process); ngx_process={process}"
        );
    }
    notify::init();
}

macro_rules! tickle_abort {
    ($($arg:tt)+ ) => {{
        ::ngx::ngx_log_error!(::nginx_sys::NGX_LOG_ALERT, ::ngx::log::ngx_cycle_log().as_ptr(), $($arg)+);
        unsafe { ::libc::abort() }
    }}
}
pub(crate) use tickle_abort;
