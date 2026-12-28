//! Directory fsync for crash-safe file writes.
//!
//! It is in `core` because modules on several layers need it, among them
//! `provenance_chain`, which is below `storage`.

/// Best-effort fsync of a directory so a preceding `rename`/`create` in it is
/// durable across a crash. Errors are swallowed: not every filesystem supports
/// directory fsync, and a failed dir-sync must never fail the enclosing write.
pub(crate) fn fsync_dir(dir: &std::path::Path) {
    if let Ok(handle) = std::fs::File::open(dir) {
        let _ = handle.sync_all();
    }
}
