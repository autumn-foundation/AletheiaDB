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
        label: GLOBAL_INTERNER.intern("PitrBand").unwrap(),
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
        // In-memory test fixture; segment version is irrelevant to the PITR
        // framing logic under test (Issue #3746).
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
        // In-memory test fixture; segment version is irrelevant to the PITR
        // framing logic under test (Issue #3746).
        segment_version: None,
    }
}

/// Build a framed transaction band `[BeginTx, data.., CommitTx]` occupying
/// contiguous LSNs starting at `begin_lsn`, committing at `commit_ts`.
fn tx(begin_lsn: u64, tx_id: u64, data: usize, commit_ts: Timestamp) -> Vec<WalEntry> {
    let mut v = vec![framed(begin_lsn, WalOperation::BeginTx { tx_id }, ts(0))];
    for i in 0..data {
        let lsn = begin_lsn + 1 + i as u64;
        v.push(framed(lsn, create_node_op(lsn), ts(0)));
    }
    let commit_lsn = begin_lsn + 1 + data as u64;
    v.push(framed(
        commit_lsn,
        WalOperation::CommitTx {
            tx_id,
            entry_count: data as u32,
            commit_timestamp: commit_ts,
        },
        ts(0),
    ));
    v
}

fn all_of(bands: Vec<Vec<WalEntry>>) -> Vec<WalEntry> {
    bands.into_iter().flatten().collect()
}

/// Build an entry carrying an explicit `segment_version` (the only field the
/// vocabulary-guard predicate inspects).
fn entry_with_version(segment_version: Option<u8>) -> WalEntry {
    WalEntry {
        lsn: LSN(1),
        timestamp: ts(1),
        operation: create_node_op(1),
        checksum: 0,
        framed: true,
        segment_version,
    }
}

/// Locks the fail-closed-on-unknown polarity of the #3745 vocabulary guard.
/// A future `None`-bearing raw entry must be CHECKED (true), never silently
/// skipped, and only a segment KNOWN to carry inline string labels
/// (`Some(v>=13)`) is skipped (false).
#[test]
fn entry_needs_vocab_check_is_fail_closed_on_unknown() {
    // Known raw (pre-v13) segment: MUST be range-checked.
    assert!(
        entry_needs_vocab_check(&entry_with_version(Some(11))),
        "a pre-v13 (raw-label) entry must be checked"
    );
    // Unknown/unstamped version: fail CLOSED — MUST be range-checked, not
    // skipped (this is the case the old `is_some_and(!string)` form failed
    // OPEN on).
    assert!(
        entry_needs_vocab_check(&entry_with_version(None)),
        "an entry with unknown segment version must fail closed and be checked"
    );
    // Known string-label (v13+) segment: safe to skip.
    assert!(
        !entry_needs_vocab_check(&entry_with_version(Some(13))),
        "a v13+ (inline-string) entry needs no range check"
    );
}

fn abort_entry(lsn: u64, tx_id: u64, begin_lsn: u64) -> WalEntry {
    framed(
        lsn,
        WalOperation::AbortTx {
            tx_id,
            begin_lsn: LSN(begin_lsn),
        },
        ts(0),
    )
}

/// Issue #3799: PITR never replays or counts an aborted band, even when
/// its abort record lies after the target.
#[test]
fn aborted_band_is_neither_replayed_nor_counted() {
    let mut entries = all_of(vec![tx(1, 1, 1, ts(100)), tx(4, 2, 1, ts(200))]);
    entries.push(abort_entry(7, 1, 1));
    let f = filter_bands(entries.clone(), &PitrTarget::AsOf(ts(150)), 0);
    assert_eq!(f.applied, 0, "the aborted band must not apply");
    assert!(f.entries.is_empty());
    assert_eq!(f.discarded, 1, "only the live band counts as discarded");
    assert_eq!(count_transactions(&entries, 0), 1);
}

