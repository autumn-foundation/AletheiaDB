use super::*;

#[test]
fn test_new_creates_empty_index() {
    let index = IncrementalAdjacencyIndex::new();
    assert_eq!(index.frozen_edge_count(), 0);
    assert_eq!(index.delta_edge_count(), 0);
    assert_eq!(index.tombstone_count(), 0);
}

/// Retiring a tombstone while a reader still holds the pre-compaction CSR
/// resurrects the deleted edge: the retired CSR still contains it, and the
/// guard consults the tombstone map lazily while iterating, so once the
/// tombstone is gone that reader sees a deleted edge (Issue #3810).
///
/// `compact()` therefore only retires tombstones once nothing can still be
/// reading the CSR it just replaced. Without that check the first assertion
/// fails: the tombstone is retired while the guard is live.
///
/// The guard is held on a *separate* thread from the compaction. Taking a
/// shard guard and then the compaction lock on one thread is the deadlock
/// hazard documented in CLAUDE.md, because compaction's retire pass needs
/// the same shard.
#[test]
fn tombstones_are_not_retired_while_a_reader_holds_the_retired_csr() {
    use crate::core::interning::InternedString;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    let index = Arc::new(IncrementalAdjacencyIndex::new());
    let node = NodeId::new(1).unwrap();
    let label = InternedString::from_raw(1);
    let doomed = EdgeId::new(1).unwrap();

    index.insert(
        node,
        AdjacencyEntry::new(NodeId::new(2).unwrap(), doomed, label),
    );
    index.insert(
        node,
        AdjacencyEntry::new(NodeId::new(3).unwrap(), EdgeId::new(2).unwrap(), label),
    );
    index.compact();
    assert_eq!(index.frozen_edge_count(), 2, "setup: both edges frozen");
    assert_eq!(index.delta_edge_count(), 0, "setup: delta drained");

    index.delete(doomed);
    assert_eq!(index.tombstone_count(), 1, "setup: one tombstone pending");

    let guard_taken = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));

    let reader = {
        let index = Arc::clone(&index);
        let guard_taken = Arc::clone(&guard_taken);
        let release = Arc::clone(&release);
        std::thread::spawn(move || {
            // Pins the CSR that the compaction below is about to retire.
            // The delta is empty, so this guard holds no delta shard lock
            // and cannot block compaction's retire pass.
            let guard = index.get_adjacency(node);
            guard_taken.store(true, Ordering::Release);

            // Bounded so a regression cannot hang the suite: on the happy
            // path `release` is set as soon as the compaction returns.
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut saw_doomed = false;
            while !release.load(Ordering::Acquire) && Instant::now() < deadline {
                saw_doomed |= guard.iter().any(|e| e.edge_id == doomed);
                std::thread::yield_now();
            }
            saw_doomed
        })
    };

    // Make sure the guard really is held before compacting.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !guard_taken.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert!(
        guard_taken.load(Ordering::Acquire),
        "reader never acquired its guard"
    );

    index.compact();

    // The guard is still live, so the tombstone must have been deferred
    // rather than retired underneath it.
    let deferred = index.tombstone_count();
    release.store(true, Ordering::Release);
    let saw_doomed = reader.join().expect("reader thread panicked");

    assert_eq!(
        deferred, 1,
        "the tombstone was retired while a reader still held the retired CSR"
    );
    assert!(
        !saw_doomed,
        "the deleted edge became visible to a reader holding the retired CSR"
    );

    // Once no reader holds it, a later compaction retires the tombstone and
    // the edge is gone for good.
    index.compact();
    assert_eq!(index.tombstone_count(), 0, "tombstone never retired");
    assert_eq!(
        index.frozen_edge_count(),
        1,
        "the deleted edge must be gone"
    );
    let remaining = index.get_adjacency(node);
    assert!(
        remaining.iter().all(|e| e.edge_id != doomed),
        "the deleted edge survived compaction"
    );
}

