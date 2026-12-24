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
        label: GLOBAL_INTERNER.intern("FramingTest").unwrap(),
        properties: PropertyMap::new(),
        valid_from: ts(1),
        provenance: None,
    }
}

/// Build an entry as read from a framed (v7+) segment.
fn framed(lsn: u64, op: WalOperation, timestamp: Timestamp) -> WalEntry {
    WalEntry {
        lsn: LSN(lsn),
        timestamp,
        operation: op,
        checksum: 0,
        framed: true,
        // In-memory test fixture; the pre-v13 refusal (Issue #3746) is
        // enforced in the open/replay-window path, not in this replay unit,
        // so the decoded segment version is irrelevant here.
        segment_version: None,
    }
}

/// Build an entry as read from a legacy (pre-v7) segment.
fn legacy(lsn: u64, op: WalOperation, timestamp: Timestamp) -> WalEntry {
    WalEntry {
        lsn: LSN(lsn),
        timestamp,
        operation: op,
        checksum: 0,
        framed: false,
        // In-memory test fixture; the pre-v13 refusal (Issue #3746) is
        // enforced in the open/replay-window path, not in this replay unit,
        // so the decoded segment version is irrelevant here.
        segment_version: None,
    }
}

fn node_id_of(op: &WalOperation) -> u64 {
    match op {
        WalOperation::CreateNode { node_id, .. } => node_id.as_u64(),
        other => panic!("expected CreateNode, got {other:?}"),
    }
}

#[test]
fn commits_framed_batch_atomically_with_marker_timestamp() {
    let marker_ts = ts(9999);
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 7 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(3, create_node_op(2), ts(12)),
        framed(
            4,
            WalOperation::CommitTx {
                tx_id: 7,
                entry_count: 2,
                commit_timestamp: marker_ts,
            },
            ts(13),
        ),
    ];
    let resolved = resolve_transaction_frames(entries);
    assert_eq!(resolved.len(), 2);
    // Both ops re-stamped with the SINGLE marker timestamp (AC#3).
    for (_op, t) in &resolved {
        assert_eq!(*t, marker_ts);
    }
    assert_eq!(node_id_of(&resolved[0].0), 1);
    assert_eq!(node_id_of(&resolved[1].0), 2);
}

#[test]
fn discards_uncommitted_tail_at_eof() {
    // BeginTx + data ops, marker never arrived (crash tail).
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(3, create_node_op(2), ts(12)),
    ];
    let resolved = resolve_transaction_frames(entries);
    assert!(resolved.is_empty(), "uncommitted frame must be discarded");
}

#[test]
fn keeps_committed_frame_then_discards_following_uncommitted_frame() {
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
        // tx 2's CommitTx lost.
    ];
    let resolved = resolve_transaction_frames(entries);
    assert_eq!(resolved.len(), 1, "only the committed frame survives");
    assert_eq!(node_id_of(&resolved[0].0), 1);
    assert_eq!(resolved[0].1, ts(100));
}

#[test]
fn discards_frame_on_entry_count_mismatch() {
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(
            3,
            WalOperation::CommitTx {
                tx_id: 1,
                entry_count: 5, // wrong: only 1 data op buffered
                commit_timestamp: ts(100),
            },
            ts(12),
        ),
    ];
    assert!(resolve_transaction_frames(entries).is_empty());
}

#[test]
fn discards_frame_on_non_contiguous_lsns() {
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(9, create_node_op(2), ts(12)), // LSN gap
        framed(
            10,
            WalOperation::CommitTx {
                tx_id: 1,
                entry_count: 2,
                commit_timestamp: ts(100),
            },
            ts(13),
        ),
    ];
    assert!(resolve_transaction_frames(entries).is_empty());
}

#[test]
fn discards_frame_on_tx_id_mismatch() {
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(
            3,
            WalOperation::CommitTx {
                tx_id: 2, // does not match the open BeginTx
                entry_count: 1,
                commit_timestamp: ts(100),
            },
            ts(12),
        ),
    ];
    assert!(resolve_transaction_frames(entries).is_empty());
}

