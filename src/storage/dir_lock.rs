//! The single-writer lock on a database's directories (Issue #4030).
//!
//! AletheiaDB is a single-writer store. Two live handles on one directory
//! give out the same ids and LSNs, and the next open keeps only one of the two
//! acknowledged commits. [`DirLock`] stops the second handle at open.
//!
//! An open takes an exclusive OS claim on `writer.lock` in each directory it
//! writes to: the WAL directory and, with index persistence on, the
//! persistence directory. Both count, because two configs can share one of
//! them and not the other.
//!
//! # Properties
//!
//! - On Unix the claim is `flock`. On Windows it is a share mode that refuses
//!   a second open for writing. A Windows byte-range lock (what
//!   `File::try_lock` takes) would also block reads, so a copy of the
//!   directory of an open database, such as a WAL archive, would fail.
//! - The lock is per open file, so it also stops a second handle in the same
//!   process.
//! - The OS releases it when the process ends, so a crash leaves no stale
//!   lock. The file itself stays: a removed file would let two openers lock
//!   two different files at one path.
//! - The file holds the pid of the owner, for the error message only. The
//!   lock decides, never the pid.
//! - On a filesystem with no lock support, open logs a diagnostic and goes on
//!   without the lock.
//!
//! `daemon.lock` ([`crate::daemon_lock`]) is a different file: it tells
//! clients that a *daemon* owns the directory. The daemon holds both.

use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::core::error::{Result, StorageError};

/// Name of the lock file inside each locked directory.
pub(crate) const LOCK_FILE_NAME: &str = "writer.lock";

/// How many times to open the lock file again when it was replaced between
/// the open and the lock (its directory was removed).
const MAX_ATTEMPTS: usize = 8;

/// An exclusive claim on every directory one database writes to.
///
/// The database and its WAL share it, so a transaction that outlives the
/// `AletheiaDB` handle keeps the claim until it can no longer write.
#[derive(Debug)]
pub(crate) struct DirLock {
    files: Mutex<Vec<File>>,
    /// The process that took the lock. A forked child shares the open files
    /// and must not unlock them for its parent.
    #[cfg(not(windows))]
    pid: u32,
}

impl DirLock {
    /// Locks each directory in `dirs`, and creates the ones that are missing.
    /// A directory named twice is locked once.
    ///
    /// # Errors
    ///
    /// [`StorageError::DatabaseLocked`] when another handle holds one of the
    /// directories, or an I/O error when a lock file cannot be opened.
    pub(crate) fn acquire(dirs: &[&Path]) -> Result<Arc<Self>> {
        let lock = Self {
            files: Mutex::new(Vec::with_capacity(dirs.len())),
            #[cfg(not(windows))]
            pid: std::process::id(),
        };
        // The wasm32 profile is ephemeral and has no file locks.
        if cfg!(target_arch = "wasm32") {
            return Ok(Arc::new(lock));
        }
        let mut seen: Vec<PathBuf> = Vec::with_capacity(dirs.len());
        for dir in dirs {
            std::fs::create_dir_all(dir).map_err(|e| lock_io_error(dir, &e))?;
            let canonical = std::fs::canonicalize(dir).map_err(|e| lock_io_error(dir, &e))?;
            if seen.contains(&canonical) {
                continue;
            }
            // An early return drops `lock`, which releases the earlier ones.
            if let Some(file) = lock_dir(dir)? {
                lock.files.lock().push(file);
            }
            seen.push(canonical);
        }
        Ok(Arc::new(lock))
    }

    /// Releases the claim now, while the value is still alive.
    pub(crate) fn release(&self) {
        for file in self.files.lock().drain(..) {
            // Unlock before the close: a child process between `fork` and
            // `exec` holds a copy of the descriptor, and an `flock` lasts
            // until every copy is closed.
            #[cfg(not(windows))]
            if std::process::id() == self.pid {
                let _ = file.unlock();
            }
            drop(file);
        }
    }
}

impl Drop for DirLock {
    fn drop(&mut self) {
        self.release();
    }
}