/// Two compactions running at once must not lose edges (Issue #3810).
///
/// Each compaction snapshots `frozen`, drains the delta into a *local*
/// buffer, and stores a rebuilt CSR. Without serialization, both snapshot
/// the same frozen CSR while only one drains a given delta entry, and the
/// later store silently drops the other's edges. Background maintenance
/// makes this interleaving reachable in production (the worker can run
/// while an explicit `compact_adjacency()` is in flight).
#[test]
fn concurrent_compaction_does_not_lose_edges() {
    use crate::core::interning::InternedString;
    use std::sync::atomic::AtomicBool;

    const EDGES: u64 = 4_000;

    let index = Arc::new(IncrementalAdjacencyIndex::new());
    let node = NodeId::new(1).unwrap();
    let done = Arc::new(AtomicBool::new(false));

    let writer = {
        let index = Arc::clone(&index);
        let done = Arc::clone(&done);
        thread::spawn(move || {
            for i in 1..=EDGES {
                index.insert(
                    node,
                    AdjacencyEntry::new(
                        NodeId::new(i + 1).unwrap(),
                        EdgeId::new(i).unwrap(),
                        InternedString::from_raw(1),
                    ),
                );
            }
            done.store(true, Ordering::SeqCst);
        })
    };

    let compactors: Vec<_> = (0..3)
        .map(|_| {
            let index = Arc::clone(&index);
            let done = Arc::clone(&done);
            thread::spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    index.compact();
                }
            })
        })
        .collect();

    writer.join().unwrap();
    for c in compactors {
        c.join().unwrap();
    }
    index.compact();

    let guard = index.get_adjacency(node);
    let mut seen: Vec<u64> = guard.iter().map(|e| e.edge_id.as_u64()).collect();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(
        seen.len() as u64,
        EDGES,
        "concurrent compaction lost {} edges",
        EDGES - seen.len() as u64
    );
}

/// A compaction interrupted between publishing the CSR and retiring the
/// delta must not leave duplicates behind (Issue #3810).
///
/// `AdjacencyIndex::build` does not de-duplicate, so the next compaction
/// would otherwise collect the same edge twice -- once from the frozen CSR
/// the interrupted run published, once from the delta it never retired --
/// and the duplicate would be permanent (and served from the fast path).
#[test]
fn compaction_recovers_from_an_interrupted_publish() {
    use crate::core::interning::InternedString;

    let index = IncrementalAdjacencyIndex::new();
    let node = NodeId::new(1).unwrap();
    for i in 1..=5u64 {
        index.insert(
            node,
            AdjacencyEntry::new(
                NodeId::new(i + 1).unwrap(),
                EdgeId::new(i).unwrap(),
                InternedString::from_raw(1),
            ),
        );
    }

    // Panic inside the publish window: the CSR is live and already carries
    // the delta entries, which were never retired. The maintenance worker
    // catches the panic and keeps servicing the index, so the next
    // compaction has to cope with frozen and delta overlapping.
    index.test_inject_panic_after_publish();
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| index.compact()));
    assert!(interrupted.is_err());

    index.compact();

    let guard = index.get_adjacency(node);
    let mut seen: Vec<u64> = guard.iter().map(|e| e.edge_id.as_u64()).collect();
    let total = seen.len();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), 5, "edges lost");
    assert_eq!(total, 5, "edges duplicated by the interrupted publish");
}

/// Inside a publish window an entry present in BOTH layers is emitted
/// exactly once (Issue #3810).
#[test]
fn a_publish_window_de_duplicates_the_overlapping_entry() {
    use crate::core::interning::InternedString;

    let index = IncrementalAdjacencyIndex::new();
    let node = NodeId::new(1).unwrap();
    let entry = AdjacencyEntry::new(
        NodeId::new(2).unwrap(),
        EdgeId::new(1).unwrap(),
        InternedString::from_raw(1),
    );

    // Frozen carries the edge...
    index.insert(node, entry);
    index.compact();
    assert_eq!(index.frozen_edge_count(), 1);

    // ... and so does the delta, which is exactly the state compaction
    // leaves behind between publishing the CSR and retiring the delta.
    index.insert(node, entry);
    index.publish_window.store(true, Ordering::Release);

    let guard = index.get_adjacency(node);
    assert!(guard.delta_entry_is_duplicate(&entry));
    assert_eq!(
        guard.iter().count(),
        1,
        "an entry in both layers must be emitted once"
    );
    assert_eq!(guard.len(), 1);
    drop(guard);

    // With the window closed the delta entry is a genuine second edge
    // again (which is why the flag must be set before the CSR is published).
    index.publish_window.store(false, Ordering::Release);
    assert_eq!(index.get_adjacency(node).iter().count(), 2);
}