#[test]
fn legacy_unframed_entries_apply_immediately_with_own_timestamp() {
    // Pre-v7 segment: no markers, each op keeps its own logged timestamp.
    let entries = vec![
        legacy(1, create_node_op(1), ts(50)),
        legacy(2, create_node_op(2), ts(60)),
    ];
    let resolved = resolve_transaction_frames(entries);
    assert_eq!(resolved.len(), 2);
    assert_eq!(resolved[0].1, ts(50));
    assert_eq!(resolved[1].1, ts(60));
}

#[test]
fn control_op_is_self_committing_and_not_buffered() {
    // A framed Checkpoint applies immediately even though it lives in a
    // v7 segment; it must not be swallowed into a pending buffer.
    let entries = vec![framed(
        1,
        WalOperation::Checkpoint {
            lsn: LSN(1),
            timestamp: ts(5),
        },
        ts(70),
    )];
    let resolved = resolve_transaction_frames(entries);
    assert_eq!(resolved.len(), 1);
    assert!(matches!(resolved[0].0, WalOperation::Checkpoint { .. }));
    assert_eq!(resolved[0].1, ts(70));
}

#[test]
fn control_op_discards_an_open_frame_then_applies() {
    // Defensive: a control op appearing while a frame is open discards the
    // (torn) buffer and still applies the control op.
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(
            3,
            WalOperation::DeclareUniqueConstraint {
                label: GLOBAL_INTERNER.intern("L").unwrap(),
                property: GLOBAL_INTERNER.intern("p").unwrap(),
            },
            ts(80),
        ),
    ];
    let resolved = resolve_transaction_frames(entries);
    assert_eq!(resolved.len(), 1);
    assert!(matches!(
        resolved[0].0,
        WalOperation::DeclareUniqueConstraint { .. }
    ));
}

/// Fix #3413 (defensive benign skip): a `CommitTx` that arrives with no
/// open frame (its `BeginTx` lay below `start_lsn`) applies nothing and is
/// NOT a validation failure. Unreachable in production (replay always
/// starts at a band boundary) but must degrade gracefully if it ever isn't.
#[test]
fn stray_commit_tx_with_no_open_frame_is_benign_skip() {
    let entries = vec![framed(
        5,
        WalOperation::CommitTx {
            tx_id: 9,
            entry_count: 0,
            commit_timestamp: ts(100),
        },
        ts(13),
    )];
    let resolved = resolve_transaction_frames(entries);
    assert!(
        resolved.is_empty(),
        "a stray CommitTx with no open frame must apply nothing"
    );
}

/// Fix #3413 (band bracket check, R5): a frame that is internally contiguous
/// AND matches tx_id/entry_count but has a GAP between `BeginTx` and the
/// first data op (head gap) must be discarded — the band is not fully
/// bracketed, so an op may be missing at the head.
#[test]
fn discards_frame_on_head_gap_between_begin_and_first_op() {
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        // Head gap: first data op at LSN 3, not 2 (BeginTx.lsn + 1).
        framed(3, create_node_op(1), ts(11)),
        framed(4, create_node_op(2), ts(12)),
        framed(
            5,
            WalOperation::CommitTx {
                tx_id: 1,
                entry_count: 2,
                commit_timestamp: ts(100),
            },
            ts(13),
        ),
    ];
    assert!(
        resolve_transaction_frames(entries).is_empty(),
        "a head-gapped band (BeginTx not immediately followed by first data op) must discard"
    );
}

/// Fix #3413 (band bracket check, R5): a GAP between the last data op and
/// the terminal `CommitTx` (tail gap) must also discard the frame, even
/// though the data ops are internally contiguous.
#[test]
fn discards_frame_on_tail_gap_between_last_op_and_commit() {
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 1 }, ts(10)),
        framed(2, create_node_op(1), ts(11)),
        framed(3, create_node_op(2), ts(12)),
        // Tail gap: CommitTx at LSN 5, not 4 (last data op.lsn + 1).
        framed(
            5,
            WalOperation::CommitTx {
                tx_id: 1,
                entry_count: 2,
                commit_timestamp: ts(100),
            },
            ts(13),
        ),
    ];
    assert!(
        resolve_transaction_frames(entries).is_empty(),
        "a tail-gapped band (last data op not immediately followed by CommitTx) must discard"
    );
}

