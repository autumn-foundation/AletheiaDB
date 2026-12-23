use super::*;
use crate::core::error::Error;

fn assert_locked(result: Result<Arc<DirLock>>, expected_pid: Option<u32>) {
    match result {
        Err(Error::Storage(StorageError::DatabaseLocked { owner_pid, .. })) => {
            assert_eq!(owner_pid, expected_pid);
        }
        other => panic!("expected DatabaseLocked, got {other:?}"),
    }
}

#[test]
fn second_claim_is_refused_and_names_the_owner() {
    let tmp = tempfile::tempdir().unwrap();
    let _held = DirLock::acquire(&[tmp.path()]).unwrap();
    assert_locked(DirLock::acquire(&[tmp.path()]), Some(std::process::id()));
}

#[test]
fn drop_releases_the_claim_and_keeps_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    drop(DirLock::acquire(&[tmp.path()]).unwrap());
    assert!(tmp.path().join(LOCK_FILE_NAME).exists());
    DirLock::acquire(&[tmp.path()]).unwrap();
}

#[test]
fn release_frees_a_claim_that_is_still_alive() {
    let tmp = tempfile::tempdir().unwrap();
    let held = DirLock::acquire(&[tmp.path()]).unwrap();
    held.release();
    DirLock::acquire(&[tmp.path()]).unwrap();
}

#[test]
fn one_directory_named_twice_is_locked_once() {
    let tmp = tempfile::tempdir().unwrap();
    let same = tmp.path().join(".");
    let lock = DirLock::acquire(&[tmp.path(), &same]).unwrap();
    assert_eq!(lock.files.lock().len(), 1);
}

#[test]
fn a_failed_claim_releases_the_directories_it_took_first() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    let _held = DirLock::acquire(&[&b]).unwrap();
    assert_locked(DirLock::acquire(&[&a, &b]), Some(std::process::id()));
    DirLock::acquire(&[&a]).unwrap();
}

#[test]
fn a_leftover_file_does_not_block() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join(LOCK_FILE_NAME), "1").unwrap();
    let lock = DirLock::acquire(&[tmp.path()]).unwrap();
    // The new pid replaces the old content.
    assert_locked(DirLock::acquire(&[tmp.path()]), Some(std::process::id()));
    drop(lock);
}

#[test]
fn a_garbage_pid_is_not_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(LOCK_FILE_NAME);
    std::fs::write(&path, "not a pid").unwrap();
    assert_eq!(read_pid(&path), None);
}

#[test]
fn an_unusable_directory_is_an_io_error() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("file");
    std::fs::write(&file, "").unwrap();
    let err = DirLock::acquire(&[&file.join("wal")]).unwrap_err();
    assert!(
        matches!(err, Error::Storage(StorageError::IoError(_))),
        "{err:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_lock_file_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("precious");
    std::fs::write(&target, "data").unwrap();
    let dir = tmp.path().join("db");
    std::fs::create_dir(&dir).unwrap();
    std::os::unix::fs::symlink(&target, dir.join(LOCK_FILE_NAME)).unwrap();
    let err = DirLock::acquire(&[&dir]).unwrap_err().to_string();
    assert!(err.contains("failed to lock"), "{err}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "data");
}

#[cfg(unix)]
#[test]
fn a_lock_on_a_removed_file_is_not_current() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join(LOCK_FILE_NAME);
    let held = open_lock_file(&path).unwrap();
    assert!(is_current_file(&held, &path));
    std::fs::remove_file(&path).unwrap();
    assert!(!is_current_file(&held, &path));
    // A new file at the same path is a different file.
    let _new = open_lock_file(&path).unwrap();
    assert!(!is_current_file(&held, &path));
}

#[cfg(unix)]
#[test]
fn only_missing_lock_support_opens_without_the_lock() {
    assert!(locks_unsupported(&io::Error::from_raw_os_error(
        libc::ENOLCK
    )));
    assert!(locks_unsupported(&io::ErrorKind::Unsupported.into()));
    assert!(!locks_unsupported(&io::ErrorKind::PermissionDenied.into()));
}

/// A WAL archive or a file-level backup copies the directory of a live
/// database, so other handles must be able to read the lock file.
#[test]
fn a_held_lock_file_can_be_copied() {
    let tmp = tempfile::tempdir().unwrap();
    let _held = DirLock::acquire(&[tmp.path()]).unwrap();
    let copy = tmp.path().join("copy");
    std::fs::copy(tmp.path().join(LOCK_FILE_NAME), &copy).unwrap();
    assert_eq!(read_pid(&copy), Some(std::process::id()));
}

/// A copy of the descriptor, as a child holds between `fork` and `exec`, must
/// not keep the claim after the owner releases it.
#[cfg(unix)]
#[test]
fn release_unlocks_even_if_a_copy_of_the_descriptor_is_open() {
    let tmp = tempfile::tempdir().unwrap();
    let held = DirLock::acquire(&[tmp.path()]).unwrap();
    let _copy = held.files.lock()[0].try_clone().unwrap();
    drop(held);
    let held = DirLock::acquire(&[tmp.path()]).unwrap();
    let _copy = held.files.lock()[0].try_clone().unwrap();
    held.release();
    DirLock::acquire(&[tmp.path()]).unwrap();
}

/// A forked child that drops its copy of the handle must not unlock the
/// parent's claim.
#[cfg(unix)]
#[test]
fn release_in_another_process_keeps_the_owners_claim() {
    let tmp = tempfile::tempdir().unwrap();
    let held = DirLock::acquire(&[tmp.path()]).unwrap();
    let child = DirLock {
        files: Mutex::new(vec![held.files.lock()[0].try_clone().unwrap()]),
        pid: std::process::id() + 1,
    };
    drop(child);
    assert_locked(DirLock::acquire(&[tmp.path()]), Some(std::process::id()));
}

#[cfg(unix)]
#[test]
fn a_lock_error_opens_without_the_lock_only_if_locks_are_unsupported() {
    use std::fs::TryLockError;
    let tmp = tempfile::tempdir().unwrap();
    let claim = |code| {
        let file = open_lock_file(&tmp.path().join(LOCK_FILE_NAME)).unwrap();
        let error = io::Error::from_raw_os_error(code);
        claim_from(file, Err(TryLockError::Error(error)))
    };
    assert!(matches!(claim(libc::ENOLCK), Ok(Claim::Unsupported(_))));
    assert!(claim(libc::EIO).is_err());
}

/// `/proc/self/fd/N` names a directory that exists but takes no new file once
/// it is removed, so every attempt sees the directory vanish.
#[cfg(target_os = "linux")]
#[test]
fn a_directory_that_keeps_vanishing_is_retried_then_refused() {
    use std::os::fd::AsRawFd as _;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("db");
    std::fs::create_dir(&dir).unwrap();
    let removed = File::open(&dir).unwrap();
    std::fs::remove_dir(&dir).unwrap();
    let path = std::path::PathBuf::from(format!("/proc/self/fd/{}", removed.as_raw_fd()));
    let err = lock_dir(&path).unwrap_err().to_string();
    assert!(err.contains("removed again and again"), "{err}");
}
