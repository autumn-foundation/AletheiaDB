use std::collections::BTreeMap;

use proptest::prelude::*;

use super::super::disk::RealDisk;
use super::super::sim_disk::SimDisk;
use super::*;
use crate::encryption::cipher::{Aes256GcmCipher, Cipher};

fn open(disk: &SimDisk) -> Result<SortedStore> {
    SortedStore::open(Box::new(disk.clone()), None)
}

/// What the store must answer: every key that has a value.
type Model = BTreeMap<Key, Vec<u8>>;

const KINDS: [Kind; 5] = [
    Kind::Node,
    Kind::Edge,
    Kind::NodeVersion,
    Kind::EdgeVersion,
    Kind::VersionKey,
];

fn contents(view: &View) -> Model {
    let mut all = Model::new();
    for kind in KINDS {
        for record in view.scan(kind) {
            let record = record.unwrap();
            assert_eq!(record.key.kind, kind);
            all.insert(record.key, record.value.unwrap());
        }
    }
    all
}

#[derive(Clone, Debug)]
enum Change {
    Put(u64, u8),
    Delete(u64),
    Version { node: u64, version: u64, value: u8 },
}

#[derive(Clone, Debug)]
enum Step {
    Save(Vec<Change>),
    Merge,
    MergeAll,
    /// Merge the files from this one on, whatever their sizes.
    MergeFrom(usize),
    Reopen,
}

fn change() -> impl Strategy<Value = Change> {
    prop_oneof![
        3 => (0u64..12, any::<u8>()).prop_map(|(n, v)| Change::Put(n, v)),
        2 => (0u64..12).prop_map(Change::Delete),
        // The node follows from the version: a version never moves.
        3 => (0u64..40, any::<u8>()).prop_map(|(version, value)| Change::Version {
            node: version % 7, version, value
        }),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => proptest::collection::vec(change(), 0..6).prop_map(Step::Save),
        2 => Just(Step::Merge),
        1 => Just(Step::MergeAll),
        3 => (0usize..5).prop_map(Step::MergeFrom),
        1 => Just(Step::Reopen),
    ]
}

fn merge_from(store: &SortedStore, start: usize) -> Result<bool> {
    let plan = |sizes: &[u64]| (sizes.len() >= start + 2).then_some(start..sizes.len());
    store.merge_files(plan, &|| true)
}

/// Values long enough that a few of them fill more than one block.
fn value(byte: u8) -> Vec<u8> {
    vec![byte; usize::from(byte) * 8]
}

fn batch_of(changes: &[Change], model: &mut Model) -> Batch {
    let mut batch = Batch::default();
    for change in changes {
        match *change {
            Change::Put(node, byte) => {
                batch.put_current(Kind::Node, node, value(byte));
                model.insert(Key::current(Kind::Node, node), value(byte));
            }
            Change::Delete(node) => {
                batch.delete_current(Kind::Node, node);
                model.remove(&Key::current(Kind::Node, node));
            }
            Change::Version {
                node,
                version,
                value: byte,
            } => {
                batch.put_version(Kind::NodeVersion, node, version, value(byte));
                let key = Key {
                    kind: Kind::NodeVersion,
                    entity: node,
                    version,
                };
                model.insert(key, value(byte));
                let lookup = Key::current(Kind::VersionKey, version);
                model.insert(lookup, key.to_bytes().to_vec());
            }
        }
    }
    batch
}