/// Build a committed band `[BeginTx, ..ops.., CommitTx]` at `begin`.
fn band(begin: u64, tx_id: u64, node_ids: &[u64], commit: i64) -> Vec<WalEntry> {
    let mut v = vec![framed(begin, WalOperation::BeginTx { tx_id }, ts(commit))];
    for (i, id) in node_ids.iter().enumerate() {
        v.push(framed(
            begin + 1 + i as u64,
            create_node_op(*id),
            ts(commit),
        ));
    }
    v.push(framed(
        begin + 1 + node_ids.len() as u64,
        WalOperation::CommitTx {
            tx_id,
            entry_count: node_ids.len() as u32,
            commit_timestamp: ts(commit),
        },
        ts(commit),
    ));
    v
}

fn abort(lsn: u64, tx_id: u64, begin_lsn: u64) -> WalEntry {
    framed(
        lsn,
        WalOperation::AbortTx {
            tx_id,
            begin_lsn: LSN(begin_lsn),
        },
        ts(500),
    )
}

/// Issue #3799: an `AbortTx` drops its committed band, even when other
/// bands sit between the band and the abort record.
#[test]
fn abort_record_drops_its_band_only() {
    let mut entries = band(1, 7, &[1, 2], 100); // LSN 1..=4
    entries.extend(band(5, 8, &[3], 101)); // LSN 5..=7
    entries.push(abort(8, 7, 1));
    let ids: Vec<u64> = resolve_transaction_frames(entries)
        .iter()
        .map(|(op, _)| node_id_of(op))
        .collect();
    assert_eq!(ids, vec![3], "only the aborted band may be dropped");
}

/// Issue #3799: the abort must match BOTH `begin_lsn` and `tx_id`. A
/// transaction id can repeat across process runs; the band LSN cannot.
#[test]
fn abort_record_with_mismatched_tx_id_or_lsn_drops_nothing() {
    let mut entries = band(1, 7, &[1], 100);
    entries.push(abort(4, 99, 1)); // wrong tx_id
    entries.push(abort(5, 7, 2)); // wrong begin_lsn
    assert_eq!(resolve_transaction_frames(entries).len(), 1);
}

/// Issue #3799: an abort record alone applies nothing and breaks nothing.
#[test]
fn lone_abort_record_applies_nothing() {
    let mut entries = vec![abort(1, 3, 90)];
    entries.extend(band(2, 4, &[5], 100));
    let ids: Vec<u64> = resolve_transaction_frames(entries)
        .iter()
        .map(|(op, _)| node_id_of(op))
        .collect();
    assert_eq!(ids, vec![5]);
}

/// Issue #3799: `drop_aborted_frames` removes the aborted band and every
/// abort record, and returns other entries unchanged and in order.
#[test]
fn drop_aborted_frames_removes_band_and_record() {
    let mut entries = band(1, 7, &[1], 100); // LSN 1..=3
    entries.extend(band(4, 8, &[2], 101)); // LSN 4..=6
    entries.push(abort(7, 7, 1));
    let kept: Vec<u64> = drop_aborted_frames(entries)
        .iter()
        .map(|e| e.lsn.0)
        .collect();
    assert_eq!(kept, vec![4, 5, 6]);
}

/// Issue #3799: with no abort record the input is returned as is.
#[test]
fn drop_aborted_frames_without_abort_is_identity() {
    let entries = band(1, 7, &[1, 2], 100);
    let before = entries.clone();
    assert_eq!(drop_aborted_frames(entries), before);
}

