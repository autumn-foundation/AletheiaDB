use proptest::prelude::*;

use super::*;

#[test]
fn one_file_needs_no_merge() {
    assert_eq!(plan(&[]), None);
    assert_eq!(plan(&[100]), None);
}

#[test]
fn small_files_wait_until_they_are_a_quarter_or_eight() {
    assert_eq!(plan(&[1000, 100, 100]), None);
    assert_eq!(plan(&[1000, 100, 100, 50]), Some(0..4));
    assert_eq!(plan(&[1000, 1, 1, 1, 1, 1, 1, 1]), None);
    assert_eq!(plan(&[1000, 1, 1, 1, 1, 1, 1, 1, 1]), Some(1..9));
}

#[test]
fn a_larger_merged_file_is_not_copied_for_a_few_small_ones() {
    assert_eq!(plan(&[1000, 90, 1, 1, 1, 1, 1, 1, 1]), Some(2..9));
    // Each file is larger than all the newer ones together.
    let sizes = [100_000, 128, 63, 31, 15, 7, 3, 1, 0];
    assert_eq!(plan(&sizes), Some(7..9));
}

#[test]
fn append_only_files_merge_when_the_newer_ones_outweigh_the_oldest() {
    assert_eq!(plan_append_only(&[]), None);
    assert_eq!(plan_append_only(&[100]), None);
    assert_eq!(plan_append_only(&[1, 1, 1, 1, 1, 1]), None);
    assert_eq!(plan_append_only(&[1, 1, 1, 1, 1, 1, 1]), Some(0..7));
    // `plan` would copy the large file here.
    assert_eq!(plan_append_only(&[1000, 300, 300]), None);
    assert_eq!(plan_append_only(&[1000, 1, 1, 1, 1, 1, 1, 1]), Some(1..8));
}

proptest! {
    /// Before the newest file came, the newer files held less than `TIER` times
    /// the oldest merged one. So a merge copies at most `TIER + 1` times that
    /// file plus the newest one, and its records end in a file that much larger.
    /// A record is thus the oldest in a merge only `log(saves)` times.
    #[test]
    fn append_only_files_stay_few_and_a_merge_copies_little(
        saves in proptest::collection::vec(800u64..1200, 1..2000)
    ) {
        let mut files = Vec::new();
        for save in &saves {
            files.push(*save);
            if let Some(range) = plan_append_only(&files) {
                prop_assert!(range.len() >= 2);
                prop_assert_eq!(range.end, files.len());
                let oldest = files[range.start];
                let merged = files.drain(range).sum();
                prop_assert!(merged >= oldest * (TIER + 1));
                prop_assert!(merged <= oldest * (TIER + 1) + save, "{merged} for {oldest}");
                files.push(merged);
                prop_assert_eq!(plan_append_only(&files), None);
            }
            // Each file makes the total at least 7/6 times larger, and the total
            // is at most 3,000 times the smallest file: 1 + log(3000) / log(7/6).
            prop_assert!(files.len() <= 53, "{} files", files.len());
        }
    }

    #[test]
    fn a_plan_is_a_run_of_files_that_ends_with_the_newest(
        sizes in proptest::collection::vec(0u64..10_000, 0..20)
    ) {
        match plan(&sizes) {
            Some(range) => {
                prop_assert!(range.len() >= 2);
                prop_assert_eq!(range.end, sizes.len());
            }
            None => prop_assert!(sizes.len() <= MAX_SMALL_FILES),
        }
    }

    #[test]
    fn merging_until_done_copies_each_byte_few_times(
        saves in proptest::collection::vec(1u64..2000, 50..400)
    ) {
        let mut files = vec![1_000_000u64];
        let mut copied = 0;
        for save in &saves {
            files.push(*save);
            while let Some(range) = plan(&files) {
                let merged = files.drain(range.clone()).sum();
                copied += merged;
                files.insert(range.start, merged);
            }
            prop_assert!(files.len() <= MAX_SMALL_FILES);
        }
        let saved: u64 = saves.iter().sum();
        // One full merge copies the large file and the quarter that caused it.
        let full = (saved / 250_000 + 1) * 1_300_000;
        prop_assert!(copied <= saved * 8 + full, "{} for {}", copied, saved);
    }
}

#[test]
fn a_marker_goes_only_with_the_oldest_file() {
    assert!(keeps(true, true) && keeps(true, false));
    assert!(keeps(false, false) && !keeps(false, true));
}
