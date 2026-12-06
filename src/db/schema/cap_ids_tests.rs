use super::cap_ids;

#[test]
fn under_cap_is_untouched_and_not_sampled() {
    let mut ids = vec![5, 1, 3];
    let sampled = cap_ids(&mut ids, 10);
    assert!(!sampled);
    assert_eq!(ids, vec![5, 1, 3], "no truncation, order preserved");
}

#[test]
fn exactly_at_cap_is_untouched_and_not_sampled() {
    let mut ids = vec![5, 1, 3];
    let sampled = cap_ids(&mut ids, 3);
    assert!(!sampled);
    assert_eq!(ids, vec![5, 1, 3]);
}

#[test]
fn over_cap_truncates_to_the_cap_smallest_elements_and_is_sampled() {
    let mut ids = vec![9, 1, 5, 3, 7, 2];
    let sampled = cap_ids(&mut ids, 3);
    assert!(sampled);
    assert_eq!(ids.len(), 3);
    // select_nth_unstable only guarantees a correct partition, not a
    // sorted order among the kept elements -- compare as a set.
    let mut kept = ids.clone();
    kept.sort_unstable();
    assert_eq!(kept, vec![1, 2, 3], "kept elements are the 3 smallest");
}

#[test]
fn cap_of_zero_truncates_everything() {
    let mut ids = vec![1, 2, 3];
    let sampled = cap_ids(&mut ids, 0);
    assert!(sampled);
    assert!(ids.is_empty());
}
