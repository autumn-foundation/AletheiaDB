use super::*;
use crate::core::id::{EdgeId, NodeId};

fn node_ref(node: u64, version: u64) -> LineageRef {
    LineageRef::new(
        NodeId::new(node).expect("valid node id"),
        VersionId::new(version).expect("valid version id"),
    )
}

fn ts(micros: i64) -> Timestamp {
    Timestamp::new_unchecked(micros, 0)
}

#[test]
fn record_and_read_direct_upstream() {
    let store = LineageStore::new();
    let derived = node_ref(1, 100);
    let s1 = node_ref(2, 10);
    let s2 = node_ref(3, 11);
    store
        .record(derived, vec![s1, s2], ts(1000))
        .expect("record ok");

    let sources = store.direct_upstream(derived.version);
    assert_eq!(sources, vec![s1, s2]);
    assert_eq!(store.len(), 1);
}

#[test]
fn empty_sources_records_nothing() {
    let store = LineageStore::new();
    let derived = node_ref(1, 100);
    store.record(derived, vec![], ts(1)).expect("no-op ok");
    assert!(store.is_empty());
}

#[test]
fn self_derivation_rejected() {
    let store = LineageStore::new();
    let derived = node_ref(1, 100);
    let err = store
        .record(derived, vec![node_ref(1, 100)], ts(1))
        .expect_err("must reject");
    assert_eq!(err, LineageError::SelfDerivation(derived.version));
}

#[test]
fn duplicate_sources_deduplicated() {
    let store = LineageStore::new();
    let derived = node_ref(1, 100);
    let s1 = node_ref(2, 10);
    store
        .record(derived, vec![s1, s1, s1], ts(1))
        .expect("record ok");
    assert_eq!(store.direct_upstream(derived.version), vec![s1]);
}

#[test]
fn already_recorded_rejected() {
    let store = LineageStore::new();
    let derived = node_ref(1, 100);
    store
        .record(derived, vec![node_ref(2, 10)], ts(1))
        .expect("first ok");
    let err = store
        .record(derived, vec![node_ref(3, 11)], ts(2))
        .expect_err("second rejected");
    assert_eq!(err, LineageError::AlreadyRecorded(derived.version));
}

#[test]
fn transitive_cycle_rejected_at_store_level() {
    // A(v30) <- B(v20) <- C(v10), then declare C(v10) derived from A(v30):
    // walking upstream from A reaches C -> cycle.
    let store = LineageStore::new();
    let a = node_ref(1, 30);
    let b = node_ref(2, 20);
    let c = node_ref(3, 10);
    store.record(a, vec![b], ts(1)).expect("a<-b");
    store.record(b, vec![c], ts(2)).expect("b<-c");
    let err = store.record(c, vec![a], ts(3)).expect_err("cycle");
    match err {
        LineageError::CycleDetected { path } => {
            assert_eq!(path.first(), Some(&a.version));
            assert_eq!(path.last(), Some(&c.version));
        }
        other => panic!("expected cycle, got {other:?}"),
    }
}

#[test]
fn upstream_closure_transitive_with_depth() {
    // D(v300) <- C(v200) <- B(v100) <- A(v10)
    let store = LineageStore::new();
    let d = node_ref(4, 300);
    let c = node_ref(3, 200);
    let b = node_ref(2, 100);
    let a = node_ref(1, 10);
    store.record(d, vec![c], ts(1)).unwrap();
    store.record(c, vec![b], ts(1)).unwrap();
    store.record(b, vec![a], ts(1)).unwrap();

    // Full closure.
    let closure = store.upstream_closure(d, LineageQueryOptions::new());
    let versions: Vec<u64> = closure
        .entries
        .iter()
        .map(|e| e.reference.version.as_u64())
        .collect();
    assert_eq!(versions, vec![200, 100, 10]);
    assert_eq!(closure.entries[0].depth, 1);
    assert_eq!(closure.entries[2].depth, 3);
    assert!(!closure.has_more);

    // Depth-limited to 1 hop: only C, has_more set.
    let shallow = store.upstream_closure(d, LineageQueryOptions::new().with_max_depth(1));
    assert_eq!(shallow.count(), 1);
    assert_eq!(shallow.entries[0].reference, c);
    assert!(shallow.has_more);
}