/// Count the complete transactions committed at or above `source_lsn`.
fn count_transactions(entries: &[WalEntry], source_lsn: u64) -> u64 {
    parse_bands(entries.to_vec())
        .iter()
        .filter(|b| b.is_post_backup_transaction(source_lsn))
        .count() as u64
}

fn stray_commit(lsn: u64, tx_id: u64, commit_ts: i64) -> WalEntry {
    framed(
        lsn,
        WalOperation::CommitTx {
            tx_id,
            entry_count: 0,
            commit_timestamp: ts(commit_ts),
        },
        ts(0),
    )
}

/// Issue #3799 (mutation gap): a control op ends a torn aborted band, so
/// a later `CommitTx` is not charged to that band.
#[test]
fn control_op_ends_torn_aborted_band_in_window() {
    let checkpoint = WalOperation::Checkpoint {
        lsn: LSN(1),
        timestamp: ts(0),
    };
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 7 }, ts(0)),
        framed(2, create_node_op(2), ts(0)),
        framed(3, checkpoint, ts(0)),
        stray_commit(4, 9, 400),
        abort_entry(5, 7, 1),
    ];
    let window = compute_window(&entries, 0);
    assert_eq!(window.latest_lsn, 4);
    assert_eq!(window.latest_ts, ts(400));
}

/// Issue #3799 (mutation gap): an unframed `BeginTx` opens no band, so an
/// abort record cannot hide the next `CommitTx`.
#[test]
fn unframed_begin_opens_no_band_in_window() {
    let entries = vec![
        legacy(1, WalOperation::BeginTx { tx_id: 7 }, ts(0)),
        stray_commit(2, 7, 200),
        abort_entry(3, 7, 1),
    ];
    let window = compute_window(&entries, 0);
    assert_eq!(window.latest_lsn, 2);
}

/// Issue #3799 (mutation gap): an unframed entry ends a torn aborted band.
#[test]
fn unframed_entry_ends_torn_aborted_band_in_window() {
    let entries = vec![
        framed(1, WalOperation::BeginTx { tx_id: 7 }, ts(0)),
        legacy(2, create_node_op(2), ts(100)),
        stray_commit(3, 9, 300),
        abort_entry(4, 7, 1),
    ];
    let window = compute_window(&entries, 0);
    assert_eq!(window.latest_lsn, 3);
    assert_eq!(window.latest_ts, ts(300));
}

/// Issue #3799: an aborted band does not define the window edge.
#[test]
fn aborted_band_does_not_extend_the_window() {
    let mut entries = all_of(vec![tx(1, 1, 1, ts(100)), tx(4, 2, 1, ts(200))]);
    entries.push(abort_entry(7, 2, 4));
    let window = compute_window(&entries, 0);
    assert_eq!(window.latest_lsn, 3, "latest is the last live CommitTx");
    assert_eq!(window.latest_ts, ts(100));
}

#[test]
fn asof_exact_boundary_is_inclusive() {
    // Two transactions committing at t=100 and t=200; target exactly 100
    // keeps the first, drops the second.
    let entries = all_of(vec![tx(1, 1, 1, ts(100)), tx(4, 2, 1, ts(200))]);
    let f = filter_bands(entries, &PitrTarget::AsOf(ts(100)), 0);
    assert_eq!(f.applied, 1);
    assert_eq!(f.discarded, 1);
    assert_eq!(f.resolved_stop.as_ref().unwrap().timestamp_micros, 100);
    // Prefix is exactly the first band (Begin + 1 data + Commit = 3).
    assert_eq!(f.entries.len(), 3);
}

#[test]
fn asof_between_transactions_takes_at_or_before() {
    // Commits at 100 and 200; target 150 keeps only the first.
    let entries = all_of(vec![tx(1, 1, 1, ts(100)), tx(4, 2, 1, ts(200))]);
    let f = filter_bands(entries, &PitrTarget::AsOf(ts(150)), 0);
    assert_eq!(f.applied, 1);
    assert_eq!(f.discarded, 1);
    assert_eq!(f.resolved_stop.unwrap().timestamp_micros, 100);
}