/// `append_edge_ids` uses the de-duplicating reader. Inside a publish
/// window it appends an entry in both layers once (Issue #3808).
#[test]
fn append_edge_ids_de_duplicates_inside_a_publish_window() {
    use crate::core::interning::InternedString;

    let index = IncrementalAdjacencyIndex::new();
    let node = NodeId::new(1).unwrap();
    let knows = InternedString::from_raw(1);
    let likes = InternedString::from_raw(2);
    let entry = AdjacencyEntry::new(NodeId::new(2).unwrap(), EdgeId::new(1).unwrap(), knows);
    let other = AdjacencyEntry::new(NodeId::new(3).unwrap(), EdgeId::new(2).unwrap(), likes);

    index.insert(node, entry);
    index.compact();
    index.insert(node, entry);
    index.insert(node, other);
    index.publish_window.store(true, Ordering::Release);

    let guard = index.get_adjacency(node);
    let mut out = vec![EdgeId::new(99).unwrap()];
    assert_eq!(guard.append_edge_ids(&mut out), 2);
    assert_eq!(
        out,
        vec![
            EdgeId::new(99).unwrap(),
            EdgeId::new(1).unwrap(),
            EdgeId::new(2).unwrap()
        ]
    );

    out.clear();
    assert_eq!(guard.append_edge_ids_with_label(knows, &mut out), 1);
    assert_eq!(out, vec![EdgeId::new(1).unwrap()]);
    drop(guard);
    index.publish_window.store(false, Ordering::Release);
}

/// The publish-window flag must not survive a panic: a stuck flag would
/// permanently push every merged read onto the de-duplicating path.
#[test]
fn an_interrupted_compaction_closes_its_publish_window() {
    use crate::core::interning::InternedString;

    let index = IncrementalAdjacencyIndex::new();
    let node = NodeId::new(1).unwrap();
    index.insert(
        node,
        AdjacencyEntry::new(
            NodeId::new(2).unwrap(),
            EdgeId::new(1).unwrap(),
            InternedString::from_raw(1),
        ),
    );

    index.test_inject_panic_after_publish();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| index.compact()));

    assert!(!index.publish_window.load(Ordering::Acquire));
    assert!(index.interrupted_publish.load(Ordering::Acquire));
}

/// Compacting an already-compacted index is a cheap no-op, not a full
/// O(E log E) rebuild (the index-load path and `compact_adjacency()` both
/// call it unconditionally).
#[test]
fn compacting_a_clean_index_does_not_rebuild() {
    use crate::core::interning::InternedString;

    let index = IncrementalAdjacencyIndex::new();
    let node = NodeId::new(1).unwrap();
    index.insert(
        node,
        AdjacencyEntry::new(
            NodeId::new(2).unwrap(),
            EdgeId::new(1).unwrap(),
            InternedString::from_raw(1),
        ),
    );
    index.compact();

    let first = Arc::as_ptr(&index.frozen.load_full());
    index.compact();
    let second = Arc::as_ptr(&index.frozen.load_full());
    assert_eq!(first, second, "a no-op compaction rebuilt the CSR anyway");
    assert_eq!(index.frozen_edge_count(), 1);
}

/// `try_compact` yields rather than queueing behind an in-flight compaction.
#[test]
fn try_compact_yields_to_an_in_flight_compaction() {
    let index = IncrementalAdjacencyIndex::new();
    let held = index.compaction_lock.lock();
    assert!(
        !index.try_compact(),
        "try_compact must report that it did not run"
    );
    drop(held);
    assert!(index.try_compact());
}

/// `try_compact` reports whether it did the work, and never blocks.
#[test]
fn try_compact_reports_whether_it_ran() {
    use crate::core::interning::InternedString;

    let index = IncrementalAdjacencyIndex::new();
    let node = NodeId::new(1).unwrap();
    index.insert(
        node,
        AdjacencyEntry::new(
            NodeId::new(2).unwrap(),
            EdgeId::new(1).unwrap(),
            InternedString::from_raw(1),
        ),
    );
    assert!(index.try_compact());
    assert_eq!(index.delta_edge_count(), 0);
    assert_eq!(index.frozen_edge_count(), 1);
}

