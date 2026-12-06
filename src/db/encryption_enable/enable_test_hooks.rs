use crate::core::error::{Error, Result};
use std::cell::Cell;

thread_local! {
    static AFTER_AUTHORITY_BEFORE_CLEAR: Cell<bool> = const { Cell::new(false) };
}

/// Arm the flip→clear crash injection for the CURRENT thread. The next
/// `enable_encryption_migrate` on this thread returns an injected error in the
/// window after the durable authority flip and before the ledger clear.
pub(crate) fn arm_crash_after_authority_before_clear() {
    AFTER_AUTHORITY_BEFORE_CLEAR.with(|f| f.set(true));
}

/// Disarm the flip→clear crash injection for the current thread (idempotent;
/// the seam also disarms itself when it fires).
pub(crate) fn disarm_crash_after_authority_before_clear() {
    AFTER_AUTHORITY_BEFORE_CLEAR.with(|f| f.set(false));
}

/// Fired in `enable_encryption_migrate` between the authority flip and the
/// ledger clear. Returns `Err` (simulating a crash at that point) iff the
/// current thread armed the injection, then disarms it (one-shot). A no-op —
/// `Ok(())` — on unarmed threads.
pub(crate) fn run_after_authority_before_clear() -> Result<()> {
    AFTER_AUTHORITY_BEFORE_CLEAR.with(|f| {
        if f.replace(false) {
            Err(Error::Other(
                "injected crash: enable flip→clear window (test seam)".to_string(),
            ))
        } else {
            Ok(())
        }
    })
}