#[test]
fn target_before_all_yields_empty_prefix() {
    let entries = all_of(vec![tx(1, 1, 1, ts(100)), tx(4, 2, 1, ts(200))]);
    let f = filter_bands(entries, &PitrTarget::AsOf(ts(50)), 0);
    assert_eq!(f.applied, 0);
    assert_eq!(f.discarded, 2);
    assert!(f.resolved_stop.is_none());
    assert!(f.entries.is_empty());
}

#[test]
fn target_after_all_yields_full_prefix() {
    let entries = all_of(vec![tx(1, 1, 1, ts(100)), tx(4, 2, 1, ts(200))]);
    let f = filter_bands(entries, &PitrTarget::AsOf(ts(9999)), 0);
    assert_eq!(f.applied, 2);
    assert_eq!(f.discarded, 0);
    assert_eq!(f.resolved_stop.unwrap().timestamp_micros, 200);
    assert_eq!(f.entries.len(), 6);
}

#[test]
fn lsn_target_stops_at_commit_lsn() {
    // First band commits at LSN 3, second at LSN 6.
    let entries = all_of(vec![tx(1, 1, 1, ts(100)), tx(4, 2, 1, ts(200))]);
    let f = filter_bands(entries, &PitrTarget::Lsn(3), 0);
    assert_eq!(f.applied, 1);
    assert_eq!(f.discarded, 1);
    assert_eq!(f.resolved_stop.unwrap().lsn, 3);

    // A target between the two commit LSNs (4 or 5) still keeps only the
    // first whole band — never a partial second band.
    let entries = all_of(vec![tx(1, 1, 1, ts(100)), tx(4, 2, 1, ts(200))]);
    let f = filter_bands(entries, &PitrTarget::Lsn(5), 0);
    assert_eq!(f.applied, 1);
    assert_eq!(f.entries.len(), 3);
}

#[test]
fn torn_trailing_band_is_excluded() {
    // A complete band, then a BeginTx with no CommitTx (crash tail).
    let mut entries = tx(1, 1, 1, ts(100));
    entries.push(framed(4, WalOperation::BeginTx { tx_id: 2 }, ts(0)));
    entries.push(framed(5, create_node_op(5), ts(0)));
    let f = filter_bands(entries, &PitrTarget::AsOf(ts(9999)), 0);
    assert_eq!(f.applied, 1, "only the complete band is applied");
    assert_eq!(
        f.discarded, 0,
        "the torn tail is not a committed transaction"
    );
    assert_eq!(f.entries.len(), 3);
}

#[test]
fn mixed_framed_and_legacy_entries() {
    // A legacy (pre-v7) data op at t=50, then a framed tx at t=150.
    let mut entries = vec![legacy(1, create_node_op(1), ts(50))];
    entries.extend(tx(2, 1, 1, ts(150)));
    let f = filter_bands(entries.clone(), &PitrTarget::AsOf(ts(100)), 0);
    assert_eq!(f.applied, 1, "only the legacy op is at-or-before 100");
    assert_eq!(f.discarded, 1);
    assert_eq!(f.resolved_stop.unwrap().timestamp_micros, 50);

    let f = filter_bands(entries, &PitrTarget::AsOf(ts(200)), 0);
    assert_eq!(f.applied, 2);
    assert_eq!(f.discarded, 0);
}

#[test]
fn control_ops_are_included_but_not_counted() {
    // A constraint declaration between two transactions is carried in the
    // prefix (so replay re-establishes it) but is not a counted transaction.
    let decl = framed(
        4,
        WalOperation::DeclareUniqueConstraint {
            label: GLOBAL_INTERNER.intern("PitrBand").unwrap(),
            property: GLOBAL_INTERNER.intern("k").unwrap(),
        },
        ts(120),
    );
    let mut entries = tx(1, 1, 1, ts(100));
    entries.push(decl);
    entries.extend(tx(5, 2, 1, ts(200)));
    let f = filter_bands(entries, &PitrTarget::AsOf(ts(150)), 0);
    assert_eq!(f.applied, 1, "one transaction band before 150");
    assert_eq!(f.discarded, 1);
    // Begin+data+Commit (3) + the declaration (1) = 4 entries carried.
    assert_eq!(f.entries.len(), 4);
}

