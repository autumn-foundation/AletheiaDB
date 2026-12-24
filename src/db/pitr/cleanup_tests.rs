//! A failed restore leaves a target that a retry accepts (Issue #4024).

use super::*;

/// A directory with one file in it, as a half-finished restore leaves it.
fn filled_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("data"), b"x").unwrap();
    dir
}

#[test]
fn a_panic_removes_the_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let indexes = filled_dir(tmp.path(), "indexes");
    let wal = filled_dir(tmp.path(), "wal");

    let guard = RemoveOnFailure::new(vec![indexes.clone(), wal.clone()]);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _guard = guard;
        panic!("replay failed");
    }));

    assert!(result.is_err());
    assert!(!indexes.exists());
    assert!(!wal.exists());
}

#[test]
fn disarm_keeps_the_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let indexes = filled_dir(tmp.path(), "indexes");

    RemoveOnFailure::new(vec![indexes.clone()]).disarm();

    assert!(indexes.join("data").exists());
}
