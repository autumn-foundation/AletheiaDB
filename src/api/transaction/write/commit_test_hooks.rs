use std::cell::Cell;
use std::sync::{Arc, Mutex};

thread_local! {
    /// One-shot apply failure for the next commit on THIS thread only
    /// (Issue #3799): fail after this many ops are applied.
    /// Thread-local, so parallel tests do not see it.
    static FAIL_APPLY_AFTER: Cell<Option<usize>> = const { Cell::new(None) };

    /// One-shot failure of the temporal vector notify for the next commit with
    /// vector writes on THIS thread only (Issue #4183).
    static FAIL_VECTOR_NOTIFY: Cell<bool> = const { Cell::new(false) };
}

/// Make the next temporal vector notify on this thread fail.
pub(crate) fn fail_vector_notify_on_this_thread() {
    FAIL_VECTOR_NOTIFY.with(|f| f.set(true));
}

/// Return the injected error if the notify failure is armed, and disarm it.
pub(crate) fn take_vector_notify_failure() -> Option<crate::core::error::Error> {
    FAIL_VECTOR_NOTIFY.with(|f| f.replace(false)).then(|| {
        crate::core::error::Error::Storage(crate::core::error::StorageError::InconsistentState {
            reason: "injected vector notify failure (test hook)".to_string(),
        })
    })
}

/// Make the next `apply_changes` on this thread fail after `ops` ops.
pub(crate) fn fail_apply_after_ops_on_this_thread(ops: usize) {
    FAIL_APPLY_AFTER.with(|f| f.set(Some(ops)));
}

/// Disarm the apply failure on this thread.
pub(crate) fn clear_apply_failure() {
    FAIL_APPLY_AFTER.with(|f| f.set(None));
}

/// Return the injected error if the armed failure is due at op `index`.
/// A due failure disarms itself.
pub(crate) fn take_apply_failure_at(index: usize) -> Option<crate::core::error::Error> {
    FAIL_APPLY_AFTER.with(|f| {
        if f.get() == Some(index) {
            f.set(None);
            Some(injected_apply_error())
        } else {
            None
        }
    })
}

/// The error an injected apply failure returns.
pub(crate) fn injected_apply_error() -> crate::core::error::Error {
    crate::core::error::Error::Storage(crate::core::error::StorageError::InconsistentState {
        reason: "injected apply failure (test hook)".to_string(),
    })
}

type Hook = Arc<dyn Fn() + Send + Sync>;

static PRE_FINALIZE_HOOK: Mutex<Option<Hook>> = Mutex::new(None);

/// Install a hook fired just before `finalize_current_commit_timestamps`.
pub(crate) fn set_pre_finalize_hook(hook: Hook) {
    *PRE_FINALIZE_HOOK
        .lock()
        .expect("pre-finalize hook mutex poisoned") = Some(hook);
}

/// Remove any installed pre-finalize hook.
pub(crate) fn clear_pre_finalize_hook() {
    *PRE_FINALIZE_HOOK
        .lock()
        .expect("pre-finalize hook mutex poisoned") = None;
}

/// Invoke the installed pre-finalize hook, if any.
///
/// The `Arc` is cloned out from under the mutex so the hook body never runs
/// while holding the registry lock (the hook may block for a long time).
pub(crate) fn run_pre_finalize_hook() {
    let hook = PRE_FINALIZE_HOOK
        .lock()
        .expect("pre-finalize hook mutex poisoned")
        .clone();
    if let Some(hook) = hook {
        hook();
    }
}

static PRE_COMMIT_CLOCK_HOOK: Mutex<Option<Hook>> = Mutex::new(None);

/// Install a hook fired just BEFORE the committing transaction acquires the
/// `current_timestamp` lock — i.e. after `validate`/`detect_conflicts`/
/// `check_constraints` but before the WAL abort-framing critical section
/// (Issue #3413). This is the seam that drives the #3416 write-skew re-checks
/// deterministically now that `current_timestamp` is held across apply: a test
/// parks the victim here (holding no commit-path lock yet) while a concurrent
/// delete/create commits, so the victim then aborts at its own commit-time
/// re-check under `current_timestamp`.
///
/// Firing HERE (rather than after the WAL append, as the removed pre-apply
/// hook did) is what avoids a self-deadlock: `current_timestamp` is NOT yet
/// held, so the concurrent committer can acquire it and commit.
pub(crate) fn set_pre_commit_clock_hook(hook: Hook) {
    *PRE_COMMIT_CLOCK_HOOK
        .lock()
        .expect("pre-commit-clock hook mutex poisoned") = Some(hook);
}

/// Remove any installed pre-commit-clock hook.
pub(crate) fn clear_pre_commit_clock_hook() {
    *PRE_COMMIT_CLOCK_HOOK
        .lock()
        .expect("pre-commit-clock hook mutex poisoned") = None;
}

/// Invoke the installed pre-commit-clock hook, if any (Arc cloned out from
/// under the mutex, as with `run_pre_finalize_hook`).
pub(crate) fn run_pre_commit_clock_hook() {
    let hook = PRE_COMMIT_CLOCK_HOOK
        .lock()
        .expect("pre-commit-clock hook mutex poisoned")
        .clone();
    if let Some(hook) = hook {
        hook();
    }
}