fn constraint_op(drop: bool) -> WalOperation {
    let label = GLOBAL_INTERNER.intern("PitrBand").unwrap();
    let property = GLOBAL_INTERNER.intern("k").unwrap();
    if drop {
        WalOperation::DropUniqueConstraint { label, property }
    } else {
        WalOperation::DeclareUniqueConstraint { label, property }
    }
}

/// Issue #4192: a constraint change after the last commit is the tail of the
/// window, and the resolved stop for that target.
#[test]
fn constraint_change_after_the_last_commit_ends_the_window() {
    for drop in [false, true] {
        let mut entries = tx(1, 1, 1, ts(100));
        entries.push(framed(4, constraint_op(drop), ts(150)));

        let window = compute_window(&entries, 1);
        assert_eq!((window.latest_lsn, window.latest_ts), (4, ts(150)));
        assert!(window.validate(&PitrTarget::AsOf(ts(150))).is_ok());
        assert!(window.validate(&PitrTarget::Lsn(5)).is_err());

        let f = filter_bands(entries, &PitrTarget::Lsn(4), 1);
        assert_eq!(f.applied, 1, "a constraint change is not a transaction");
        assert_eq!(f.discarded, 0);
        assert_eq!(f.resolved_stop.unwrap().lsn, 4);
    }
}

/// Issue #4192: the timestamp of a constraint change can be later than that of
/// the next commit. The window end covers both.
#[test]
fn window_end_covers_a_constraint_change_with_a_later_timestamp() {
    let mut entries = vec![framed(1, constraint_op(false), ts(120))];
    entries.extend(tx(2, 1, 1, ts(100)));
    let window = compute_window(&entries, 1);
    assert_eq!((window.latest_lsn, window.latest_ts), (4, ts(120)));
}

/// Issue #4192: a constraint change that the base backup already covers does
/// not end the window before the backup.
#[test]
fn constraint_change_below_the_floor_does_not_move_the_window() {
    let entries = vec![framed(3, constraint_op(false), ts(50))];
    let window = compute_window(&entries, 10);
    assert_eq!(window.latest_lsn, 10);
}

/// Issue #4192: a checkpoint changes nothing a restore can see, so it does not
/// move the window end.
#[test]
fn checkpoint_after_the_last_commit_does_not_move_the_window() {
    let mut entries = tx(1, 1, 1, ts(100));
    let checkpoint = WalOperation::Checkpoint {
        lsn: LSN(3),
        timestamp: ts(150),
    };
    entries.push(framed(4, checkpoint, ts(150)));
    assert_eq!(compute_window(&entries, 1).latest_lsn, 3);
}

#[test]
fn window_rejects_targets_outside_bounds() {
    // Base at source_lsn=10 with a pre-backup commit at t=500 (lsn 3) and a
    // post-backup commit at t=800 (begin 10, data 11, commit lsn 12).
    let all = all_of(vec![tx(1, 1, 1, ts(500)), tx(10, 2, 1, ts(800))]);
    let window = compute_window(&all, 10);
    // A timestamp before the base's latest commit is unreachable (below).
    assert!(window.validate(&PitrTarget::AsOf(ts(400))).is_err());
    // At-or-after the base is fine.
    assert!(window.validate(&PitrTarget::AsOf(ts(500))).is_ok());
    // An LSN below source_lsn is unreachable (below).
    assert!(window.validate(&PitrTarget::Lsn(3)).is_err());
    assert!(window.validate(&PitrTarget::Lsn(10)).is_ok());
    // The latest coordinate itself is in-window (a to-tail full replay).
    assert!(window.validate(&PitrTarget::AsOf(ts(800))).is_ok());
    assert!(window.validate(&PitrTarget::Lsn(12)).is_ok());
    // F2: an explicit target ABOVE the archived tail is an error, not a
    // silent full replay.
    assert!(window.validate(&PitrTarget::AsOf(ts(801))).is_err());
    assert!(window.validate(&PitrTarget::Lsn(13)).is_err());
    // The window bounds are reported.
    assert_eq!(window.earliest_coord().lsn, 10);
    assert_eq!(window.latest_coord().lsn, 12);
    assert_eq!(window.latest_coord().timestamp_micros, 800);
}

