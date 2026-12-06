#[cfg(any(test, feature = "testing"))]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(any(test, feature = "testing"))]
type Hook = Box<dyn FnOnce() + Send>;

/// Fast-path guard: `true` only while a hook is armed. Kept separate from
/// the `Mutex` so the unarmed fire path never touches the lock. In a default
/// (non-`testing`) build nothing can ever set this to `true`.
static ARMED: AtomicBool = AtomicBool::new(false);
#[cfg(any(test, feature = "testing"))]
static HOOK: Mutex<Option<Hook>> = Mutex::new(None);

/// Arm a one-shot hook fired by the next commit at the durable-but-unapplied
/// point. Intended for regression tests only; only compiled under
/// `#[cfg(any(test, feature = "testing"))]`.
#[cfg(any(test, feature = "testing"))]
pub fn arm_pre_apply_once(hook: Box<dyn FnOnce() + Send>) {
    if let Ok(mut slot) = HOOK.lock() {
        *slot = Some(hook);
        ARMED.store(true, Ordering::Release);
    }
}

/// Disarm any pending hook without firing it (test teardown). Only compiled
/// under `#[cfg(any(test, feature = "testing"))]`.
#[cfg(any(test, feature = "testing"))]
pub fn clear() {
    ARMED.store(false, Ordering::Release);
    if let Ok(mut slot) = HOOK.lock() {
        *slot = None;
    }
}

/// Fire and consume the armed hook exactly once. Called on the commit hot
/// path just before `apply_changes`. Always compiled, but in a default build
/// `ARMED` can never be `true` (the arming surface is gated out), so this is
/// just the inert fast-path load.
#[inline]
pub(crate) fn run_pre_apply_once() {
    // Fast path: one acquire atomic load; `false` in production (the arming
    // surface is gated out of default builds, so `ARMED` is always `false`
    // and this whole body is inert by construction).
    if ARMED.load(Ordering::Acquire) {
        // Disarm atomically so concurrent commits never double-fire. This
        // branch is unreachable without the arming surface (test/testing only).
        #[cfg(any(test, feature = "testing"))]
        if ARMED.swap(false, Ordering::AcqRel) {
            let hook = HOOK.lock().ok().and_then(|mut slot| slot.take());
            if let Some(hook) = hook {
                hook();
            }
        }
    }
}
