use super::super::testing::{Answers, answers, cipher, edge, node};
use super::*;
use crate::storage::wal::LSN;

fn keys(current: u8, next: Option<u8>) -> ColdKeys {
    let key = |key: u8| (cipher(key), u32::from(key));
    ColdKeys {
        current: key(current),
        next: next.map(key),
    }
}

fn redb(path: &Path, keys: Option<&ColdKeys>) -> RedbColdStorage {
    let store = RedbColdStorage::new(path, RedbConfig::new()).unwrap();
    match keys {
        Some(keys) => store.with_cold_keyring(keys.for_redb()),
        None => store,
    }
}

/// Fill a redb file, and return what it answers.
fn fill(path: &Path, keys: Option<&ColdKeys>) -> Answers {
    let store = redb(path, keys);
    let nodes: Vec<_> = (0..30).map(|id| node(id, 1)).collect();
    let edges: Vec<_> = (30..50).map(|id| edge(id, 2)).collect();
    store.store_batch_with_lsn(&nodes, &edges, LSN(77)).unwrap();
    answers(&store)
}

fn paths(dir: &tempfile::TempDir) -> (PathBuf, PathBuf) {
    let path = dir.path().join("deep/cold.redb");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let sorted = sorted_dir(&path);
    (path, sorted)
}

#[test]
fn a_redb_file_becomes_sorted_files_once() {
    for keys in [None, Some(keys(1, None))] {
        let dir = tempfile::tempdir().unwrap();
        let (path, sorted) = paths(&dir);
        let before = fill(&path, keys.as_ref());

        let store = open_cold_store(&path, keys.as_ref(), false).unwrap();
        assert_eq!(answers(&*store), before);
        assert_eq!(store.is_encrypted(), keys.is_some());
        assert_eq!(OldFile::at(&path).unwrap(), OldFile::Marker);
        assert!(sorted.is_dir());
        assert!(!with_suffix(&sorted, ".tmp").exists());
        // An older AletheiaDB must not start an empty history.
        assert!(RedbColdStorage::with_default_config(&path).is_err());

        store.store_node_version(&node(80, 1)).unwrap();
        let more = answers(&*store);
        drop(store);
        let store = open_cold_store(&path, keys.as_ref(), false).unwrap();
        assert_eq!(answers(&*store), more);
    }
}

#[test]
fn a_new_store_has_sorted_files_and_the_marker() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new/cold.redb");
    drop(open_cold_store(&path, None, false).unwrap());
    assert_eq!(OldFile::at(&path).unwrap(), OldFile::Marker);
    assert!(sorted_dir(&path).is_dir());
}

#[test]
fn a_copy_that_stopped_starts_again() {
    let dir = tempfile::tempdir().unwrap();
    let (path, sorted) = paths(&dir);
    let before = fill(&path, None);
    // A crash left a part of the copy.
    let part = SortedColdStorage::open(&with_suffix(&sorted, ".tmp"), None).unwrap();
    part.store_node_version(&node(999, 1)).unwrap();
    drop(part);
    let store = open_cold_store(&path, None, false).unwrap();
    assert_eq!(answers(&*store), before);
}

#[test]
fn a_crash_after_the_copy_does_not_copy_again() {
    let dir = tempfile::tempdir().unwrap();
    let (path, _) = paths(&dir);
    fill(&path, None);
    let old = fs::read(&path).unwrap();
    let store = open_cold_store(&path, None, false).unwrap();
    store.store_node_version(&node(80, 1)).unwrap();
    let before = answers(&*store);
    drop(store);
    // The crash was before the marker.
    fs::write(&path, old).unwrap();
    let store = open_cold_store(&path, None, false).unwrap();
    assert_eq!(answers(&*store), before);
    assert_eq!(OldFile::at(&path).unwrap(), OldFile::Marker);
}

#[test]
fn a_key_change_ends_on_the_redb_file_first() {
    let dir = tempfile::tempdir().unwrap();
    let (path, sorted) = paths(&dir);
    let before = fill(&path, Some(&keys(1, None)));

    let store = open_cold_store(&path, Some(&keys(1, Some(2))), true).unwrap();
    assert!(!sorted.exists());
    store.change_key(cipher(2), 2).unwrap();
    assert_eq!(answers(&*store), before);
    drop(store);
    assert_eq!(OldFile::at(&path).unwrap(), OldFile::Redb);

    let store = open_cold_store(&path, Some(&keys(2, None)), false).unwrap();
    assert!(sorted.is_dir());
    assert_eq!(answers(&*store), before);
}

#[test]
fn sorted_files_open_with_either_key_of_a_key_change() {
    let dir = tempfile::tempdir().unwrap();
    let (path, _) = paths(&dir);
    let before = fill(&path, Some(&keys(1, None)));
    drop(open_cold_store(&path, Some(&keys(1, None)), false).unwrap());
    // Before the change, and after it.
    for _ in 0..2 {
        let store = open_cold_store(&path, Some(&keys(1, Some(2))), true).unwrap();
        assert_eq!(answers(&*store), before);
        store.change_key(cipher(2), 2).unwrap();
        assert_eq!(answers(&*store), before);
    }
    assert!(open_cold_store(&path, Some(&keys(1, None)), false).is_err());
    let store = open_cold_store(&path, Some(&keys(2, None)), false).unwrap();
    assert_eq!(answers(&*store), before);
}

#[test]
fn a_wrong_key_leaves_the_redb_file_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let (path, sorted) = paths(&dir);
    let before = fill(&path, Some(&keys(1, None)));
    assert!(open_cold_store(&path, Some(&keys(2, None)), false).is_err());
    assert!(open_cold_store(&path, None, false).is_err());
    assert!(!sorted.exists());
    let store = open_cold_store(&path, Some(&keys(1, None)), false).unwrap();
    assert_eq!(answers(&*store), before);
}

#[test]
fn a_marker_without_its_directory_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let (path, sorted) = paths(&dir);
    drop(open_cold_store(&path, None, false).unwrap());
    fs::remove_dir_all(&sorted).unwrap();
    let error = open_cold_store(&path, None, false).err().unwrap();
    assert!(error.to_string().contains("missing"), "{error}");
    assert!(!sorted.exists());
}

#[test]
fn another_file_at_the_path_is_not_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let (path, sorted) = paths(&dir);
    fs::write(&path, "my notes").unwrap();
    assert!(open_cold_store(&path, None, false).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"my notes");
    assert!(!sorted.exists());
    // redb makes a database of an empty file, so that is no other file.
    fs::write(&path, "").unwrap();
    open_cold_store(&path, None, false).unwrap();
}

#[test]
fn a_large_store_is_copied_in_parts() {
    let dir = tempfile::tempdir().unwrap();
    let staged = SortedColdStorage::open(dir.path(), None).unwrap();
    let mut pending = Pending {
        nodes: vec![node(1, 1)],
        edges: vec![edge(2, 1)],
        bytes: COPY_BYTES - 1,
    };
    pending.store_if_large(&staged).unwrap();
    assert_eq!(pending.nodes.len(), 1);
    pending.bytes += 1;
    pending.store_if_large(&staged).unwrap();
    assert!(pending.nodes.is_empty() && pending.edges.is_empty() && pending.bytes == 0);
    assert_eq!(staged.stats().node_versions_stored, 1);
    assert_eq!(staged.stats().edge_versions_stored, 1);
}
