use super::RemoveDirOnClose;

#[test]
fn unarmed_drop_leaves_the_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let guard = RemoveDirOnClose::default();
    drop(guard);
    assert!(dir.path().exists());
}

#[test]
fn armed_drop_removes_the_directory_tree() {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("tenant");
    std::fs::create_dir_all(dir.join("indexes")).expect("mkdir");
    std::fs::write(dir.join("indexes").join("a.idx"), b"x").expect("write");

    let guard = RemoveDirOnClose::default();
    guard.arm(dir.clone());
    drop(guard);
    assert!(!dir.exists());
}

#[test]
fn armed_drop_of_a_missing_directory_is_quiet() {
    let root = tempfile::tempdir().expect("tempdir");
    let guard = RemoveDirOnClose::default();
    guard.arm(root.path().join("never-created"));
    drop(guard);
    assert!(root.path().exists());
}