#[test]
fn downstream_closure_blast_radius() {
    // A(v10) is the poisoned input. B and C derived from A; D derived from B.
    let store = LineageStore::new();
    let a = node_ref(1, 10);
    let b = node_ref(2, 20);
    let c = node_ref(3, 30);
    let d = node_ref(4, 40);
    store.record(b, vec![a], ts(1)).unwrap();
    store.record(c, vec![a], ts(1)).unwrap();
    store.record(d, vec![b], ts(1)).unwrap();

    let closure = store.downstream_closure(a, LineageQueryOptions::new());
    assert_eq!(closure.count(), 3);
    let mut versions: Vec<u64> = closure
        .entries
        .iter()
        .map(|e| e.reference.version.as_u64())
        .collect();
    versions.sort_unstable();
    assert_eq!(versions, vec![20, 30, 40]);
    // B and C at depth 1, D at depth 2.
    let d_entry = closure.entries.iter().find(|e| e.reference == d).unwrap();
    assert_eq!(d_entry.depth, 2);
    assert_eq!(closure.max_depth(), 2);
}

#[test]
fn downstream_limit_sets_has_more() {
    let store = LineageStore::new();
    let a = node_ref(1, 10);
    for (i, v) in (20..25).enumerate() {
        store
            .record(node_ref(2 + i as u64, v), vec![a], ts(1))
            .unwrap();
    }
    let closure = store.downstream_closure(a, LineageQueryOptions::new().with_limit(2));
    assert_eq!(closure.count(), 2);
    assert!(closure.has_more);
}

#[test]
fn as_of_hides_later_recorded_lineage() {
    let store = LineageStore::new();
    let b = node_ref(2, 20);
    let a = node_ref(1, 10);
    // Lineage recorded at tx time 5000.
    store.record(b, vec![a], ts(5000)).unwrap();

    // AS OF before the record: closure is empty.
    let before = store.upstream_closure(b, LineageQueryOptions::new().with_as_of(ts(4000)));
    assert_eq!(before.count(), 0);
    // AS OF at/after the record: closure resolves.
    let after = store.upstream_closure(b, LineageQueryOptions::new().with_as_of(ts(5000)));
    assert_eq!(after.count(), 1);
    assert_eq!(after.entries[0].reference, a);
}

#[test]
fn version_pinning_survives_input_supersession() {
    // B(v20) derived from A's OLD version v10. A is later updated to v11.
    // The pinned upstream ref must remain v10, not v11.
    let store = LineageStore::new();
    let a_old = node_ref(1, 10);
    let b = node_ref(2, 20);
    store.record(b, vec![a_old], ts(1)).unwrap();

    let closure = store.upstream_closure(b, LineageQueryOptions::new());
    assert_eq!(
        closure.entries[0].reference.version,
        VersionId::new(10).unwrap()
    );
}

#[test]
fn edge_derived_from_nodes() {
    // An edge fact can be derived from node facts (cross-kind lineage).
    let store = LineageStore::new();
    let edge = LineageRef::new(EdgeId::new(7).unwrap(), VersionId::new(500).unwrap());
    let n1 = node_ref(1, 10);
    let n2 = node_ref(2, 11);
    store.record(edge, vec![n1, n2], ts(1)).unwrap();
    assert_eq!(store.direct_upstream(edge.version), vec![n1, n2]);
    // Downstream of a node reaches the edge.
    let closure = store.downstream_closure(n1, LineageQueryOptions::new());
    assert_eq!(closure.count(), 1);
    assert_eq!(closure.entries[0].reference, edge);
}

#[test]
fn explicit_two_cycle_rejected() {
    // record(a <- b) then record(b <- a): walking upstream from a reaches b
    // whose only source is a's derived version -> the second record closes
    // a 2-cycle and must be rejected.
    let store = LineageStore::new();
    let a = node_ref(1, 20);
    let b = node_ref(2, 10);
    store.record(a, vec![b], ts(1)).expect("a<-b");
    let err = store.record(b, vec![a], ts(2)).expect_err("2-cycle");
    match err {
        LineageError::CycleDetected { path } => {
            assert_eq!(path.first(), Some(&a.version));
            assert_eq!(path.last(), Some(&b.version));
        }
        other => panic!("expected cycle, got {other:?}"),
    }
}

#[test]
fn depth_boundary_exact_vs_one_past() {
    // Chain D(v40) <- C(v30) <- B(v20) <- A(v10): 3 hops total.
    let store = LineageStore::new();
    let d = node_ref(4, 40);
    let c = node_ref(3, 30);
    let b = node_ref(2, 20);
    let a = node_ref(1, 10);
    store.record(d, vec![c], ts(1)).unwrap();
    store.record(c, vec![b], ts(1)).unwrap();
    store.record(b, vec![a], ts(1)).unwrap();

    // Exactly at the chain length: full closure, nothing beyond -> no has_more.
    let exact = store.upstream_closure(d, LineageQueryOptions::new().with_max_depth(3));
    assert_eq!(exact.count(), 3);
    assert!(!exact.has_more);

    // One hop short: A unreached, has_more set.
    let one_short = store.upstream_closure(d, LineageQueryOptions::new().with_max_depth(2));
    assert_eq!(one_short.count(), 2);
    assert!(one_short.has_more);

    // One past the chain length: identical to exact, still no has_more.
    let one_past = store.upstream_closure(d, LineageQueryOptions::new().with_max_depth(4));
    assert_eq!(one_past.count(), 3);
    assert!(!one_past.has_more);
}