/// Issue #4193: with no commit after the backup, the window is the base backup
/// alone, not a window that ends before it starts.
#[test]
fn window_without_post_backup_commits_is_the_base() {
    let all = all_of(vec![tx(1, 1, 1, ts(500))]);
    let window = compute_window(&all, 4);
    assert_eq!(window.earliest_coord(), window.latest_coord());
    assert_eq!(window.latest_coord().lsn, 4);
    assert_eq!(window.latest_coord().timestamp_micros, 500);
    assert!(window.validate(&PitrTarget::Lsn(4)).is_ok());
    assert!(window.validate(&PitrTarget::AsOf(ts(500))).is_ok());
    // Coordinates on either side stay out of the window.
    assert!(window.validate(&PitrTarget::Lsn(3)).is_err());
    assert!(window.validate(&PitrTarget::Lsn(5)).is_err());
    assert!(window.validate(&PitrTarget::AsOf(ts(501))).is_err());
}

/// Issue #4193, Issue #4192: a constraint change that is the only record after
/// the backup sits at `source_lsn`, and is a stop, not a base-only window.
#[test]
fn constraint_change_alone_after_the_backup_is_a_stop() {
    let mut all = all_of(vec![tx(1, 1, 1, ts(500))]);
    all.push(framed(
        4,
        WalOperation::DeclareUniqueConstraint {
            label: GLOBAL_INTERNER.intern("PitrBand").unwrap(),
            property: GLOBAL_INTERNER.intern("k").unwrap(),
        },
        ts(600),
    ));
    let window = compute_window(&all, 4);
    assert_eq!(window.latest_coord().lsn, 4);
    assert_eq!(window.latest_coord().timestamp_micros, 600);
    let latest = PitrTarget::Lsn(window.latest_lsn);
    assert!(window.validate(&latest).is_ok());
    let replay = filter_bands(all, &latest, 4);
    assert_eq!(replay.resolved_stop, Some(window.latest_coord()));
    assert_eq!(replay.applied, 0);
}

/// Issue #4193: wherever the backup lands in the archive, the latest coordinate
/// is a valid target and replays every post-backup transaction.
#[test]
fn latest_is_reachable_for_every_backup_position() {
    let all = all_of(vec![
        tx(1, 1, 1, ts(100)),
        tx(4, 2, 1, ts(200)),
        tx(7, 3, 1, ts(300)),
    ]);
    for source_lsn in 0..=12 {
        let window = compute_window(&all, source_lsn);
        let latest = PitrTarget::Lsn(window.latest_lsn);
        assert!(window.latest_lsn >= source_lsn, "source_lsn={source_lsn}");
        assert!(window.validate(&latest).is_ok(), "source_lsn={source_lsn}");
        assert!(
            window.validate(&PitrTarget::AsOf(window.latest_ts)).is_ok(),
            "source_lsn={source_lsn}"
        );
        let replay = filter_bands(all.clone(), &latest, source_lsn);
        assert_eq!(replay.applied, count_transactions(&all, source_lsn));
        assert_eq!(replay.discarded, 0, "source_lsn={source_lsn}");
    }
}

