use super::*;
use crate::core::changefeed::EntityKind;
use crate::core::temporal::Timestamp;

fn tr(from: i64, to: i64) -> TimeRange {
    TimeRange::new(Timestamp::from(from), Timestamp::from(to)).unwrap()
}

fn node_cursor(tx: i64, id: u64) -> ChangeCursor {
    ChangeCursor::for_version(Timestamp::from(tx), EntityKind::Node, id, id)
}

#[test]
fn unseeded_directory_degrades_even_when_complete() {
    // A never-seeded directory is trivially `complete` (empty), but must still degrade — a
    // failed/absent seed must never serve an empty set as if it were a complete answer.
    let dir = ColdChangeDirectory::new(1000);
    assert!(dir.is_complete());
    assert!(!dir.is_seeded());
    assert!(
        dir.eligible_candidates(&tr(0, 1_000_000), None, usize::MAX, false)
            .is_none(),
        "unseeded directory must degrade to scan"
    );
}

#[test]
fn degraded_directory_never_serves() {
    let dir = ColdChangeDirectory::new(1000);
    dir.mark_degraded();
    // A subsequent successful seed can never un-degrade it.
    dir.mark_seeded();
    assert!(dir.is_degraded());
    assert!(
        dir.eligible_candidates(&tr(0, 1_000_000), None, usize::MAX, false)
            .is_none()
    );
}

#[test]
fn empty_directory_seeded_serves_empty() {
    let dir = ColdChangeDirectory::new(1000);
    dir.mark_seeded();
    assert!(dir.is_complete());
    let got = dir
        .eligible_candidates(&tr(0, 1_000_000), None, usize::MAX, false)
        .unwrap();
    assert!(got.is_empty());
}

#[test]
fn ranges_half_open_window() {
    let dir = ColdChangeDirectory::new(1000);
    for i in 1..=10u64 {
        dir.insert(node_cursor((i as i64) * 100, i));
    }
    dir.mark_seeded();
    // Window [300, 700): ticks 300,400,500,600 -> ids 3,4,5,6.
    let got = dir
        .eligible_candidates(&tr(300, 700), None, usize::MAX, false)
        .unwrap();
    let ids: Vec<u64> = got.iter().map(|c| c.version_id).collect();
    assert_eq!(ids, vec![3, 4, 5, 6]);
}

#[test]
fn resume_after_is_exclusive() {
    let dir = ColdChangeDirectory::new(1000);
    for i in 1..=10u64 {
        dir.insert(node_cursor((i as i64) * 100, i));
    }
    dir.mark_seeded();
    let resume = node_cursor(400, 4);
    let got = dir
        .eligible_candidates(&tr(0, 1000), Some(resume), usize::MAX, false)
        .unwrap();
    let ids: Vec<u64> = got.iter().map(|c| c.version_id).collect();
    assert_eq!(
        ids,
        vec![5, 6, 7, 8, 9],
        "strictly greater than the resume anchor"
    );
}

#[test]
fn bound_caps_unfiltered_candidate_prefix() {
    let dir = ColdChangeDirectory::new(1000);
    for i in 1..=10u64 {
        dir.insert(node_cursor((i as i64) * 100, i));
    }
    dir.mark_seeded();
    // Unfiltered, bound 3 over window [0, 1100): only the ascending prefix 1,2,3 is collected.
    let got = dir
        .eligible_candidates(&tr(0, 1100), None, 3, false)
        .unwrap();
    let ids: Vec<u64> = got.iter().map(|c| c.version_id).collect();
    assert_eq!(ids, vec![1, 2, 3], "unfiltered bound caps the prefix");
    // Filtered: the full in-window range is collected (survival can't be predicted).
    let got_filtered = dir
        .eligible_candidates(&tr(0, 1100), None, 3, true)
        .unwrap();
    assert_eq!(
        got_filtered.len(),
        10,
        "filtered query keeps the full range"
    );
}

#[test]
fn eviction_sets_watermark_and_degrades_old_window() {
    let dir = ColdChangeDirectory::new(3);
    for i in 1..=10u64 {
        dir.insert(node_cursor((i as i64) * 100, i));
    }
    dir.mark_seeded();
    assert!(!dir.is_complete());
    assert_eq!(dir.len(), 3, "capped to max_entries");
    // Recent window above the watermark is eligible.
    assert!(
        dir.eligible_candidates(&tr(850, 1100), None, usize::MAX, false)
            .is_some()
    );
    // Old window below the watermark degrades.
    assert!(
        dir.eligible_candidates(&tr(0, 500), None, usize::MAX, false)
            .is_none()
    );
}

#[test]
fn disabled_directory_always_degrades() {
    let dir = ColdChangeDirectory::new(0);
    dir.insert(node_cursor(100, 1));
    dir.mark_seeded();
    assert_eq!(dir.len(), 0);
    assert!(
        dir.eligible_candidates(&tr(0, 1000), None, usize::MAX, false)
            .is_none()
    );
}

#[test]
fn a_structural_version_takes_no_place_on_a_page() {
    let directory = ColdChangeDirectory::new(100);
    let structural = VersionId::structural(1).unwrap().as_u64();
    let change = ChangeCursor::for_version(Timestamp::from(10), EntityKind::Node, 1, 2);
    directory.insert_many([
        ChangeCursor::for_version(Timestamp::from(10), EntityKind::Node, 1, structural),
        ChangeCursor::for_version(Timestamp::from(5), EntityKind::Node, 1, structural),
        change,
    ]);
    directory.mark_seeded();
    let page = directory.eligible_candidates(&tr(0, 100), None, 1, false);
    assert_eq!(page, Some(vec![change]));
}
