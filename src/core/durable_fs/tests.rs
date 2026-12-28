use super::recorder::{DirSync, take};
use super::*;

#[test]
fn fsync_parent_dir_syncs_the_directory_of_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, b"x").unwrap();
    take();
    fsync_parent_dir(&path);
    assert_eq!(
        take(),
        vec![DirSync {
            dir: dir.path().to_path_buf(),
            names: vec!["a".to_string()],
        }]
    );
}

/// The parent of `file.bin` is the empty path, which `File::open` refuses.
#[test]
fn a_bare_file_name_syncs_the_working_directory() {
    take();
    fsync_parent_dir(Path::new("file.bin"));
    let syncs = take();
    assert_eq!(syncs.len(), 1);
    assert_eq!(syncs[0].dir, Path::new("."));
}

#[test]
fn a_missing_directory_is_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    take();
    fsync_dir(&dir.path().join("missing"));
    assert!(take().is_empty());
}
