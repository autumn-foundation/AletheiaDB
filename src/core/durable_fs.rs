//! Directory fsync for crash-safe file writes.
//!
//! It is in `core` because modules on several layers need it, among them
//! `provenance_chain`, which is below `storage`.

use std::path::Path;

/// Best-effort fsync of a directory so a preceding `rename`/`create` in it is
/// durable across a crash. Errors are swallowed: not every filesystem supports
/// directory fsync, and a failed dir-sync must never fail the enclosing write.
///
/// An empty path is the working directory: it is the parent of a bare file name.
pub(crate) fn fsync_dir(dir: &Path) {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    if let Ok(handle) = std::fs::File::open(dir) {
        let _ = handle.sync_all();
        #[cfg(all(test, unix))]
        recorder::record(dir);
    }
}

/// Fsync the directory that holds `path`. Call it after a rename onto `path`,
/// or after creating `path`: the file's own fsync does not cover its directory
/// entry. Best-effort, like [`fsync_dir`].
pub(crate) fn fsync_parent_dir(path: &Path) {
    if let Some(parent) = path.parent() {
        fsync_dir(parent);
    }
}

// Windows cannot open a directory as a file, so there is nothing to record.
#[cfg(all(test, unix))]
pub(crate) mod recorder;
#[cfg(all(test, unix))]
mod tests;