#[test]
fn source_lsn_inside_a_band_selects_whole_band() {
    // F5 regression: `source_lsn` lands INSIDE the second band
    // (begin lsn 4 < source_lsn 5 <= commit lsn 6). Parsing whole bands from
    // the full stream must select that band ENTIRE — with its authoritative
    // CommitTx timestamp — never split it into mis-timed singletons, and must
    // skip the first band, which lives fully below the floor (in the base).
    let entries = all_of(vec![tx(1, 1, 1, ts(100)), tx(4, 2, 1, ts(200))]);
    let f = filter_bands(entries, &PitrTarget::AsOf(ts(9999)), 5);

    assert_eq!(f.applied, 1, "only the straddling band is post-backup");
    assert_eq!(f.discarded, 0);
    // Begin(lsn4) + data(lsn5) + Commit(lsn6) = 3 whole-band entries.
    assert_eq!(f.entries.len(), 3, "whole band, not split singletons");
    assert!(
        matches!(f.entries[0].operation, WalOperation::BeginTx { .. }),
        "band prefix begins with its BeginTx marker"
    );
    let stop = f.resolved_stop.expect("a band was applied");
    assert_eq!(
        stop.timestamp_micros, 200,
        "band carries its CommitTx timestamp, not a data op's"
    );
    assert_eq!(stop.lsn, 6, "stop is the CommitTx LSN");
}

/// Fail-closed contract (Issue #3745): the vocabulary-drift predicate must
/// still flag an out-of-range RAW label id — the shape a legacy ≤v12
/// (`InternedString::from_raw`, un-re-interned) segment carries. The
/// version-aware gating in `restore_to_data_dir_at` only RUNS this predicate
/// when a pre-v13 raw-label segment is present in the archive (see the
/// `read_entries_from_dir_with_options_reporting_raw_labels` seam and its
/// `reports_raw_labels_for_pre_v13_segment_only` unit test), so a raw id past
/// the archived interner is never silently replayed. This test pins the
/// predicate itself: in-range ids resolve (None), an out-of-range id is
/// detected (Some), across both a single op and a stream.
#[test]
fn vocabulary_guard_predicate_still_flags_out_of_range_raw_label() {
    use crate::core::interning::InternedString;

    // Base interner defines file-space ids 0..5.
    let base: Vec<String> = (0..5).map(|i| format!("s{i}")).collect();

    let make_op = |label_raw: u32| WalOperation::CreateNode {
        version_id: None,
        node_id: crate::core::NodeId::new(1).unwrap(),
        label: InternedString::from_raw(label_raw),
        properties: PropertyMap::new(),
        valid_from: ts(1),
        provenance: None,
    };

    // In-range label id (< restored_count): fully resolvable, no drift.
    assert_eq!(first_out_of_range_id(&make_op(3), &base), None);

    // Out-of-range label id (>= restored_count): references a string the base
    // backup does not carry — MUST be flagged (fail-closed).
    assert_eq!(first_out_of_range_id(&make_op(7), &base), Some(7));

    // And the stream aggregator surfaces the first offending id.
    let entries = vec![framed(1, make_op(2), ts(1)), framed(2, make_op(9), ts(1))];
    assert_eq!(first_unresolved_interned_id(&entries, &base), Some(9));
}

/// A backup empties each interner position its own data does not reference
/// (it keeps other tenants' strings out of the artifact). A raw legacy id at
/// an emptied position names a string the backup does not carry, so the
/// guard refuses it like an id past the end of the table.
#[test]
fn vocabulary_guard_flags_a_raw_id_at_an_emptied_position() {
    use crate::core::interning::InternedString;

    let base = vec!["Person".to_owned(), String::new(), "name".to_owned()];
    let make_op = |label_raw: u32| WalOperation::CreateNode {
        version_id: None,
        node_id: crate::core::NodeId::new(1).unwrap(),
        label: InternedString::from_raw(label_raw),
        properties: PropertyMap::new(),
        valid_from: ts(1),
        provenance: None,
    };

    assert_eq!(first_out_of_range_id(&make_op(0), &base), None);
    assert_eq!(first_out_of_range_id(&make_op(1), &base), Some(1));
    assert_eq!(first_out_of_range_id(&make_op(3), &base), Some(3));
}
