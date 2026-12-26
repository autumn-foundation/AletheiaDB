use super::*;
use crate::core::hlc::HybridTimestamp;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMap;

fn ts(v: i64) -> Timestamp {
    HybridTimestamp::new_unchecked(v, 0)
}

fn create_node_op(id: u64) -> WalOperation {
    WalOperation::CreateNode {
        version_id: None,
        node_id: crate::core::NodeId::new(id).unwrap(),
        label: GLOBAL_INTERNER.intern("ApplyTest").unwrap(),
        properties: PropertyMap::new(),
        valid_from: ts(1),
        provenance: None,
    }
}

fn framed(lsn: u64, op: WalOperation, timestamp: Timestamp) -> WalEntry {
    WalEntry {
        lsn: LSN(lsn),
        timestamp,
        operation: op,
        checksum: 0,
        framed: true,
        segment_version: None,
    }
}

fn legacy(lsn: u64, op: WalOperation, timestamp: Timestamp) -> WalEntry {
    WalEntry {
        lsn: LSN(lsn),
        timestamp,
        operation: op,
        checksum: 0,
        framed: false,
        segment_version: None,
    }
}

#[test]
fn boundary_none_for_empty_batch() {
    assert_eq!(last_complete_frame_boundary(&[]), None);
}

#[test]
fn boundary_none_for_open_incomplete_frame() {
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
    ];
    assert_eq!(last_complete_frame_boundary(&entries), None);
}

#[test]
fn boundary_at_commit_tx_for_complete_frame() {
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(
            3,
            WalOperation::CommitTx {
                tx_id: 1,
                entry_count: 1,
                commit_timestamp: ts(100),
            },
            ts(12),
        ),
    ];
    assert_eq!(last_complete_frame_boundary(&entries), Some(2));
}

#[test]
fn boundary_stays_at_last_complete_frame_when_tail_is_open() {
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(
            3,
            WalOperation::CommitTx {
                tx_id: 1,
                entry_count: 1,
                commit_timestamp: ts(100),
            },
            ts(12),
        ),
        framed(4, WalOperation::BeginTx { tx_id: 2 }, ts(13)),
        framed(5, create_node_op(2), ts(14)),
        // tx 2's CommitTx has not arrived yet.
    ];
    assert_eq!(last_complete_frame_boundary(&entries), Some(2));
}

#[test]
fn boundary_advances_across_multiple_complete_frames() {
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(
            3,
            WalOperation::CommitTx {
                tx_id: 1,
                entry_count: 1,
                commit_timestamp: ts(100),
            },
            ts(12),
        ),
        framed(4, WalOperation::BeginTx { tx_id: 2 }, ts(13)),
        framed(5, create_node_op(2), ts(14)),
        framed(
            6,
            WalOperation::CommitTx {
                tx_id: 2,
                entry_count: 1,
                commit_timestamp: ts(200),
            },
            ts(15),
        ),
    ];
    assert_eq!(last_complete_frame_boundary(&entries), Some(5));
}

#[test]
fn boundary_immediate_for_legacy_unframed_entries() {
    let entries = vec![
        legacy(1, create_node_op(1), ts(50)),
        legacy(2, create_node_op(2), ts(60)),
    ];
    assert_eq!(last_complete_frame_boundary(&entries), Some(1));
}

#[test]
fn boundary_rejects_frame_with_entry_count_mismatch() {
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(
            3,
            WalOperation::CommitTx {
                tx_id: 1,
                entry_count: 5,
                commit_timestamp: ts(100),
            },
            ts(12),
        ),
    ];
    assert_eq!(last_complete_frame_boundary(&entries), None);
}

#[test]
fn max_applied_timestamp_uses_commit_marker() {
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(
            3,
            WalOperation::CommitTx {
                tx_id: 1,
                entry_count: 1,
                commit_timestamp: ts(999),
            },
            ts(12),
        ),
    ];
    assert_eq!(max_applied_timestamp(&entries), Some(ts(999)));
}

/// Issue #4184: append times are not commits. The next commit can have an
/// earlier timestamp than they do.
#[test]
fn newest_commit_timestamp_ignores_append_times() {
    let mut entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(500)),
        framed(2, create_node_op(1), ts(501)),
        framed(
            3,
            WalOperation::CommitTx {
                tx_id: 1,
                entry_count: 1,
                commit_timestamp: ts(100),
            },
            ts(502),
        ),
        framed(
            4,
            WalOperation::Checkpoint {
                lsn: LSN(3),
                timestamp: ts(503),
            },
            ts(503),
        ),
    ];
    assert_eq!(newest_commit_timestamp(&entries), Some(ts(100)));

    // A data op outside a frame is recorded at its own timestamp.
    entries.push(framed(5, create_node_op(2), ts(200)));
    assert_eq!(newest_commit_timestamp(&entries), Some(ts(200)));
    assert_eq!(newest_commit_timestamp(&[]), None);
}

