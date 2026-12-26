use super::*;
use proptest::prelude::*;
use std::collections::BTreeSet;

const MAX: i64 = 24;

fn range(start: i64, end: i64) -> TimeRange {
    TimeRange::new(start.into(), end.into()).unwrap()
}

/// The set built from `ranges`, and the same set as plain integers.
fn build(ranges: &[(i64, i64)]) -> (ValidInstants, BTreeSet<i64>) {
    let mut set = ValidInstants::default();
    let mut model = BTreeSet::new();
    for &(start, end) in ranges {
        set.insert_all(&ValidInstants::from(range(start, end)));
        model.extend(start..end);
    }
    (set, model)
}

fn members(set: &ValidInstants) -> BTreeSet<i64> {
    (0..MAX)
        .filter(|&t| {
            let t = Timestamp::from(t);
            set.0.iter().any(|&(start, end)| start <= t && t < end)
        })
        .collect()
}

fn assert_normal(set: &ValidInstants) {
    assert!(set.0.iter().all(|(start, end)| start < end), "{set:?}");
    assert!(set.0.windows(2).all(|w| w[0].1 < w[1].0), "{set:?}");
}

fn ranges() -> impl Strategy<Value = Vec<(i64, i64)>> {
    prop::collection::vec(
        (0..MAX, 0..MAX).prop_map(|(a, b)| (a.min(b), a.max(b))),
        0..6,
    )
}

#[test]
fn an_empty_range_has_no_instants() {
    assert!(ValidInstants::from(range(3, 3)).is_empty());
}

#[test]
fn touching_ranges_join() {
    let (set, _) = build(&[(4, 6), (1, 4)]);
    assert_eq!(set, ValidInstants::from(range(1, 6)));
}

proptest! {
    /// Each operation agrees with the same operation on a set of integers.
    #[test]
    fn operations_match_integer_sets(a in ranges(), b in ranges(), r in (0..MAX, 0..MAX)) {
        let (a, a_model) = build(&a);
        let (b, b_model) = build(&b);
        assert_normal(&a);
        prop_assert_eq!(&members(&a), &a_model);
        prop_assert_eq!(a.is_empty(), a_model.is_empty());

        let without = a.without(&b);
        assert_normal(&without);
        prop_assert_eq!(members(&without), &a_model - &b_model);

        let (start, end) = (r.0.min(r.1), r.0.max(r.1));
        let within = a.within(range(start, end));
        assert_normal(&within);
        prop_assert_eq!(members(&within), &a_model & &(start..end).collect());
    }
}
