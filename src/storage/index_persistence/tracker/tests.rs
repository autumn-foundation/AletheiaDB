//! Tests for the background persistence tracking mechanism.
//!
//! This module verifies the `PersistenceTracker`'s ability to count mutations
//! and track LSNs to trigger automatic background saves.

use crate::storage::index_persistence::tracker::{IndexPart, PersistenceTracker};

#[test]
fn test_tracker_initialization() {
    let tracker = PersistenceTracker::new();
    assert_eq!(tracker.unsaved_mutations(IndexPart::Vector), 0);
    assert_eq!(tracker.unsaved_mutations(IndexPart::Graph), 0);
    assert_eq!(tracker.unsaved_mutations(IndexPart::Temporal), 0);
    assert_eq!(tracker.unsaved_mutations(IndexPart::Strings), 0);
    assert!(!tracker.is_shutdown());
}

#[test]
fn test_mutation_counting() {
    let tracker = PersistenceTracker::new();

    tracker.record_mutation(IndexPart::Vector);
    tracker.record_mutation(IndexPart::Vector);
    assert_eq!(tracker.unsaved_mutations(IndexPart::Vector), 2);

    tracker.record_mutation(IndexPart::Graph);
    assert_eq!(tracker.unsaved_mutations(IndexPart::Graph), 1);

    tracker.record_mutation(IndexPart::Temporal);
    tracker.record_mutation(IndexPart::Temporal);
    tracker.record_mutation(IndexPart::Temporal);
    assert_eq!(tracker.unsaved_mutations(IndexPart::Temporal), 3);

    tracker.record_mutation(IndexPart::Strings);
    assert_eq!(tracker.unsaved_mutations(IndexPart::Strings), 1);
}

/// A change that is counted while a save runs is not in the file.
#[test]
fn a_save_covers_only_the_changes_before_it() {
    let tracker = PersistenceTracker::new();
    for part in IndexPart::ALL {
        tracker.record_mutation(part);
        let mark = tracker.start_save(part);
        tracker.record_mutation(part);
        tracker.finish_save(mark, 5);
        assert_eq!(tracker.unsaved_mutations(part), 1, "{part:?}");
        assert!(!tracker.is_saved(part, 5), "{part:?}");

        let mark = tracker.start_save(part);
        tracker.finish_save(mark, 5);
        assert_eq!(tracker.unsaved_mutations(part), 0, "{part:?}");
        assert!(tracker.is_saved(part, 5), "{part:?}");
        assert!(!tracker.is_saved(part, 6), "a commit came after: {part:?}");
    }
    assert_eq!(tracker.get_safe_manifest_lsn(), 5);
}

/// The history of a replica is not in its local WAL, so the WAL position does
/// not show that something changed.
#[test]
fn a_replica_never_counts_as_saved() {
    let tracker = PersistenceTracker::new();
    tracker.loaded_all_at(9);
    assert!(tracker.is_saved(IndexPart::Graph, 9));
    tracker.follow_primary(9);
    assert!(!tracker.is_saved(IndexPart::Graph, 9));
    tracker.finish_save(tracker.start_save(IndexPart::Graph), 9);
    assert!(!tracker.is_saved(IndexPart::Graph, 9));
    tracker.stop_following_primary();
    assert!(!tracker.is_saved(IndexPart::Graph, 9));
}

#[test]
fn test_shutdown_signal() {
    let tracker = PersistenceTracker::new();
    assert!(!tracker.is_shutdown());

    tracker.signal_shutdown();
    assert!(tracker.is_shutdown());
    assert!(!tracker.skips_final_persist());
}

#[test]
fn test_shutdown_signal_without_persist() {
    let tracker = PersistenceTracker::new();

    tracker.signal_shutdown_without_persist();
    assert!(tracker.is_shutdown());
    assert!(tracker.skips_final_persist());
}

#[test]
fn test_time_tracking() {
    let tracker = PersistenceTracker::new();
    // Just verify it doesn't panic and returns reasonable values
    // We can't mock SystemTime easily without a trait, but we can check bounds
    let seconds = tracker.seconds_since_save(IndexPart::Vector);
    assert!(seconds < 100); // Should be very recent
}

/// On a replica only the applier moves the recorded LSN (Issue #4160).
#[test]
fn a_replica_does_not_record_its_local_wal_position() {
    let tracker = PersistenceTracker::new();
    tracker.set_start_lsn(9);
    assert_eq!(tracker.lsn_to_record(9), 9);

    // The resume point can be behind what an earlier persist recorded.
    tracker.follow_primary(5);
    assert_eq!(tracker.lsn_to_record(9), 5);
    for part in IndexPart::ALL {
        tracker.finish_save(tracker.start_save(part), 7);
    }
    assert_eq!(tracker.lsn_to_record(9), 7);

    tracker.stop_following_primary();
    assert_eq!(tracker.lsn_to_record(9), 9);
}