#[test]
fn max_applied_timestamp_none_for_empty() {
    assert_eq!(max_applied_timestamp(&[]), None);
}

fn create_edge_op(id: u64, source: u64, target: u64) -> WalOperation {
    WalOperation::CreateEdge {
        version_id: None,
        edge_id: crate::core::id::EdgeId::new(id).unwrap(),
        source: crate::core::NodeId::new(source).unwrap(),
        target: crate::core::NodeId::new(target).unwrap(),
        label: GLOBAL_INTERNER.intern("KNOWS").unwrap(),
        properties: PropertyMap::new(),
        valid_from: ts(1),
        provenance: None,
    }
}

fn test_handles() -> (tempfile::TempDir, ReplicaStorageHandles) {
    use crate::core::constraint::ConstraintRegistry;
    use crate::core::id::IdGenerator;
    use crate::storage::wal::concurrent_system::{ConcurrentWalSystem, ConcurrentWalSystemConfig};

    let dir = tempfile::tempdir().unwrap();
    let wal_config = ConcurrentWalSystemConfig::new(dir.path().join("wal"));
    let wal = Arc::new(ConcurrentWalSystem::new(wal_config).unwrap());

    let handles = ReplicaStorageHandles {
        current: Arc::new(CurrentStorage::new()),
        historical: Arc::new(RwLock::new(HistoricalStorage::new())),
        temporal_indexes: Arc::new(TemporalIndexes::new()),
        wal,
        node_id_gen: Arc::new(IdGenerator::new()),
        edge_id_gen: Arc::new(IdGenerator::new()),
        version_id_gen: Arc::new(IdGenerator::new()),
        constraint_registry: Arc::new(ConstraintRegistry::new()),
        current_timestamp: Arc::new(crate::core::commit_clock::CommitClock::new(ts(1))),
        changefeed: Arc::new(ChangefeedBroadcaster::new()),
        persistence: None,
    };
    (dir, handles)
}

/// Regression check for the torn-frame-safety integration test: a
/// replayed `CreateEdge` inside a multi-op frame must update BOTH the
/// edge map AND the outgoing/incoming adjacency index, atomically with
/// its endpoint nodes' creation.
#[test]
fn apply_replica_batch_updates_adjacency_for_new_edge_in_one_frame() {
    let (_dir, handles) = test_handles();

    let mut pending = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(3, create_node_op(2), ts(12)),
        framed(4, create_edge_op(1, 1, 2), ts(13)),
        framed(
            5,
            WalOperation::CommitTx {
                tx_id: 1,
                entry_count: 3,
                commit_timestamp: ts(100),
            },
            ts(14),
        ),
    ];

    let applied = apply_replica_batch(&handles, &mut pending).expect("apply must succeed");
    assert!(applied.is_some(), "the complete frame must be applied");
    assert!(pending.is_empty(), "nothing should remain buffered");

    let node_a = crate::core::NodeId::new(1).unwrap();
    assert!(handles.current.get_node(node_a).is_ok());
    assert!(
        handles
            .current
            .get_node(crate::core::NodeId::new(2).unwrap())
            .is_ok()
    );

    let edges = handles.current.get_outgoing_edges(node_a);
    assert_eq!(
        edges.len(),
        1,
        "adjacency must reflect the replayed edge alongside its endpoint nodes"
    );
}

/// Issue #3799: an `AbortTx` record completes a boundary, like a control
/// op, so the applier does not wait for more entries after it.
#[test]
fn boundary_at_abort_record() {
    let entries = vec![framed(
        1,
        WalOperation::AbortTx {
            tx_id: 1,
            begin_lsn: LSN(0),
        },
        ts(10),
    )];
    assert_eq!(last_complete_frame_boundary(&entries), Some(0));
}

/// Issue #3799: an abort record does not raise the HLC seed.
#[test]
fn max_applied_timestamp_ignores_abort_record() {
    let entries = vec![framed(
        1,
        WalOperation::AbortTx {
            tx_id: 1,
            begin_lsn: LSN(0),
        },
        ts(999),
    )];
    assert_eq!(max_applied_timestamp(&entries), None);
}

