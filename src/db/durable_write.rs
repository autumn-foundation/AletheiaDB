//! Crash-safe durable file write helpers.
//!
//! Both helpers follow one ordering, "temp file → `sync_all` → atomic rename →
//! parent-dir fsync" (Issue #488 P0.2):
//!
//! - [`write_durable`] is shared by the encryption-state authority (Issue
//!   #3616), the rotation ledger, and the crypto-shred keyring. It writes the
//!   file owner-only (0600) and treats the directory fsync as best-effort.
//! - [`write_sidecar`] is shared by the JSON registry sidecars (named
//!   snapshots, namespaces, tenants, trust policy, drift monitors). It creates
//!   a missing parent directory and fails the save if the directory fsync
//!   fails, so a registry never reports a change that a crash could undo.
//!
//! Kept in its own module so these writers share the exact same crash-safe
//! ordering without pulling in the (large, disk/encryption-only) rotation
//! engine.

#[cfg(not(target_arch = "wasm32"))]
use crate::core::error::{Result, StorageError};

/// Durable, ordered file write: temp file → `sync_all` → atomic rename → fsync
/// of the parent directory. Guarantees the breadcrumb is on stable storage
/// before the caller proceeds (Issue #488 P0.2). Leaves no temp file behind on
/// success.
///
/// `pub(crate)` so the encryption-state authority (Issue #3616) can flip its
/// durable file with the exact same crash-safe ordering as the rotation ledger.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn write_durable(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().ok_or_else(|| {
        StorageError::io_error("rotation.state path has no parent directory".to_string())
    })?;
    let tmp = path.with_extension("state.tmp");
    // Remove any stale temp file first: the `mode(0o600)` below only applies when
    // the file is *created*, so a pre-existing temp (e.g. from a crashed write)
    // could otherwise retain looser permissions.
    let _ = std::fs::remove_file(&tmp);
    {
        // Owner-only (0600): the rotation.state / encryption.state bodies carry a
        // CMK-useless KMS blob + the (non-secret) KCV, but there is no reason to
        // leave them world-readable. Matches the auth `keys.json` 0600 precedent.
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut f = options
            .open(&tmp)
            .map_err(|e| StorageError::io_error(format!("Failed to write rotation.state: {e}")))?;
        f.write_all(bytes)
            .map_err(|e| StorageError::io_error(format!("Failed to write rotation.state: {e}")))?;
        f.sync_all()
            .map_err(|e| StorageError::io_error(format!("Failed to fsync rotation.state: {e}")))?;
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        StorageError::io_error(format!("Failed to publish rotation.state: {e}"))
    })?;
    // Make the rename itself durable.
    crate::storage::index_persistence::fsync_dir(parent);
    Ok(())
}

/// Crash-safe write of a JSON registry sidecar (`snapshots.json`,
/// `namespaces.json`, `tenants.json`, `trust_policy.json`,
/// `drift_monitors.json`).
///
/// Creates a missing parent directory, removes a stale `{stem}.tmp` left by a
/// crashed save, writes and fsyncs `{stem}.tmp`, renames it over `path`, and
/// (unix only) fsyncs the parent directory so the rename survives a crash.
/// Every step's error fails the save, so a registry that rolls back its
/// in-memory change on `Err` never diverges from disk.
///
/// # Errors
///
/// Returns the first I/O error from any step.
#[cfg(feature = "serde")]
pub(crate) fn write_sidecar(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp_path);
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        let mut file = options.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp_path, path)?;
    #[cfg(unix)]
    if let Some(parent) = parent {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
