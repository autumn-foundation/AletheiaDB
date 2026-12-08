//! Test hooks for the `MigrationService` lifecycle (Issue #3962).
//!
//! The hooks are thread-local, so parallel tests do not see them.

use std::cell::{Cell, RefCell};

/// Code that the worker thread runs before its loop.
pub(crate) type WorkerHook = Box<dyn FnOnce() + Send>;

thread_local! {
    /// One-shot spawn failure for the next `start()` on THIS thread.
    static FAIL_NEXT_SPAWN: Cell<bool> = const { Cell::new(false) };

    /// Hook for the worker of the next `start()` on THIS thread.
    static NEXT_WORKER_HOOK: RefCell<Option<WorkerHook>> = const { RefCell::new(None) };

    /// Hook that the worker thread runs. Set on the worker thread only.
    static WORKER_HOOK: RefCell<Option<WorkerHook>> = const { RefCell::new(None) };
}

/// Make the next `start()` on this thread fail to spawn its worker.
pub(crate) fn fail_next_spawn_on_this_thread() {
    FAIL_NEXT_SPAWN.with(|f| f.set(true));
}

/// Return `true` once if a spawn failure is armed. This disarms it.
pub(crate) fn take_spawn_failure() -> bool {
    FAIL_NEXT_SPAWN.with(|f| f.replace(false))
}

/// Give `hook` to the worker of the next `start()` on this thread.
pub(crate) fn set_next_worker_hook_on_this_thread(hook: WorkerHook) {
    NEXT_WORKER_HOOK.with(|h| *h.borrow_mut() = Some(hook));
}

/// Remove the hook for the next worker. `start()` calls this.
pub(crate) fn take_next_worker_hook() -> Option<WorkerHook> {
    NEXT_WORKER_HOOK.with(|h| h.borrow_mut().take())
}

/// Install `hook` on the current (worker) thread.
pub(crate) fn install_worker_hook(hook: Option<WorkerHook>) {
    WORKER_HOOK.with(|h| *h.borrow_mut() = hook);
}

/// Run the hook of the current (worker) thread, if there is one.
pub(crate) fn run_worker_hook() {
    if let Some(hook) = WORKER_HOOK.with(|h| h.borrow_mut().take()) {
        hook();
    }
}
