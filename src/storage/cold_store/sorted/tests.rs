use proptest::prelude::*;

use super::super::testing::{Answers, answers, cipher, edge, node, vid};
use super::*;
use crate::core::id::STRUCTURAL_VERSION_TAG;
use crate::storage::redb_cold_storage::RedbColdStorage;

fn open(dir: &tempfile::TempDir) -> SortedColdStorage {
    SortedColdStorage::open(dir.path(), None).unwrap()
}

fn ring(key: u8) -> IndexKeyring {
    IndexKeyring::single_versioned(cipher(key), u32::from(key))
}

#[derive(Clone, Debug)]
enum Step {
    Store {
        nodes: Vec<(u64, i64)>,
        edges: Vec<(u64, i64)>,
        lsn: Option<u64>,
    },
    Maintain,
    Reopen,
}

fn step() -> impl Strategy<Value = Step> {
    let id = prop_oneof![
        0..20u64,
        (0..5u64).prop_map(|id| STRUCTURAL_VERSION_TAG | id)
    ];
    let versions = proptest::collection::vec((id, 0..50i64), 0..6);
    prop_oneof![
        6 => (versions.clone(), versions, proptest::option::of(0..50u64))
            .prop_map(|(nodes, edges, lsn)| Step::Store { nodes, edges, lsn }),
        2 => Just(Step::Maintain),
        1 => Just(Step::Reopen),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 40, ..ProptestConfig::default() })]

    /// Both stores give the same answers after the same writes.
    #[test]
    fn it_answers_like_redb(steps in proptest::collection::vec(step(), 1..25)) {
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let path = other.path().join("cold.redb");
        let mut sorted = open(&dir);
        let mut redb = RedbColdStorage::with_default_config(&path).unwrap();
        for step in steps {
            match step {
                Step::Store { nodes, edges, lsn } => {
                    let nodes: Vec<_> = nodes.iter().map(|(id, rev)| node(*id, *rev)).collect();
                    let edges: Vec<_> = edges.iter().map(|(id, rev)| edge(*id, *rev)).collect();
                    for store in [&sorted as &dyn ColdStore, &redb] {
                        match lsn {
                            Some(lsn) => store.store_batch_with_lsn(&nodes, &edges, LSN(lsn)),
                            None => store.store_batch(&nodes, &edges),
                        }
                        .unwrap();
                    }
                }
                Step::Maintain => sorted.maintain(&|| true).unwrap(),
                Step::Reopen => {
                    drop(sorted);
                    sorted = open(&dir);
                }
            }
        }
        // redb counts exactly only after an open.
        drop(redb);
        redb = RedbColdStorage::with_default_config(&path).unwrap();
        prop_assert_eq!(answers(&sorted), answers(&redb));
        prop_assert!(!sorted.contains_node_version(vid(500)).unwrap());
        prop_assert!(sorted.get_edge_version(vid(500)).unwrap().is_none());
    }
}

#[test]
fn maintenance_keeps_the_number_of_files_small() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    // 7 files of the same size become one, so 200 are three sizes at most.
    for id in 0..200 {
        store.store_node_version(&node(id, 1)).unwrap();
        store.maintain(&|| true).unwrap();
        assert!(store.store.view().file_count() <= 20);
    }
    // One that must stop at once changes nothing.
    let before = answers(&store);
    store.store_edge_version(&edge(1, 1)).unwrap();
    store.maintain(&|| false).unwrap();
    assert_ne!(answers(&store), before);
}

#[test]
fn one_store_at_a_time_has_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let first = open(&dir);
    assert!(SortedColdStorage::open(dir.path(), None).is_err());
    drop(first);
    open(&dir);
}