/// Locks `dir`. `None` when the filesystem has no lock support.
fn lock_dir(dir: &Path) -> Result<Option<File>> {
    let path = dir.join(LOCK_FILE_NAME);
    for _ in 0..MAX_ATTEMPTS {
        std::fs::create_dir_all(dir).map_err(|e| lock_io_error(dir, &e))?;
        let mut file = match claim_file(&path) {
            Ok(Claim::Taken(file)) => file,
            Ok(Claim::Busy) => {
                return Err(StorageError::DatabaseLocked {
                    path: dir.display().to_string(),
                    owner_pid: read_pid(&path),
                }
                .into());
            }
            Ok(Claim::Unsupported(e)) => {
                crate::storage::wal::log_wal_diagnostic(&format!(
                    "the filesystem of '{}' does not support file locks ({e}); AletheiaDB \
                     cannot stop a second writer there. Open this directory from one \
                     process at a time.",
                    dir.display()
                ));
                return Ok(None);
            }
            // The directory was removed after `create_dir_all`.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(lock_io_error(dir, &e)),
        };
        if !is_current_file(&file, &path) {
            continue;
        }
        // The pid only improves the message, so a failed write is not an error.
        let _ = file
            .set_len(0)
            .and_then(|()| write!(file, "{}", std::process::id()));
        return Ok(Some(file));
    }
    Err(StorageError::io_error(format!(
        "could not lock '{}': the lock file is removed again and again",
        path.display()
    ))
    .into())
}

/// The result of one try to claim a lock file.
enum Claim {
    /// This handle owns the claim until the file closes.
    Taken(File),
    /// Another handle owns it.
    Busy,
    /// The filesystem has no locks.
    #[cfg_attr(windows, allow(dead_code))]
    Unsupported(io::Error),
}

#[cfg(not(windows))]
fn claim_file(path: &Path) -> io::Result<Claim> {
    let file = open_lock_file(path)?;
    let locked = file.try_lock();
    claim_from(file, locked)
}

/// Turns the result of `try_lock` on `file` into a claim.
#[cfg(not(windows))]
fn claim_from(
    file: File,
    locked: std::result::Result<(), std::fs::TryLockError>,
) -> io::Result<Claim> {
    use std::fs::TryLockError;
    match locked {
        Ok(()) => Ok(Claim::Taken(file)),
        Err(TryLockError::WouldBlock) => Ok(Claim::Busy),
        Err(TryLockError::Error(e)) if locks_unsupported(&e) => Ok(Claim::Unsupported(e)),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// On Windows the open itself is the claim: see the share mode in
/// [`open_lock_file`].
#[cfg(windows)]
fn claim_file(path: &Path) -> io::Result<Claim> {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    match open_lock_file(path) {
        Ok(file) => Ok(Claim::Taken(file)),
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(Claim::Busy),
        Err(e) => Err(e),
    }
}

/// Opens the lock file and creates it if absent. Does not truncate: until the
/// lock is taken, the content belongs to the owner.
fn open_lock_file(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Never write a pid through a planted symlink.
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ: u32 = 0x1;
        const FILE_SHARE_DELETE: u32 = 0x4;
        // No FILE_SHARE_WRITE: a second open for writing fails while this
        // handle lives. Reads and removal of the directory still work.
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    options.open(path)
}

/// Whether `file` is still the file at `path`. A lock on a removed file
/// excludes nobody.
#[cfg(unix)]
fn is_current_file(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (file.metadata(), std::fs::symlink_metadata(path)) {
        (Ok(held), Ok(current)) => held.dev() == current.dev() && held.ino() == current.ino(),
        _ => false,
    }
}

/// Std has no stable file identity on other platforms.
#[cfg(not(unix))]
fn is_current_file(_file: &File, path: &Path) -> bool {
    path.exists()
}

/// The pid in the lock file, if it can be read.
fn read_pid(path: &Path) -> Option<u32> {
    let mut content = String::new();
    File::open(path)
        .ok()?
        .take(32)
        .read_to_string(&mut content)
        .ok()?;
    content.trim().parse().ok()
}

/// Whether the error says that the filesystem has no locks (for example NFS
/// with no lock service), not that the lock failed.
#[cfg(not(windows))]
fn locks_unsupported(e: &io::Error) -> bool {
    #[cfg(unix)]
    if e.raw_os_error() == Some(libc::ENOLCK) {
        return true;
    }
    e.kind() == io::ErrorKind::Unsupported
}

fn lock_io_error(dir: &Path, e: &io::Error) -> crate::core::error::Error {
    StorageError::io_error(format!(
        "failed to lock the database directory '{}': {e}",
        dir.display()
    ))
    .into()
}

#[cfg(test)]
mod tests;