#[test]
fn test_guard_capacity_hint_and_fast_len() {
    use crate::core::interning::InternedString;
    let index = IncrementalAdjacencyIndex::new();
    let node = NodeId::new(1).unwrap();

    {
        let guard = index.get_adjacency(node);
        // Empty index
        assert_eq!(guard.capacity_hint(), 0);
        assert_eq!(guard.fast_len(), Some(0));
    }

    // Add to delta
    let entry = AdjacencyEntry::new(
        NodeId::new(2).unwrap(),
        EdgeId::new(1).unwrap(),
        InternedString::from_raw(1),
    );
    index.insert(node, entry);

    {
        let guard = index.get_adjacency(node);
        assert_eq!(guard.capacity_hint(), 1);
        assert_eq!(guard.fast_len(), None); // Not fast path anymore because delta is not empty
    }

    // Compact
    index.compact();

    {
        let guard = index.get_adjacency(node);
        assert_eq!(guard.capacity_hint(), 1);
        assert_eq!(guard.fast_len(), Some(1));
    }

    // Add tombstone
    index.delete(EdgeId::new(1).unwrap());

    {
        let guard = index.get_adjacency(node);
        assert_eq!(guard.capacity_hint(), 1); // capacity_hint is upper bound, doesn't account for tombstones
        assert_eq!(guard.fast_len(), None); // Not fast path anymore because tombstones exist
    }
}

#[test]
fn test_guard_frozen_slice() {
    use crate::core::interning::InternedString;
    let index = IncrementalAdjacencyIndex::new();
    let node = NodeId::new(1).unwrap();

    // Empty index: frozen_slice returns empty slice
    let guard = index.get_adjacency(node);
    assert!(guard.frozen_slice().is_empty());
    drop(guard);

    // Insert and compact so the entry lands in the frozen layer
    let edge = EdgeId::new(1).unwrap();
    let entry = AdjacencyEntry::new(NodeId::new(2).unwrap(), edge, InternedString::from_raw(1));
    index.insert(node, entry);
    index.compact();

    let guard = index.get_adjacency(node);
    assert_eq!(guard.frozen_slice().len(), 1);
    assert_eq!(guard.frozen_slice()[0].edge_id, edge);
}

#[test]
fn test_guard_delta_slice() {
    use crate::core::interning::InternedString;
    let index = IncrementalAdjacencyIndex::new();
    let node = NodeId::new(1).unwrap();

    // No delta yet: delta_slice returns empty slice (unwrap_or path)
    let guard = index.get_adjacency(node);
    assert!(guard.delta_slice().is_empty());
    drop(guard);

    // After insert (before compact): delta_slice returns the entry
    let edge = EdgeId::new(1).unwrap();
    let entry = AdjacencyEntry::new(NodeId::new(2).unwrap(), edge, InternedString::from_raw(1));
    index.insert(node, entry);

    let guard = index.get_adjacency(node);
    assert_eq!(guard.delta_slice().len(), 1);
    assert_eq!(guard.delta_slice()[0].edge_id, edge);
}

#[test]
fn test_guard_is_tombstoned() {
    use crate::core::interning::InternedString;
    let index = IncrementalAdjacencyIndex::new();
    let node = NodeId::new(1).unwrap();
    let edge = EdgeId::new(1).unwrap();
    let other_edge = EdgeId::new(2).unwrap();

    let entry = AdjacencyEntry::new(NodeId::new(2).unwrap(), edge, InternedString::from_raw(1));
    index.insert(node, entry);
    index.compact();

    // Fast path: no tombstones, is_tombstoned always returns false
    let guard = index.get_adjacency(node);
    assert!(!guard.is_tombstoned(edge));
    drop(guard);

    // Delete the edge: now is_tombstoned returns true for that edge
    index.delete(edge);

    let guard = index.get_adjacency(node);
    assert!(guard.is_tombstoned(edge));
    assert!(!guard.is_tombstoned(other_edge));
}
