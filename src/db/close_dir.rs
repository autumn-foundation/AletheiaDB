//! Remove a database's data directory once the database has closed.
//!
//! A database writes to its directory until its last handle drops: the drop
//! joins the index-persistence worker, which persists every index one last
//! time, and then closes the WAL and the other file-backed stores. Removing
//! the directory before that point does not remove the data. The final
//! persist recreates the directory and writes the indexes back, and the next
//! database opened at that path recovers them.
//!
//! [`RemoveDirOnClose`] is the last field of
//! [`AletheiaDB`](crate::db::AletheiaDB) but one (only the ephemeral tempdir,
//! which never shares a path with it, drops later). Fields drop in
//! declaration order, so the directory is removed after every other field has
//! dropped. `TenantManager::delete_tenant` arms it.

use std::path::PathBuf;

/// A directory to remove when the owning database drops.
#[derive(Debug, Default)]
pub(crate) struct RemoveDirOnClose {
    dir: parking_lot::Mutex<Option<PathBuf>>,
}

impl RemoveDirOnClose {
    /// Remove `dir` when this value drops.
    pub(crate) fn arm(&self, dir: PathBuf) {
        *self.dir.lock() = Some(dir);
    }
}

impl Drop for RemoveDirOnClose {
    fn drop(&mut self) {
        let Some(dir) = self.dir.get_mut().take() else {
            return;
        };
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => crate::storage::wal::log_wal_diagnostic(&format!(
                "could not remove the data directory {} of a closed database: {e}",
                dir.display()
            )),
        }
    }
}

#[cfg(test)]
mod tests;