#[test]
fn a_key_change_changes_no_answer_and_leaves_no_old_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    for id in 0..40 {
        store.store_batch(&[node(id, 1)], &[edge(id, 2)]).unwrap();
    }
    let plain = answers(&store);
    assert_eq!(store.stored_key_versions(), [None].into());
    assert!(store.change_key(cipher(2), 2).is_err(), "not encrypted yet");
    assert!(store.decrypt().is_err(), "not encrypted yet");

    let check = |store: &SortedColdStorage, version| -> Answers {
        assert_eq!(store.key_version(), version);
        assert_eq!(store.is_encrypted(), version.is_some());
        assert_eq!(store.stored_key_versions(), [version].into());
        let files = std::fs::read_dir(dir.path()).unwrap().count();
        let live = store.store.view().file_count();
        assert_eq!(files, live + 2, "the live files, the manifest and the lock");
        answers(store)
    };
    store.encrypt(cipher(1), 1).unwrap();
    assert_eq!(check(&store, Some(1)), plain);
    store.encrypt(cipher(1), 1).unwrap();
    assert!(store.encrypt(cipher(2), 2).is_err(), "that is a key change");
    store.change_key(cipher(2), 2).unwrap();
    assert_eq!(check(&store, Some(2)), plain);
    store.store_node_version(&node(90, 1)).unwrap();
    let more = check(&store, Some(2));

    drop(store);
    for wrong in [None, Some(ring(1))] {
        assert!(SortedColdStorage::open(dir.path(), wrong).is_err());
    }
    let store = SortedColdStorage::open(dir.path(), Some(ring(2))).unwrap();
    assert_eq!(answers(&store), more);
    store.decrypt().unwrap();
    assert_eq!(check(&store, None), more);
    drop(store);
    assert_eq!(answers(&open(&dir)), more);
}

#[test]
fn a_damaged_file_is_reported_as_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let versions: Vec<_> = (0..200).map(|id| node(id, 1)).collect();
    store.store_batch(&versions, &[]).unwrap();
    drop(store);
    let file = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "sorted"))
        .unwrap();
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[30] ^= 1;
    std::fs::write(&file, bytes).unwrap();

    let store = open(&dir);
    let error = store.get_node_version(vid(1)).unwrap_err();
    assert!(
        matches!(&error, Error::Storage(StorageError::CorruptedData { .. })),
        "{error:?}"
    );
    assert_eq!(store.stats().read_errors, 1);
}

#[test]
fn the_counters_show_what_was_written_and_read() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    let versions: Vec<_> = (0..2000).map(|id| node(id, 1)).collect();
    store.store_batch(&versions, &[]).unwrap();
    store.get_node_version(vid(7)).unwrap();
    store.get_edge_version(vid(7)).unwrap();
    let stats = store.stats();
    assert_eq!(stats.node_versions_stored, 2000);
    assert_eq!((stats.node_version_reads, stats.edge_version_reads), (1, 1));
    assert!(stats.compression_ratio() > 1.0, "{stats:?}");
    assert!(stats.bytes_read_decompressed > 0);
    // Nothing to store makes no file.
    let files = store.store.view().file_count();
    store.store_batch(&[], &[]).unwrap();
    assert_eq!(store.store.view().file_count(), files);
}

#[test]
fn a_link_matches_only_its_own_version() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir);
    store.store_batch(&[node(1, 1)], &[edge(2, 1)]).unwrap();
    assert!(store.node_link_matches(&node(1, 1)).unwrap());
    assert!(store.edge_link_matches(&edge(2, 1)).unwrap());
    assert!(
        !store.node_link_matches(&node(1, 2)).unwrap(),
        "other times"
    );
    assert!(
        !store.edge_link_matches(&edge(2, 2)).unwrap(),
        "other times"
    );
    assert!(!store.node_link_matches(&node(3, 1)).unwrap(), "no link");
}

/// A key has a version part, which the cold tier leaves at 0. So a second record
/// can have the right id and still not be the one that a read by id finds.
#[test]
fn a_record_under_another_key_is_refused() {
    let other = |entity, version| Key {
        kind: Kind::ColdNodeLink,
        entity,
        version,
    };
    for key in [other(9, 0), other(1, 5)] {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir);
        store.store_batch(&[node(1, 1)], &[]).unwrap();
        let mut batch = Batch::default();
        batch.put(key, node(1, 2).to_link().encode());
        store.store.save(batch, NO_LSN).unwrap();
        let error = store.visit_links(&mut |_| {}, &mut |_| {}).unwrap_err();
        assert!(
            matches!(&error, Error::Storage(StorageError::CorruptedData { .. })),
            "{error:?}"
        );
    }
}
