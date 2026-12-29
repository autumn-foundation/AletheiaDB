use super::*;
use crate::core::GLOBAL_INTERNER;

fn segment(min: u64, max: u64) -> SegmentMetadata {
    SegmentMetadata::new(LSN(min), LSN(max), max - min + 1)
}

fn declare(property: &str) -> WalOperation {
    WalOperation::DeclareUniqueConstraint {
        label: GLOBAL_INTERNER.intern("RetentionTest").unwrap(),
        property: GLOBAL_INTERNER.intern(property).unwrap(),
    }
}

fn drop_record(property: &str) -> WalOperation {
    match declare(property) {
        WalOperation::DeclareUniqueConstraint { label, property } => {
            WalOperation::DropUniqueConstraint { label, property }
        }
        other => other,
    }
}

#[test]
fn nothing_is_free_without_a_snapshot() {
    let retention = Retention::default();
    assert!(!retention.has_snapshot());
    assert!(!retention.frees(1, &segment(0, 0)));
}

/// Recovery starts at the manifest LSN, inclusive.
#[test]
fn a_segment_is_free_when_all_of_it_is_below_the_snapshot() {
    let retention = Retention::default();
    retention.snapshot_lsn().set(LSN(10));
    assert!(retention.has_snapshot());
    assert!(retention.frees(1, &segment(1, 9)));
    assert!(!retention.frees(1, &segment(1, 10)));
}

#[test]
fn an_older_manifest_takes_the_freedom_back() {
    let retention = Retention::default();
    retention.snapshot_lsn().set(LSN(10));
    retention.snapshot_lsn().lower_to(LSN(20));
    assert_eq!(retention.snapshot_lsn().get(), LSN(10));
    retention.snapshot_lsn().lower_to(LSN(5));
    assert!(!retention.frees(1, &segment(1, 9)));
}

#[test]
fn the_last_record_of_a_constraint_keeps_its_segment() {
    let retention = Retention::default();
    retention.snapshot_lsn().set(LSN(100));
    let entry = |lsn, operation| WalEntry::new(LSN(lsn), operation);
    let free = |id| retention.frees(id, &segment(1, 50));
    let records = |ids: &[u64]| -> Vec<u64> {
        let found = retention.constraint_records_in(ids);
        found.iter().map(|entry| entry.lsn.0).collect()
    };
    retention.note(&entry(12, declare("b")), 2);
    retention.note(&entry(10, declare("a")), 1);
    assert!(!free(1) && !free(2) && free(3));
    assert_eq!(records(&[1, 2, 3]), [10, 12]);

    // The drop replaces the declare. An older record that is read late does not
    // bring the declare back.
    retention.note(&entry(30, drop_record("a")), 3);
    retention.note(&entry(10, declare("a")), 1);
    assert!(free(1) && !free(3));

    // A copy moves the record.
    retention.note(&entry(30, drop_record("a")), 4);
    assert!(free(3) && !free(4));
    assert_eq!(records(&[3, 4]), [30]);
}