fn check_reads(view: &View, model: &Model) {
    assert_eq!(&contents(view), model);
    for node in 0..12 {
        let key = Key::current(Kind::Node, node);
        assert_eq!(view.get(key).unwrap().as_ref(), model.get(&key));
    }
    for version in 0..40 {
        let found = view.get_version(version).unwrap();
        let expected = model
            .iter()
            .find(|(key, _)| key.kind == Kind::NodeVersion && key.version == version)
            .map(|(key, value)| (*key, value.clone()));
        assert_eq!(found, expected);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn a_store_answers_as_a_map_does(steps in proptest::collection::vec(step(), 1..40)) {
        let disk = SimDisk::default();
        let mut store = open(&disk).unwrap();
        let mut model = Model::new();
        let mut lsn = 0;
        for step in &steps {
            match step {
                Step::Save(changes) => {
                    lsn += 1;
                    store.save(batch_of(changes, &mut model), lsn).unwrap();
                }
                Step::Merge => { store.merge(&|| true).unwrap(); }
                Step::MergeAll => {
                    store.merge_all(&|| true).unwrap();
                    prop_assert!(store.view().file_count() <= 1);
                }
                Step::MergeFrom(start) => { merge_from(&store, *start).unwrap(); }
                Step::Reopen => store = open(&disk).unwrap(),
            }
            check_reads(&store.view(), &model);
            prop_assert_eq!(store.view().lsn(), lsn);
        }
        // Only the live files and the manifest are on the disk.
        let on_disk = disk.list().unwrap().len();
        prop_assert_eq!(on_disk, store.view().file_count() + 1);
    }

    #[test]
    fn a_power_cut_leaves_the_old_state_or_the_new_one(
        steps in proptest::collection::vec(step(), 1..8),
        seed in any::<u64>(),
    ) {
        for cut in 0.. {
            let disk = SimDisk::default();
            disk.cut_power_at(cut);
            // The states that the disk may hold: the last commit that was
            // reported, and the one that was running.
            let mut allowed = vec![(0, Model::new())];
            let mut run = || -> Result<()> {
                let mut store = open(&disk)?;
                for step in &steps {
                    match step {
                        Step::Save(changes) => {
                            let (lsn, mut model) = allowed[0].clone();
                            let batch = batch_of(changes, &mut model);
                            allowed.push((lsn + 1, model));
                            store.save(batch, lsn + 1)?;
                            allowed.remove(0);
                        }
                        Step::Merge => { store.merge(&|| true)?; }
                        Step::MergeAll => { store.merge_all(&|| true)?; }
                        Step::MergeFrom(start) => { merge_from(&store, *start)?; }
                        Step::Reopen => store = open(&disk)?,
                    }
                }
                Ok(())
            };
            let finished = run().is_ok() && !disk.power_is_off();

            for seed in [seed, seed ^ 1, seed ^ 2] {
                let disk = disk.after_power_cut(seed);
                let store = open(&disk).unwrap();
                let found = (store.view().lsn(), contents(&store.view()));
                prop_assert!(allowed.contains(&found), "cut {cut}: found {found:?}");
                // The store works after the crash.
                let (lsn, mut model) = found;
                let batch = batch_of(&[Change::Put(3, 9), Change::Delete(4)], &mut model);
                store.save(batch, lsn + 1).unwrap();
                store.merge_all(&|| true).unwrap();
                prop_assert_eq!(contents(&open(&disk).unwrap().view()), model);
            }
            if finished {
                break;
            }
        }
    }
}

fn save_nodes(store: &SortedStore, nodes: std::ops::Range<u64>, lsn: u64) {
    let mut batch = Batch::default();
    for node in nodes {
        batch.put_current(Kind::Node, node, node.to_le_bytes().to_vec());
    }
    store.save(batch, lsn).unwrap();
}

#[test]
fn a_store_works_on_the_real_file_system() {
    let dir = tempfile::tempdir().unwrap();
    let open = || SortedStore::open(Box::new(RealDisk::new(dir.path()).unwrap()), None).unwrap();
    let store = open();
    save_nodes(&store, 0..1000, 1);
    save_nodes(&store, 500..1500, 2);
    let before = store.view();
    assert!(store.merge(&|| true).unwrap());
    // A view from before the merge still reads the files that it replaced.
    assert_eq!(before.file_count(), 2);
    assert_eq!(contents(&before).len(), 1500);
    let expected = contents(&before);
    drop((store, before));
    assert_eq!(contents(&open().view()), expected);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn a_save_can_commit_while_a_merge_runs() {
    let disk = SimDisk::default();
    let store = open(&disk).unwrap();
    save_nodes(&store, 0..100, 1);
    save_nodes(&store, 100..200, 2);
    let saved = std::cell::Cell::new(false);
    let merged = store.merge_all(&|| {
        if !saved.replace(true) {
            save_nodes(&store, 200..300, 3);
        }
        true
    });
    assert!(merged.unwrap());
    assert_eq!((store.view().file_count(), store.view().lsn()), (2, 3));
    let expected = contents(&store.view());
    assert_eq!(expected.len(), 300);
    assert_eq!(contents(&open(&disk).unwrap().view()), expected);
}

#[test]
fn a_stopped_merge_changes_nothing() {
    let disk = SimDisk::default();
    let store = open(&disk).unwrap();
    save_nodes(&store, 0..100, 1);
    save_nodes(&store, 100..200, 2);
    let left = std::cell::Cell::new(50);
    let go_on = || {
        left.set(left.get() - 1);
        left.get() > 0
    };
    assert!(!store.merge_all(&go_on).unwrap());
    assert_eq!(store.view().file_count(), 2);
    assert_eq!(disk.list().unwrap().len(), 3);
}

#[test]
fn a_save_that_fails_can_be_done_again() {
    // Every operation of the save fails once, as on a full disk.
    for at in 0.. {
        let disk = SimDisk::default();
        let store = open(&disk).unwrap();
        save_nodes(&store, 0..10, 1);
        disk.cut_power_at(at);
        let mut batch = Batch::default();
        batch.put_current(Kind::Node, 99, vec![1]);
        let failed = store.save(batch, 2).is_err();
        disk.cut_power_at(usize::MAX / 2);
        if !failed {
            break;
        }
        assert_eq!(contents(&store.view()).len(), 10);
        save_nodes(&store, 10..20, 2);
        assert_eq!(contents(&store.view()).len(), 20);
        assert_eq!(contents(&open(&disk).unwrap().view()).len(), 20);
    }
}

#[test]
fn a_lost_or_damaged_manifest_is_an_error() {
    let disk = SimDisk::default();
    save_nodes(&open(&disk).unwrap(), 0..10, 1);
    let good = disk.read(MANIFEST);

    disk.damage(MANIFEST, |bytes| bytes[12] ^= 1);
    assert!(open(&disk).is_err());
    disk.damage(MANIFEST, |bytes| {
        bytes.clone_from(&good);
        bytes[4] = 2;
    });
    assert!(matches!(
        open(&disk),
        Err(IndexPersistenceError::UnsupportedVersion { found: 2, .. })
    ));
    disk.damage(MANIFEST, |bytes| bytes.clone_from(&good));
    assert!(open(&disk).is_ok());

    disk.remove(MANIFEST).unwrap();
    assert!(open(&disk).is_err());
    // The refused opens deleted no data file.
    assert_eq!(disk.list().unwrap().len(), 1);
}

#[test]
fn a_save_at_an_older_log_position_is_refused() {
    let store = open(&SimDisk::default()).unwrap();
    save_nodes(&store, 0..1, 5);
    assert!(store.save(Batch::default(), 4).is_err());
    store.save(Batch::default(), 7).unwrap();
    assert_eq!((store.view().lsn(), store.view().file_count()), (7, 1));
}

#[test]
fn an_encrypted_store_writes_no_plaintext() {
    let cipher = |key: u8| -> Arc<dyn Cipher> {
        Arc::new(Aes256GcmCipher::new(&zeroize::Zeroizing::new([key; 32])))
    };
    let secret = b"a secret that zstd cannot shorten";
    let disk = SimDisk::default();
    let ring = IndexKeyring::single(cipher(1));
    let open = |ring| SortedStore::open(Box::new(disk.clone()), Some(ring));
    let store = open(ring.clone()).unwrap();
    let mut batch = Batch::default();
    batch.put_current(Kind::Node, 1, secret.to_vec());
    store.save(batch, 1).unwrap();
    for name in disk.list().unwrap() {
        let bytes = disk.read(&name);
        assert!(!bytes.windows(secret.len()).any(|part| part == secret));
    }
    assert!(open(IndexKeyring::single(cipher(2))).is_err());

    // After a key change, a full merge leaves nothing under the old key.
    ring.add_generation(2, cipher(2));
    save_nodes(&store, 5..6, 2);
    store.merge_all(&|| true).unwrap();
    drop(store);
    ring.retain_only(2);
    let view = open(ring).unwrap().view();
    let key = Key::current(Kind::Node, 1);
    assert_eq!(view.get(key).unwrap().unwrap(), secret);
}

#[test]
fn a_marker_still_hides_an_older_file_after_a_small_merge() {
    let disk = SimDisk::default();
    let store = open(&disk).unwrap();
    save_nodes(&store, 0..10, 1);
    let mut batch = Batch::default();
    batch.delete_current(Kind::Node, 4);
    store.save(batch, 2).unwrap();
    save_nodes(&store, 20..21, 3);
    assert!(merge_from(&store, 1).unwrap());
    assert_eq!(store.view().file_count(), 2);
    let four = Key::current(Kind::Node, 4);
    assert_eq!(store.view().get(four).unwrap(), None);
    // The merge with the oldest file then drops the marker.
    assert!(store.merge_all(&|| true).unwrap());
    assert_eq!(
        store.view().files[0].get(four, &BlockCache::new()).unwrap(),
        None
    );
    assert_eq!(store.view().files[0].records(), 10);
}

fn key(byte: u8, version: u32) -> (Arc<dyn crate::encryption::cipher::Cipher>, u32) {
    let secret = zeroize::Zeroizing::new([byte; 32]);
    let cipher = crate::encryption::cipher::Aes256GcmCipher::new(&secret);
    (Arc::new(cipher), version)
}

fn ring_of((cipher, version): (Arc<dyn crate::encryption::cipher::Cipher>, u32)) -> IndexKeyring {
    IndexKeyring::single_versioned(cipher, version)
}

/// Both keys of a change that may have stopped halfway.
fn ring_of_both() -> IndexKeyring {
    let ring = ring_of(key(1, 1));
    let (cipher, version) = key(2, 2);
    ring.add_generation(version, cipher);
    ring
}

#[test]
fn a_power_cut_during_a_key_change_leaves_one_key_in_use() {
    // From plaintext, to another key, and to plaintext.
    for (from, to) in [(None, Some(2)), (Some(1), Some(2)), (Some(1), None)] {
        let ring = |version: Option<u8>| version.map(|v| ring_of(key(v, u32::from(v))));
        for cut in 0.. {
            let disk = SimDisk::default();
            let store = SortedStore::open(Box::new(disk.clone()), ring(from)).unwrap();
            save_nodes(&store, 0..50, 1);
            save_nodes(&store, 40..90, 2);
            let before = contents(&store.view());
            disk.cut_power_at(cut);
            let done = store.change_keys(ring(to)).is_ok() && !disk.power_is_off();
            assert_eq!(contents(&store.view()), before, "the store in use");

            for seed in 0..4 {
                let disk = disk.after_power_cut(seed);
                let both = Some(ring_of_both());
                let store = SortedStore::open(Box::new(disk.clone()), both).unwrap();
                assert_eq!(contents(&store.view()), before);
                assert_eq!(store.view().lsn(), 2);
                let versions: Vec<_> = store.view().files.iter().map(|f| f.key_version()).collect();
                let old = vec![from.map(u32::from); 2];
                let new = vec![to.map(u32::from)];
                assert!(versions == old || versions == new, "{versions:?}");
                // The change can be done again, and then needs only the new key.
                store.change_keys(ring(to)).unwrap();
                drop(store);
                let store = SortedStore::open(Box::new(disk), ring(to)).unwrap();
                assert_eq!(contents(&store.view()), before);
                assert_eq!(store.view().file_count(), 1);
            }
            if done {
                break;
            }
        }
    }
}

#[test]
fn a_key_change_covers_the_manifest_of_an_empty_store() {
    let disk = SimDisk::default();
    let open = |v| SortedStore::open(Box::new(disk.clone()), Some(ring_of(key(v, u32::from(v)))));
    open(1)
        .unwrap()
        .change_keys(Some(ring_of(key(2, 2))))
        .unwrap();
    assert!(open(1).is_err());
    assert!(open(2).unwrap().view().is_empty());
}

#[test]
fn a_view_from_before_a_key_change_stays_readable() {
    let store = SortedStore::open(Box::new(SimDisk::default()), Some(ring_of(key(1, 1)))).unwrap();
    save_nodes(&store, 0..50, 1);
    let view = store.view();
    let before = contents(&view);
    store.change_keys(Some(ring_of(key(2, 2)))).unwrap();
    assert_eq!(contents(&view), before);
    save_nodes(&store, 50..60, 2);
    store.merge_all(&|| true).unwrap();
    assert_eq!(store.view().files[0].key_version(), Some(2));
}

#[test]
fn a_closed_store_refuses_saves_and_keeps_its_files() {
    let disk = SimDisk::default();
    let store = open(&disk).unwrap();
    save_nodes(&store, 0..3, 1);
    store.close();
    let mut batch = Batch::default();
    batch.put_current(Kind::Node, 9, value(9));
    assert!(store.save(batch, 2).is_err());
    assert!(!store.merge(&|| true).unwrap());
    drop(store);
    assert_eq!(contents(&open(&disk).unwrap().view()).len(), 3);
}

#[test]
fn a_key_change_and_a_close_drop_the_opened_blocks() {
    let disk = SimDisk::default();
    let store = open(&disk).unwrap();
    save_nodes(&store, 0..10, 1);
    let key = Key::current(Kind::Node, 3);
    let read = |store: &SortedStore| {
        let found = store.view().get(key).unwrap();
        assert!(!store.cache.is_empty());
        found
    };
    let before = read(&store);
    assert!(before.is_some());

    store.change_keys(Some(ring_of_both())).unwrap();
    assert!(store.cache.is_empty());
    assert_eq!(read(&store), before);

    store.close();
    assert!(store.cache.is_empty());
}
