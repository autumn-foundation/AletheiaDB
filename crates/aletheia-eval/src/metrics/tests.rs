use super::*;

fn gold(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn retrieved(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn precision_at_k_basic() {
    // top-3 = [a, x, b]; gold = {a, b, c}; 2 relevant in top-3 → 2/3.
    let r = retrieved(&["a", "x", "b", "y"]);
    let g = gold(&["a", "b", "c"]);
    assert!((precision_at_k(&r, &g, 3) - 2.0 / 3.0).abs() < 1e-12);
}

#[test]
fn precision_at_k_larger_than_result_set() {
    // Only 2 retrieved, both relevant, but k=5 → fixed budget denominator 5.
    let r = retrieved(&["a", "b"]);
    let g = gold(&["a", "b", "c"]);
    assert!((precision_at_k(&r, &g, 5) - 2.0 / 5.0).abs() < 1e-12);
}

#[test]
fn precision_at_k_zero_guarded() {
    let r = retrieved(&["a"]);
    let g = gold(&["a"]);
    assert_eq!(precision_at_k(&r, &g, 0), 0.0);
}

#[test]
fn precision_at_k_empty_gold_is_zero() {
    let r = retrieved(&["a", "b"]);
    let g = gold(&[]);
    assert_eq!(precision_at_k(&r, &g, 2), 0.0);
}

#[test]
fn recall_at_k_basic() {
    // top-2 = [a, x]; gold {a, b, c}; 1 hit / 3 gold.
    let r = retrieved(&["a", "x", "b"]);
    let g = gold(&["a", "b", "c"]);
    assert!((recall_at_k(&r, &g, 2) - 1.0 / 3.0).abs() < 1e-12);
}

#[test]
fn recall_at_k_full() {
    let r = retrieved(&["a", "b", "c"]);
    let g = gold(&["a", "b", "c"]);
    assert!((recall_at_k(&r, &g, 3) - 1.0).abs() < 1e-12);
}

#[test]
fn recall_at_k_empty_gold_is_vacuously_one() {
    let r = retrieved(&["a"]);
    let g = gold(&[]);
    assert_eq!(recall_at_k(&r, &g, 3), 1.0);
}

#[test]
fn recall_at_k_larger_than_result_set() {
    // k exceeds retrieved length: still only the 2 present hits count.
    let r = retrieved(&["a", "b"]);
    let g = gold(&["a", "b", "c", "d"]);
    assert!((recall_at_k(&r, &g, 10) - 2.0 / 4.0).abs() < 1e-12);
}

#[test]
fn grounding_precision_basic() {
    // 2 of 4 retrieved are relevant.
    let r = retrieved(&["a", "x", "b", "y"]);
    let g = gold(&["a", "b", "c"]);
    assert!((grounding_precision(&r, &g) - 0.5).abs() < 1e-12);
}

#[test]
fn grounding_precision_empty_retrieval_is_zero() {
    let r = retrieved(&[]);
    let g = gold(&["a"]);
    assert_eq!(grounding_precision(&r, &g), 0.0);
}

#[test]
fn duplicate_hits_counted_once() {
    // Repeating a relevant key must not inflate the hit count.
    let r = retrieved(&["a", "a", "a"]);
    let g = gold(&["a", "b"]);
    // 1 unique hit within budget 3 → 1/3, not 3/3.
    assert!((precision_at_k(&r, &g, 3) - 1.0 / 3.0).abs() < 1e-12);
}

#[test]
fn temporal_accuracy_all_correct() {
    assert_eq!(temporal_accuracy(&[true, true, true]), 1.0);
}

#[test]
fn temporal_accuracy_mixed() {
    // The core signal: a question whose fact changed. Full config
    // (correct AS OF) → true, baseline (no anchoring) → false.
    assert_eq!(temporal_accuracy(&[true]), 1.0);
    assert_eq!(temporal_accuracy(&[false]), 0.0);
    assert_eq!(temporal_accuracy(&[true, false, true, false]), 0.5);
}

#[test]
fn temporal_accuracy_empty_is_zero() {
    assert_eq!(temporal_accuracy(&[]), 0.0);
}

#[test]
fn citation_validity_all_valid() {
    assert_eq!(citation_validity(&[true, true]), 1.0);
}

#[test]
fn citation_to_nonexistent_version_is_invalid() {
    // One citation resolves, one points at a non-existent version.
    assert_eq!(citation_validity(&[true, false]), 0.5);
}

#[test]
fn citation_validity_empty_is_one() {
    assert_eq!(citation_validity(&[]), 1.0);
}

#[test]
fn mean_basic() {
    assert!((mean(&[1.0, 0.0, 0.5]) - 0.5).abs() < 1e-12);
    assert_eq!(mean(&[]), 0.0);
}