#[test]
fn has_more_false_when_limit_equals_count_exactly() {
    // A has exactly 3 direct downstream facts.
    let store = LineageStore::new();
    let a = node_ref(1, 10);
    store.record(node_ref(2, 20), vec![a], ts(1)).unwrap();
    store.record(node_ref(3, 30), vec![a], ts(1)).unwrap();
    store.record(node_ref(4, 40), vec![a], ts(1)).unwrap();

    // limit == count: all returned, no has_more (traversal exhausted the
    // graph without hitting the cap mid-expansion).
    let exact = store.downstream_closure(a, LineageQueryOptions::new().with_limit(3));
    assert_eq!(exact.count(), 3);
    assert!(!exact.has_more);

    // limit one below count: has_more set.
    let under = store.downstream_closure(a, LineageQueryOptions::new().with_limit(2));
    assert_eq!(under.count(), 2);
    assert!(under.has_more);
}

#[test]
fn concurrent_records_from_shared_source_no_lost_updates() {
    // N threads each record a DISTINCT derived version from one shared
    // source. The check-then-act critical section must be atomic, so every
    // record survives (write-once is not violated by a lost update) and the
    // downstream closure of the shared source counts exactly N.
    use std::sync::Arc;
    use std::thread;

    const N: u64 = 64;
    let store = Arc::new(LineageStore::new());
    let source = node_ref(1, 1);

    let mut handles = Vec::new();
    for i in 0..N {
        let store = Arc::clone(&store);
        handles.push(thread::spawn(move || {
            // Distinct derived version ids (>= 100) per thread.
            let derived = node_ref(100 + i, 100 + i);
            store
                .record(derived, vec![source], ts(1))
                .expect("distinct derived version records cleanly");
        }));
    }
    for h in handles {
        h.join().expect("thread panicked");
    }

    assert_eq!(store.len(), N as usize);
    let closure = store.downstream_closure(
        source,
        LineageQueryOptions::new().with_limit(N as usize + 10),
    );
    assert_eq!(closure.count(), N as usize);
    assert!(!closure.has_more);
}

#[test]
fn diamond_deduplicates_shared_ancestor() {
    // D <- B <- A and D <- C <- A: A reached once, at its minimum depth.
    let store = LineageStore::new();
    let a = node_ref(1, 10);
    let b = node_ref(2, 20);
    let c = node_ref(3, 30);
    let d = node_ref(4, 40);
    store.record(b, vec![a], ts(1)).unwrap();
    store.record(c, vec![a], ts(1)).unwrap();
    store.record(d, vec![b, c], ts(1)).unwrap();

    let closure = store.upstream_closure(d, LineageQueryOptions::new());
    // B, C at depth 1; A once at depth 2.
    assert_eq!(closure.count(), 3);
    let a_entries: Vec<_> = closure
        .entries
        .iter()
        .filter(|e| e.reference == a)
        .collect();
    assert_eq!(a_entries.len(), 1);
    assert_eq!(a_entries[0].depth, 2);
}

#[test]
fn records_returns_every_derivation() {
    let store = LineageStore::new();
    assert!(store.records().is_empty());
    let a = node_ref(1, 10);
    let b = node_ref(2, 20);
    let c = node_ref(3, 30);
    store.record(b, vec![a], ts(1)).expect("record b");
    store.record(c, vec![a, b], ts(2)).expect("record c");

    let mut records = store.records();
    records.sort_by_key(|r| r.derived.version);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].derived, b);
    assert_eq!(records[0].sources, vec![a]);
    assert_eq!(records[1].derived, c);
    assert_eq!(records[1].sources, vec![a, b]);
    assert_eq!(records[1].recorded_at, ts(2));
}

#[test]
fn fact_status_tokens_are_stable() {
    assert_eq!(FactStatus::Current.as_str(), "current");
    assert_eq!(FactStatus::Superseded.as_str(), "superseded");
    assert_eq!(FactStatus::Absent.as_str(), "absent");
    // The old path keeps naming the same type.
    let old: crate::db::lineage::FactStatus = FactStatus::Absent;
    assert_eq!(old, FactStatus::Absent);
}
