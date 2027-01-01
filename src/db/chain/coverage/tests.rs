//! The replay rules on hand-made version chains, and the storage walk on a
//! small database edited in place.

use super::*;
use crate::PropertyMapBuilder;
use crate::core::hlc::HybridTimestamp;
use crate::core::interning::GLOBAL_INTERNER;
use crate::db::AletheiaDB;

const OPEN: i64 = i64::MAX;

fn ts(t: i64) -> Timestamp {
    if t == OPEN {
        TIMESTAMP_MAX
    } else {
        HybridTimestamp::new_unchecked(t, 0)
    }
}

/// A version valid over `valid` and recorded over `recorded`.
fn version(id: VersionId, valid: (i64, i64), recorded: (i64, i64)) -> Facts {
    let range = |(from, to)| TimeRange::new(ts(from), ts(to)).unwrap();
    Facts {
        id,
        entity: 1,
        prev: None,
        temporal: BiTemporalInterval::new(range(valid), range(recorded)),
        label: GLOBAL_INTERNER.intern("Person").unwrap(),
        endpoints: None,
        provenance: None,
        link_matches: true,
    }
}

fn write(id: u64, valid: (i64, i64), recorded: (i64, i64)) -> Facts {
    version(VersionId::new(id).unwrap(), valid, recorded)
}

fn copy(id: u64, valid: (i64, i64), recorded: (i64, i64)) -> Facts {
    version(VersionId::structural(id).unwrap(), valid, recorded)
}

/// Replay `versions`: the position of the first fault, or `None`.
fn first_fault(versions: &[Facts]) -> Option<usize> {
    let mut replay = Replay::new(versions);
    let mut next = 0;
    while next < versions.len() {
        match replay.step(next) {
            Ok(step) => {
                assert!(step.next > next, "every write moves the replay on");
                next = step.next;
            }
            Err((at, _)) => return Some(at),
        }
    }
    versions
        .iter()
        .zip(&replay.ends)
        .position(|(v, end)| !end.allows(v.temporal.transaction_time().end()))
}

/// Create at 10, update at 20, backfill at 15, then update at 20 again. The
/// backfilled version (position 4) stays open.
fn updated_and_backfilled() -> Vec<Facts> {
    vec![
        write(1, (10, OPEN), (100, 200)),
        copy(2, (10, 20), (200, 300)),
        write(3, (20, OPEN), (200, 300)),
        copy(4, (10, 15), (300, OPEN)),
        write(5, (15, 20), (300, OPEN)),
        copy(6, (20, OPEN), (300, 400)),
        write(7, (20, OPEN), (400, OPEN)),
    ]
}

/// `updated_and_backfilled` with its version at `at` replaced.
fn with(at: usize, version: Facts) -> Vec<Facts> {
    let mut versions = updated_and_backfilled();
    versions[at] = version;
    versions
}

#[test]
fn updates_and_backfills_replay() {
    assert_eq!(first_fault(&updated_and_backfilled()), None);
}

#[test]
fn a_changed_interval_is_found() {
    let cases = [
        (
            "carry-forward start",
            with(1, copy(2, (11, 20), (200, 300))),
            1,
        ),
        (
            "carry-forward end",
            with(1, copy(2, (10, 19), (200, 300))),
            1,
        ),
        (
            "carry-forward commit",
            with(1, copy(2, (10, 20), (199, 300))),
            1,
        ),
        ("backfill end", with(4, write(5, (15, 19), (300, OPEN))), 4),
        (
            "re-asserted head",
            with(5, copy(6, (20, 30), (300, 400))),
            5,
        ),
        (
            "closed by no write",
            with(4, write(5, (15, 20), (300, 400))),
            4,
        ),
        ("left open", with(0, write(1, (10, OPEN), (100, OPEN))), 0),
        (
            "closed too late",
            with(2, write(3, (20, OPEN), (200, 301))),
            2,
        ),
    ];
    for (what, versions, at) in cases {
        assert_eq!(first_fault(&versions), Some(at), "{what}");
    }
}