/// Issue #3799 (known limit, ADR-0062): a band applied in an earlier batch
/// stays applied when its abort record arrives later. The replica logs it.
#[test]
fn apply_replica_batch_keeps_band_aborted_in_later_batch() {
    let (_dir, handles) = test_handles();
    let mut first = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(
            3,
            WalOperation::CommitTx {
                tx_id: 1,
                entry_count: 1,
                commit_timestamp: ts(100),
            },
            ts(12),
        ),
    ];
    apply_replica_batch(&handles, &mut first).expect("apply must succeed");
    let mut second = vec![framed(
        4,
        WalOperation::AbortTx {
            tx_id: 1,
            begin_lsn: LSN(1),
        },
        ts(13),
    )];
    apply_replica_batch(&handles, &mut second).expect("apply must succeed");
    assert!(second.is_empty());
    assert_eq!(
        already_applied_aborts(&[framed(
            4,
            WalOperation::AbortTx {
                tx_id: 1,
                begin_lsn: LSN(1),
            },
            ts(13),
        )]),
        vec![LSN(1)],
        "an abort that names no band in its batch is reported"
    );
    assert!(
        handles
            .current
            .get_node(crate::core::NodeId::new(1).unwrap())
            .is_ok()
    );
}

/// Issue #3799: an abort record inside an open band ends the band and is
/// itself a complete boundary.
#[test]
fn boundary_at_abort_record_inside_open_frame() {
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(
            3,
            WalOperation::AbortTx {
                tx_id: 1,
                begin_lsn: LSN(1),
            },
            ts(12),
        ),
    ];
    assert_eq!(last_complete_frame_boundary(&entries), Some(2));
}

/// Issue #3799: an abort whose band is in the same batch is not reported;
/// an abort whose begin LSN holds no `BeginTx` in the batch is.
#[test]
fn already_applied_aborts_matches_the_begin_marker_only() {
    let abort_of = |lsn: u64| {
        framed(
            9,
            WalOperation::AbortTx {
                tx_id: 1,
                begin_lsn: LSN(lsn),
            },
            ts(19),
        )
    };
    let same_batch = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        abort_of(1),
    ];
    assert!(already_applied_aborts(&same_batch).is_empty());
    // The entry at the begin LSN is a data op, not a `BeginTx`.
    let wrong_marker = vec![framed(1, create_node_op(1), ts(10)), abort_of(1)];
    assert_eq!(already_applied_aborts(&wrong_marker), vec![LSN(1)]);
}

/// Issue #3799: when a band and its abort record arrive in one batch, the
/// replica does not apply the band.
#[test]
fn apply_replica_batch_skips_band_aborted_in_same_batch() {
    let (_dir, handles) = test_handles();
    let mut pending = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(
            3,
            WalOperation::CommitTx {
                tx_id: 1,
                entry_count: 1,
                commit_timestamp: ts(100),
            },
            ts(12),
        ),
        framed(
            4,
            WalOperation::AbortTx {
                tx_id: 1,
                begin_lsn: LSN(1),
            },
            ts(13),
        ),
    ];
    apply_replica_batch(&handles, &mut pending).expect("apply must succeed");
    assert!(pending.is_empty(), "the abort record must be consumed");
    assert!(
        handles
            .current
            .get_node(crate::core::NodeId::new(1).unwrap())
            .is_err(),
        "an aborted band must not be applied"
    );
}

/// Issue #4024: a batch updates a node that an earlier batch indexed. The
/// rebuild after the batch must close the older version in the index too, not
/// only in storage.
#[test]
fn apply_replica_batch_closes_a_version_indexed_by_an_earlier_batch() {
    let (_dir, handles) = test_handles();
    handles
        .historical
        .write()
        .set_temporal_indexes(Arc::clone(&handles.temporal_indexes));
    let node_id = crate::core::NodeId::new(1).unwrap();
    let commit = |tx_id: u64, lsn: u64, op: WalOperation, at: i64| {
        vec![
            framed(lsn, WalOperation::BeginTx { tx_id }, ts(at)),
            framed(lsn + 1, op, ts(at)),
            framed(
                lsn + 2,
                WalOperation::CommitTx {
                    tx_id,
                    entry_count: 1,
                    commit_timestamp: ts(at),
                },
                ts(at),
            ),
        ]
    };
    let update = WalOperation::UpdateNode {
        node_id,
        version_id: crate::core::VersionId::new(1).unwrap(),
        label: GLOBAL_INTERNER.intern("ApplyTest").unwrap(),
        properties: PropertyMap::new(),
        valid_from: ts(200),
        provenance: None,
    };

    let mut first = commit(1, 1, create_node_op(1), 100);
    apply_replica_batch(&handles, &mut first).expect("apply must succeed");
    let hits = |valid: i64, tx: i64| {
        handles
            .temporal_indexes
            .find_node_version_at_point(node_id, ts(valid), ts(tx))
    };
    let created = hits(150, 150);
    assert_eq!(created.len(), 1);

    let mut second = commit(2, 4, update, 200);
    apply_replica_batch(&handles, &mut second).expect("apply must succeed");
    assert_eq!(hits(150, 150), created, "the past does not change");
    let current = hits(250, 250);
    assert_eq!(current.len(), 1, "only the new version is current");
    assert_ne!(current, created);
}
