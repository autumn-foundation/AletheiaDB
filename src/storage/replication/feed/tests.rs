use super::*;
use crate::core::hlc::HybridTimestamp;
use crate::storage::wal::WalOperation;

fn entry(lsn: u64) -> WalEntry {
    WalEntry {
        lsn: LSN(lsn),
        timestamp: HybridTimestamp::new_unchecked(1, 0),
        operation: WalOperation::BeginTx { tx_id: 1 },
        checksum: 0,
        framed: true,
        segment_version: None,
    }
}

fn lsns(entries: &[WalEntry]) -> Vec<u64> {
    entries.iter().map(|e| e.lsn.0).collect()
}

fn never(_: u64, _: u64) -> bool {
    false
}

fn range(start: u64, end: u64) -> LsnRange {
    LsnRange { start, end }
}

/// Review finding #1 (Issue #3355): a batch must never ship past an LSN
/// gap that a write can still fill.
#[test]
fn dense_batch_is_untouched() {
    let mut e = vec![entry(5), entry(6), entry(7)];
    assert!(settle_gaps(&mut e, 5, 10, never).is_empty());
    assert_eq!(lsns(&e), vec![5, 6, 7]);
}

#[test]
fn head_gap_withholds_everything() {
    // Requested LSN 5 but the first durable entry is 8 (5-7 still in an
    // unflushed stripe): withhold the whole batch.
    let mut e = vec![entry(8), entry(9)];
    assert!(settle_gaps(&mut e, 5, 10, never).is_empty());
    assert!(e.is_empty());
}

#[test]
fn mid_gap_truncates_at_discontinuity() {
    // 5,6 durable; 7 missing; 8,9 durable: only the dense prefix ships.
    let mut e = vec![entry(5), entry(6), entry(8), entry(9)];
    assert!(settle_gaps(&mut e, 5, 10, never).is_empty());
    assert_eq!(lsns(&e), vec![5, 6]);
}

#[test]
fn empty_batch_is_fine() {
    let mut e: Vec<WalEntry> = Vec::new();
    assert!(settle_gaps(&mut e, 1, 10, |_, _| true).is_empty());
    assert!(e.is_empty());
}

/// Issue #3897: a settled gap is skipped and reported.
#[test]
fn settled_mid_gap_is_skipped() {
    let mut e = vec![entry(5), entry(6), entry(8), entry(9)];
    let skipped = settle_gaps(&mut e, 5, 10, |a, b| (a, b) == (7, 8));
    assert_eq!(skipped, vec![range(7, 8)]);
    assert_eq!(lsns(&e), vec![5, 6, 8, 9]);
}

#[test]
fn settled_head_gap_is_skipped() {
    let mut e = vec![entry(8), entry(9)];
    let skipped = settle_gaps(&mut e, 5, 10, |a, b| (a, b) == (5, 8));
    assert_eq!(skipped, vec![range(5, 8)]);
    assert_eq!(lsns(&e), vec![8, 9]);
}

/// The feed stops at the first gap that is not settled, even after it
/// skipped a settled one.
#[test]
fn unsettled_gap_after_a_settled_gap_stops_the_batch() {
    let mut e = vec![entry(5), entry(7), entry(8), entry(10)];
    let skipped = settle_gaps(&mut e, 5, 10, |a, b| (a, b) == (6, 7));
    assert_eq!(skipped, vec![range(6, 7)]);
    assert_eq!(lsns(&e), vec![5, 7, 8]);
}

/// The `max_entries` cap never leaves a skip with no entry after it.
#[test]
fn cap_drops_skips_after_the_last_kept_entry() {
    let settled = |a: u64, b: u64| (a, b) == (7, 8);
    let mut e = vec![entry(5), entry(6), entry(8), entry(9)];
    assert!(settle_gaps(&mut e, 5, 2, settled).is_empty());
    assert_eq!(lsns(&e), vec![5, 6]);

    let mut e = vec![entry(5), entry(6), entry(8), entry(9)];
    assert_eq!(settle_gaps(&mut e, 5, 3, settled), vec![range(7, 8)]);
    assert_eq!(lsns(&e), vec![5, 6, 8]);

    let mut e = vec![entry(8)];
    assert!(settle_gaps(&mut e, 5, 0, |_, _| true).is_empty());
    assert!(e.is_empty());
}

/// A duplicate or lower LSN is never "skipped" backwards.
#[test]
fn out_of_order_entry_stops_the_batch() {
    let mut e = vec![entry(5), entry(5), entry(6)];
    assert!(settle_gaps(&mut e, 5, 10, |_, _| true).is_empty());
    assert_eq!(lsns(&e), vec![5]);
}

mod model {
    use super::*;
    use crate::storage::replication::applier::batch_continuity_error;
    use proptest::prelude::*;
    use std::collections::BTreeSet;

    proptest! {
        /// The feed's batch always passes the replica's check, keeps an
        /// input prefix, and skips only settled LSNs.
        #[test]
        fn feed_batch_is_accepted_and_skips_only_settled_lsns(
            on_disk in prop::collection::btree_set(1u64..80, 0..40),
            settled in prop::collection::btree_set(1u64..80, 0..40),
            from_lsn in 1u64..40,
            max_entries in 0usize..50,
        ) {
            let input: Vec<WalEntry> =
                on_disk.range(from_lsn..).map(|&l| entry(l)).collect();
            let mut kept = input.clone();
            let is_settled =
                |a: u64, b: u64| (a..b).all(|l| settled.contains(&l));
            let skipped = settle_gaps(&mut kept, from_lsn, max_entries, is_settled);

            prop_assert!(kept.len() <= max_entries);
            prop_assert_eq!(lsns(&kept), lsns(&input[..kept.len()]));
            prop_assert_eq!(batch_continuity_error(&kept, &skipped, from_lsn), None);
            let skipped_lsns: BTreeSet<u64> =
                skipped.iter().flat_map(|r| r.start..r.end).collect();
            prop_assert!(skipped_lsns.iter().all(|l| settled.contains(l)));
            // The batch is maximal: the next input entry is cut only by
            // the cap or by a gap that is not settled.
            if let Some(next) = input.get(kept.len()) {
                let expected = kept.last().map_or(from_lsn, |e| e.lsn.0 + 1);
                prop_assert!(
                    kept.len() == max_entries || !is_settled(expected, next.lsn.0)
                );
            }
        }
    }
}