#[test]
fn a_structural_version_needs_a_write_that_makes_it() {
    // Before any write, after the last one, and next to another one.
    let first = [
        copy(1, (10, 20), (100, OPEN)),
        write(2, (20, OPEN), (100, OPEN)),
    ];
    assert_eq!(first_fault(&first), Some(0));
    let mut last = updated_and_backfilled();
    last.push(copy(8, (10, 15), (500, OPEN)));
    assert_eq!(first_fault(&last), Some(7));
    let mut twice = updated_and_backfilled();
    twice.insert(1, copy(8, (10, 20), (200, 300)));
    assert_eq!(first_fault(&twice), Some(1));
    // With an update that continues no earlier value.
    let unneeded = [
        write(1, (10, OPEN), (100, 200)),
        copy(2, (10, 10), (200, OPEN)),
        write(3, (10, OPEN), (200, OPEN)),
    ];
    assert_eq!(first_fault(&unneeded), Some(1));
}

#[test]
fn a_removed_structural_version_is_found() {
    let mut no_carry = updated_and_backfilled();
    no_carry.remove(3);
    assert_eq!(first_fault(&no_carry), Some(3));
    let mut no_head = updated_and_backfilled();
    no_head.truncate(5);
    assert_eq!(first_fault(&no_head), Some(4));
}

/// Before ADR-0061 an update closed the head and added nothing else.
#[test]
fn an_update_from_before_structural_versions_replays() {
    let later = |end| {
        [
            write(1, (10, OPEN), (100, end)),
            write(2, (20, OPEN), (200, 300)),
            write(3, (30, OPEN), (300, OPEN)),
        ]
    };
    assert_eq!(first_fault(&later(200)), None);
    assert_eq!(first_fault(&later(OPEN)), Some(0));
    let earlier = |end| {
        [
            write(1, (20, OPEN), (100, end)),
            write(2, (10, OPEN), (200, OPEN)),
        ]
    };
    assert_eq!(first_fault(&earlier(200)), None);
    assert_eq!(first_fault(&earlier(OPEN)), Some(0));
}

/// Create at 10, update at 20, then the `last` write at 300. `carry` is the
/// transaction end of the carry-forward.
fn then(last: (i64, i64), carry: i64) -> Vec<Facts> {
    vec![
        write(1, (10, OPEN), (100, 200)),
        copy(2, (10, 20), (200, carry)),
        write(3, (20, OPEN), (200, 300)),
        write(4, last, (300, OPEN)),
    ]
}

#[test]
fn a_delete_closes_every_slice() {
    assert_eq!(first_fault(&then((30, 30), 300)), None);
    assert_eq!(first_fault(&then((30, 30), OPEN)), Some(1));
}

#[test]
fn a_retraction_closes_only_the_head() {
    assert_eq!(first_fault(&then((20, 50), OPEN)), None);
    assert_eq!(first_fault(&then((20, 50), 300)), Some(1));
}

/// A delete at the head's start and a retraction to zero length store the same
/// version, so the other slices may be open or closed by it.
#[test]
fn a_zero_length_end_at_the_heads_start_is_either() {
    assert_eq!(first_fault(&then((20, 20), OPEN)), None);
    assert_eq!(first_fault(&then((20, 20), 300)), None);
    assert_eq!(first_fault(&then((20, 20), 250)), Some(1));
}

#[test]
fn a_withdrawal_carries_nothing() {
    let mut versions = then((30, 30), 300);
    versions.insert(3, copy(5, (20, 30), (300, OPEN)));
    assert_eq!(first_fault(&versions), Some(3));
}

// --- The storage walk ------------------------------------------------------

fn props(name: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("name", name).build()
}

/// Two people who know each other, and an update of each entity.
fn database() -> (AletheiaDB, [NodeId; 2], [EdgeId; 2]) {
    let db = AletheiaDB::new().unwrap();
    let a = db.create_node("Person", props("a")).unwrap();
    let b = db.create_node("Person", props("b")).unwrap();
    let ab = db.create_edge(a, b, "KNOWS", props("ab")).unwrap();
    let ba = db.create_edge(b, a, "KNOWS", props("ba")).unwrap();
    db.update_node_with_valid_time(a, props("a2"), None)
        .unwrap();
    db.update_edge_with_valid_time(ab, props("ab2"), None)
        .unwrap();
    assert_eq!(reason(&db, None), None, "control");
    (db, [a, b], [ab, ba])
}

fn reason(db: &AletheiaDB, scope: Option<(EntityKind, u64)>) -> Option<String> {
    check(&db.historical.read(), &db.current, scope).map(|f| f.reason)
}

fn assert_reason(db: &AletheiaDB, scope: Option<(EntityKind, u64)>, expected: &str) {
    let reason = reason(db, scope).expect("a fault");
    assert!(reason.contains(expected), "{reason}");
}

