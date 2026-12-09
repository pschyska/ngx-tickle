# Changelog

## [unreleased]

## [0.3.1]

### Fixed
- `request.spawn`: the future of a task that is still suspended when its request is torn down
  is now dropped by the request pool's cleanup. It used to be dropped later, from the run
  queue, after the pool was freed; a future that owned a pool-backed value (e.g. a collection
  using the pool as its allocator) then touched freed memory in `Drop`. The same applies to
  `RequestTask::cancel`, which now drops the future before it returns.

## [0.3.0]

### Changed
- **BREAKING:** `ngx_tickle::init()` is now mandatory — call it once per worker from your
  module's `init_process`, before the first `spawn()`/`request.spawn()`. The scheduler no
  longer initializes lazily on first use, which could register its wakeup fd from the
  wrong process (a pre-`fork()` spawn in the master) or from a secondary thread. See the
  `init()` docs for the wiring.

### Fixed
- selfpipe: use `pipe`/`fcntl`, as `pipe2` is not available on osx
- don't panic!, abort instead

## [0.2.5]

### Added
- benchmark harness and report pipeline

### Changed
- rename set_max_runnables_per_wakeup to batch_size for clarity

## [0.2.4]

### Fixed
- use-after-free in `finalize_request`: capture `request->connection` before
  `ngx_http_finalize_request`

## [0.2.3]

### Fixed
- close a lost-wakeup window introduced by tickle coalescing

## [0.2.2]

### Added
- tickle coalescing: avoid notify if none is necessary, because the async_handler is
  already pending

### Fixed
- recursive-poll self-deadlock when a future invokes a `Waker` for another task while
  holding a non-reentrant lock (e.g. `std::Mutex` inside hyper's connection pool, via
  `Pooled<T>::drop`). The scheduler now always queues; runnables are never polled
  inline as a side effect of another task's wake. Matches tokio's executor behavior.

## [0.2.1]

### Added
- `RequestSpawn` trait for request-bound async tasks ([#7](https://github.com/pschyska/ngx-tickle/pull/7))
- `prelude` module for convenience re-exports

### Fixed
- missing call to `ngx_http_run_posted_requests` in `finalize_request`,
  which could leave the request pool un-destroyed after some error paths

## [0.2.0]

### Added
- selfpipe notify module for non-Linux targets (can be forced with feature `selfpipe`)
- C wrapper to expand macros: `ngx_add_event()`
- docs and surrounding machinery, “docs” CI workflow
- ”compat” example

### Changed
- limit maximum number of runnables processed per wakeup, default: 8, configurable with
  `set_max_runnables_per_wakeup()`
- bump dependencies and devShell
- use `eventfd_{read,write}()` instead `libc::read()`

### Removed
- `vendored` feature; there is no need to proxy `ngx/vendored`

## [0.1.0]

### Added

- Initial public release of spawn(), Scheduler and eventfd notify implementation

[unreleased]: https://github.com/pschyska/ngx-tickle/compare/0.3.1...HEAD
[0.3.1]: https://github.com/pschyska/ngx-tickle/compare/0.3.0...0.3.1
[0.3.0]: https://github.com/pschyska/ngx-tickle/compare/0.2.5...0.3.0
[0.2.5]: https://github.com/pschyska/ngx-tickle/compare/0.2.4...0.2.5
[0.2.4]: https://github.com/pschyska/ngx-tickle/compare/0.2.3...0.2.4
[0.2.3]: https://github.com/pschyska/ngx-tickle/compare/0.2.2...0.2.3
[0.2.2]: https://github.com/pschyska/ngx-tickle/compare/0.2.1...0.2.2
[0.2.1]: https://github.com/pschyska/ngx-tickle/compare/0.2.0...0.2.1
[0.2.0]: https://github.com/pschyska/ngx-tickle/compare/0.1.0...0.2.0
[0.1.0]: https://github.com/pschyska/ngx-tickle/releases/tag/0.1.0
