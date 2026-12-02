use super::*;
use crate::core::temporal::Timestamp;
use crate::index::vector::temporal::timeline::apply_changes;

fn id(n: u64) -> NodeId {
    NodeId::new(n).unwrap()
}

fn meta(i: usize) -> SnapshotMeta {
    SnapshotMeta {
        timestamp: Timestamp::from(i as i64 + 1),
        id: i,
        len: 0,
    }
}

fn v(x: f32) -> Arc<[f32]> {
    Arc::from(&[x, -x, 0.5][..])
}

fn sorted(state: &VectorMap) -> Vec<(u64, f32)> {
    let mut out: Vec<(u64, f32)> = state.iter().map(|(n, x)| (n.as_u64(), x[0])).collect();
    out.sort_by_key(|(n, _)| *n);
    out
}

/// Changes of snapshot `i`: node `i % 5 + 1` gets a new vector, and node
/// `i % 7 + 1` loses its vector every third snapshot.
fn step(i: usize) -> ChangeSet {
    let mut c = ChangeSet::default();
    c.insert(id(i as u64 % 5 + 1), Some(v(i as f32)));
    if i % 3 == 2 {
        c.insert(id(i as u64 % 7 + 1), None);
    }
    c
}

/// Append `n` snapshots. Returns the expected state at each one.
fn fill(store: &mut SpillStore, n: usize) -> Vec<VectorMap> {
    let mut state = VectorMap::default();
    let mut states = Vec::new();
    for i in 0..n {
        let changes = step(i);
        apply_changes(&mut state, &changes);
        store.append(meta(i), &changes, &state).unwrap();
        states.push(state.clone());
    }
    states
}

#[test]
fn state_and_changes_round_trip() {
    let mut store = SpillStore::create(None, 3, 4).unwrap();
    let states = fill(&mut store, 20);
    assert_eq!(store.len(), 20);
    for (i, expected) in states.iter().enumerate() {
        assert_eq!(
            sorted(&store.state_at(i).unwrap().load().unwrap()),
            sorted(expected),
            "i={i}"
        );
        let changes = store.changes_at(i).unwrap();
        let wanted = step(i);
        assert_eq!(changes.len(), wanted.len());
        for (node, vector) in wanted {
            assert_eq!(changes.get(&node).unwrap(), &vector);
        }
    }
    assert!(store.state_at(20).is_err());
    assert_eq!(store.meta(3), Some(meta(3)));
    assert_eq!(store.metas().count(), 20);
}

#[test]
fn drop_oldest_rebases_and_compaction_keeps_states() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = SpillStore::create(Some(dir.path()), 3, 3).unwrap();
    let states = fill(&mut store, 30);
    for dropped in 0..10 {
        assert_eq!(store.drop_oldest().unwrap(), Some(meta(dropped)));
    }
    assert!(store.garbage > 0);
    let before = store.bytes();
    store.compact().unwrap();
    assert!(store.bytes() < before, "compaction frees space");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    for i in 0..store.len() {
        assert_eq!(
            sorted(&store.state_at(i).unwrap().load().unwrap()),
            sorted(&states[i + 10])
        );
    }
    // Appends after a compaction use the new file.
    let mut state = states[29].clone();
    let changes = step(30);
    apply_changes(&mut state, &changes);
    store.append(meta(30), &changes, &state).unwrap();
    assert_eq!(
        sorted(&store.state_at(20).unwrap().load().unwrap()),
        sorted(&state)
    );
}

#[test]
fn empty_store_keeps_its_tail_and_writes_only_changes() {
    let mut store = SpillStore::create(None, 3, 2).unwrap();
    let states = fill(&mut store, 5);
    for _ in 0..5 {
        store.drop_oldest().unwrap();
    }
    assert_eq!(store.drop_oldest().unwrap(), None);
    let mut state = states[4].clone();
    let changes = step(5);
    apply_changes(&mut state, &changes);
    let before = store.bytes();
    store.append(meta(5), &changes, &state).unwrap();
    assert_eq!(
        sorted(&store.state_at(0).unwrap().load().unwrap()),
        sorted(&state)
    );
    // One payload and one change block; no full rewrite.
    let payloads = changes.values().filter(|v| v.is_some()).count() as u64;
    assert_eq!(
        store.bytes(),
        before + payloads * 12 + block_len(changes.len())
    );
    assert!(
        store.garbage > 0,
        "replaced vectors of an empty tier are garbage"
    );
}

#[test]
fn forgotten_tail_starts_again_with_the_full_state() {
    let mut store = SpillStore::create(None, 3, 2).unwrap();
    fill(&mut store, 5);
    for _ in 0..5 {
        store.drop_oldest().unwrap();
    }
    store.forget_tail();
    let mut full = VectorMap::default();
    full.insert(id(9), v(9.0));
    full.insert(id(8), v(8.0));
    let mut changes = ChangeSet::default();
    changes.insert(id(9), Some(v(9.0)));
    store.append(meta(7), &changes, &full).unwrap();
    assert_eq!(
        sorted(&store.state_at(0).unwrap().load().unwrap()),
        vec![(8, 8.0), (9, 9.0)]
    );
    assert_eq!(store.bytes(), HEADER_LEN + 2 * 12 + block_len(1));
}

#[test]
fn a_reader_keeps_the_old_file_after_compaction() {
    let mut store = SpillStore::create(None, 3, 2).unwrap();
    let states = fill(&mut store, 10);
    let pending = store.state_at(9).unwrap();
    for _ in 0..5 {
        store.drop_oldest().unwrap();
    }
    store.compact().unwrap();
    assert_eq!(sorted(&pending.load().unwrap()), sorted(&states[9]));
}

#[test]
fn forget_tail_keeps_a_tier_with_records() {
    let mut store = SpillStore::create(None, 3, 2).unwrap();
    let states = fill(&mut store, 3);
    store.forget_tail();
    assert_eq!(
        sorted(&store.state_at(2).unwrap().load().unwrap()),
        sorted(&states[2])
    );
}

#[test]
fn wrong_dimension_is_an_error_and_changes_nothing() {
    let mut store = SpillStore::create(None, 3, 2).unwrap();
    fill(&mut store, 2);
    let mut changes = ChangeSet::default();
    changes.insert(id(1), Some(Arc::from(&[1.0f32][..])));
    assert!(
        store
            .append(meta(2), &changes, &VectorMap::default())
            .is_err()
    );
    assert_eq!(store.len(), 2);
    assert_eq!(store.state_at(1).unwrap().load().unwrap().len(), 2);
}

#[test]
fn bad_block_length_is_an_error() {
    let mut store = SpillStore::create(None, 3, 2).unwrap();
    fill(&mut store, 2);
    let at = store.records[1].changes_at;
    store.write_at(at, &u64::MAX.to_le_bytes()).unwrap();
    assert!(store.changes_at(1).is_err());
}

#[test]
fn drop_deletes_the_file() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut store = SpillStore::create(Some(dir.path()), 3, 2).unwrap();
        fill(&mut store, 3);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