/// A copy of the head takes its place, so that nothing links the old head.
#[test]
fn a_version_that_no_chain_links_is_found() {
    let (db, [a, _], _) = database();
    {
        let mut hist = db.historical.write();
        let head = hist.get_current_node_version(a).unwrap();
        let mut stray = hist.get_node_version(head).unwrap().clone();
        stray.id = VersionId::new(900).unwrap();
        let recorded = stray.commit_timestamp;
        hist.insert_restored_node_version(stray).unwrap();
        let mut node = db.current.get_node(a).unwrap();
        node.current_version = VersionId::new(900).unwrap();
        db.current.update_node_direct(node, recorded).unwrap();
    }
    assert_reason(&db, None, "does not link");

    let (db, _, [ab, _]) = database();
    {
        let mut hist = db.historical.write();
        let head = hist.get_current_edge_version(ab).unwrap();
        let mut stray = hist.get_edge_version(head).unwrap().clone();
        stray.id = VersionId::new(900).unwrap();
        hist.insert_restored_edge_version(stray).unwrap();
        let mut edge = db.current.get_edge(ab).unwrap();
        edge.current_version = VersionId::new(900).unwrap();
        db.current.update_edge_direct(edge).unwrap();
    }
    assert_reason(&db, None, "does not link");
}

/// Point the `prev` link of node `a`'s head, or of its carry-forward, at `to`.
fn relink(from_structural: bool, to: VersionId) -> (AletheiaDB, NodeId) {
    let (db, [a, _], _) = database();
    {
        let mut hist = db.historical.write();
        let head = hist.get_current_node_version(a).unwrap();
        let mut version = hist.get_node_version(head).unwrap().clone();
        assert!(!version.id.is_structural());
        if from_structural {
            let carry = version.prev_version.unwrap();
            version = hist.get_node_version(carry).unwrap().clone();
            assert!(version.id.is_structural());
        }
        version.prev_version = Some(to);
        hist.tamper_node_version(version);
    }
    (db, a)
}

#[test]
fn a_link_to_a_missing_version_is_found() {
    let write = VersionId::new(900).unwrap();
    let structural = VersionId::structural(900).unwrap();
    for (from_structural, to) in [(true, write), (false, structural), (true, structural)] {
        let (db, a) = relink(from_structural, to);
        let scope = Some((EntityKind::Node, a.as_u64()));
        assert_reason(&db, scope, "links to a missing version");
    }
    // The leaf of a write binds its link to another write.
    let (db, a) = relink(false, write);
    assert_eq!(reason(&db, Some((EntityKind::Node, a.as_u64()))), None);
}

#[test]
fn a_link_to_another_entity_or_in_a_circle_is_found() {
    let (db, [a, b], _) = database();
    let (own, other) = {
        let hist = db.historical.read();
        let head = |n| hist.get_current_node_version(n).unwrap();
        (head(a), head(b))
    };
    let mut version = db.historical.read().get_node_version(own).unwrap().clone();
    version.prev_version = Some(other);
    db.historical.write().tamper_node_version(version.clone());
    assert_reason(&db, None, "another entity");
    version.prev_version = Some(own);
    db.historical.write().tamper_node_version(version);
    assert_reason(&db, None, "links to itself");
}

/// Import adjacency lists that give each node one edge.
fn import(db: &AletheiaDB, [a, b]: [NodeId; 2], outgoing: [EdgeId; 2], incoming: [EdgeId; 2]) {
    let nodes = vec![a.as_u64(), b.as_u64()];
    let ids = |edges: [EdgeId; 2]| edges.map(|e| e.as_u64()).to_vec();
    db.current.import_csr(
        nodes.clone(),
        vec![0, 1, 2],
        ids(outgoing),
        nodes,
        vec![0, 1, 2],
        ids(incoming),
    );
}

#[test]
fn swapped_adjacency_lists_are_found() {
    let (db, nodes, [ab, ba]) = database();
    let edge = Some((EntityKind::Edge, ab.as_u64()));
    import(&db, nodes, [ab, ba], [ba, ab]);
    assert_eq!(reason(&db, None), None, "control");
    assert_eq!(reason(&db, edge), None, "control");

    // One direction at a time, each list still one edge long.
    for (outgoing, incoming) in [([ba, ab], [ba, ab]), ([ab, ba], [ab, ba])] {
        import(&db, nodes, outgoing, incoming);
        assert_reason(&db, None, "adjacency lists differ");
        assert_reason(&db, edge, "adjacency lists differ");
    }
}