/// Issue #3799: the abort record can come before its band, and it can
/// repeat. The result is the same.
#[test]
fn abort_record_position_and_duplicates_do_not_matter() {
    let mut entries = vec![abort(1, 7, 2), abort(2, 7, 2)];
    entries.extend(band(2, 7, &[1], 100)); // LSN 2..=4 (abort LSNs are synthetic)
    entries.extend(band(5, 8, &[2], 101));
    entries.push(abort(8, 7, 2));
    let ids: Vec<u64> = resolve_transaction_frames(entries)
        .iter()
        .map(|(op, _)| node_id_of(op))
        .collect();
    assert_eq!(ids, vec![2]);
}

/// Issue #3799: a torn aborted band ends at a control op or an unframed
/// entry. Both stay.
#[test]
fn drop_aborted_frames_keeps_control_op_and_legacy_entry_after_torn_band() {
    let checkpoint = WalOperation::Checkpoint {
        lsn: LSN(1),
        timestamp: ts(1),
    };
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 7 }, ts(100)),
        framed(2, create_node_op(1), ts(100)),
        framed(3, checkpoint, ts(100)),
        framed(4, WalOperation::BeginTx { tx_id: 9 }, ts(100)),
        framed(5, create_node_op(2), ts(100)),
        legacy(6, create_node_op(3), ts(100)),
        abort(7, 7, 1),
        abort(8, 9, 4),
    ];
    let kept: Vec<u64> = drop_aborted_frames(entries)
        .iter()
        .map(|e| e.lsn.0)
        .collect();
    assert_eq!(kept, vec![3, 6]);
}

/// Issue #3799: the drop count is the number of data ops removed, for
/// whole, torn, and trailing torn bands.
#[test]
fn drop_aborted_frames_counts_dropped_data_ops() {
    let mut entries = band(1, 7, &[1, 2], 100); // 2 data ops, LSN 1..=4
    entries.push(framed(5, WalOperation::BeginTx { tx_id: 8 }, ts(101)));
    entries.push(framed(6, create_node_op(3), ts(101))); // torn: ends at LSN 7
    entries.extend(band(7, 9, &[4], 102)); // LSN 7..=9, kept
    entries.push(framed(10, WalOperation::BeginTx { tx_id: 10 }, ts(103)));
    entries.push(framed(11, create_node_op(5), ts(103))); // trailing torn
    entries.push(framed(12, create_node_op(6), ts(103)));
    entries.push(abort(13, 7, 1));
    entries.push(abort(14, 8, 5));
    entries.push(abort(15, 10, 10));
    let (kept, dropped) = drop_aborted_frames_counted(entries);
    assert_eq!(dropped, 5);
    assert_eq!(
        kept.iter().map(|e| e.lsn.0).collect::<Vec<_>>(),
        vec![7, 8, 9]
    );
}

/// Issue #3799: an aborted torn band at the end of the input is counted.
/// The abort record comes first, so no later record closes the band.
#[test]
fn drop_aborted_frames_counts_torn_band_at_end_of_input() {
    let mut entries = band(1, 7, &[1], 100); // 1 data op, LSN 1..=3
    entries.push(abort(4, 7, 1));
    entries.push(abort(5, 8, 6));
    entries.push(framed(6, WalOperation::BeginTx { tx_id: 8 }, ts(101)));
    entries.push(framed(7, create_node_op(2), ts(101)));
    entries.push(framed(8, create_node_op(3), ts(101)));
    let (kept, dropped) = drop_aborted_frames_counted(entries);
    assert!(kept.is_empty());
    assert_eq!(dropped, 3);
}

/// Issue #3799: an aborted band that is torn (no `CommitTx`) is dropped up
/// to the next band start; the next band stays intact.
#[test]
fn drop_aborted_frames_stops_at_next_band_when_aborted_band_is_torn() {
    let mut entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 7 }, ts(100)),
        framed(2, create_node_op(1), ts(100)),
    ];
    entries.extend(band(3, 8, &[2], 101)); // LSN 3..=5
    entries.push(abort(6, 7, 1));
    let kept: Vec<u64> = drop_aborted_frames(entries)
        .iter()
        .map(|e| e.lsn.0)
        .collect();
    assert_eq!(kept, vec![3, 4, 5]);
}
