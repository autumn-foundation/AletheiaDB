use super::*;
use proptest::prelude::*;

fn id(n: u64) -> NodeId {
    NodeId::new(n).expect("id")
}

fn index(values: &[(u64, PropertyValue)]) -> OrderedPropertyIndex {
    OrderedPropertyIndex::build(values.iter().map(|(n, v)| (id(*n), Some(v.clone()))))
}

/// Values of each type, with ties, edge numbers, and values no range holds.
fn value() -> impl Strategy<Value = PropertyValue> {
    prop_oneof![
        Just(PropertyValue::Null),
        any::<bool>().prop_map(PropertyValue::Bool),
        (-3i64..4).prop_map(PropertyValue::Int),
        prop_oneof![
            Just(i64::MIN),
            Just(i64::MAX),
            Just((1 << 53) + 1),
            Just(1 << 53)
        ]
        .prop_map(PropertyValue::Int),
        prop_oneof![
            Just(-0.0),
            Just(0.5),
            Just(2.0),
            Just(f64::NAN),
            Just(f64::INFINITY),
            Just(f64::NEG_INFINITY),
            Just(9_007_199_254_740_992.0)
        ]
        .prop_map(PropertyValue::Float),
        "[ab\u{10ffff}]{0,3}".prop_map(|s| PropertyValue::from(s.as_str())),
        Just(PropertyValue::Bytes(vec![1, 2].into())),
        Just(PropertyValue::array(vec![PropertyValue::Int(1)])),
    ]
}

fn nodes() -> impl Strategy<Value = Vec<(u64, PropertyValue)>> {
    prop::collection::vec(value(), 0..40).prop_map(|values| (1u64..).zip(values).collect())
}

/// What `WHERE` says about `a op b`: `None` when the two do not compare.
fn compare(a: &PropertyValue, b: &PropertyValue) -> Option<Ordering> {
    use PropertyValue::{Bool, Float, Int, String};
    match (a, b) {
        (Float(x), _) if x.is_nan() => None,
        (_, Float(y)) if y.is_nan() => None,
        (Int(_) | Float(_), Int(_) | Float(_)) | (String(_), String(_)) | (Bool(_), Bool(_)) => {
            Some(a.total_order(b))
        }
        _ => None,
    }
}

fn ids_where(nodes: &[(u64, PropertyValue)], keep: impl Fn(&PropertyValue) -> bool) -> Vec<NodeId> {
    nodes
        .iter()
        .filter(|(_, v)| keep(v))
        .map(|(n, _)| id(*n))
        .collect()
}

proptest! {
    /// A range holds exactly the values for which the comparison is true, and
    /// an intersection holds the values of both.
    #[test]
    fn ranges_agree_with_the_comparison(nodes in nodes(), a in value(), b in value(), incl in any::<[bool; 2]>()) {
        let index = index(&nodes);
        let is_above = |v: &PropertyValue| compare(v, &a)
            .is_some_and(|o| o.is_gt() || (incl[0] && o.is_eq()));
        let is_below = |v: &PropertyValue| compare(v, &b)
            .is_some_and(|o| o.is_lt() || (incl[1] && o.is_eq()));
        let above = ValueRange::above(a.clone(), incl[0]);
        let below = ValueRange::below(b.clone(), incl[1]);
        let ids = |range: &Option<ValueRange>| range.as_ref().map_or_else(Vec::new, |r| index.ids_in(r));
        prop_assert_eq!(ids(&above), ids_where(&nodes, is_above));
        prop_assert_eq!(ids(&below), ids_where(&nodes, is_below));
        if let (Some(above), Some(below)) = (above, below) {
            let both = above.clone().intersect(below.clone());
            let expected = ids_where(&nodes, |v| is_above(v) && is_below(v));
            prop_assert_eq!(index.count_in(&both, usize::MAX), expected.len());
            prop_assert_eq!(index.count_in(&both, 2), expected.len().min(2));
            prop_assert_eq!(&index.ids_in(&both), &expected);
            prop_assert_eq!(&index.ids_in(&below.intersect(above)), &expected);
        }
    }

    #[test]
    fn a_prefix_range_holds_the_strings_with_the_prefix(nodes in nodes(), prefix in "[ab\u{10ffff}]{0,2}") {
        let expected = ids_where(&nodes, |v| v.as_str().is_some_and(|s| s.starts_with(&prefix)));
        prop_assert_eq!(index(&nodes).ids_in(&ValueRange::prefix(&prefix)), expected);
    }

    /// Pages of any size, one after the other, are the stable sort of the
    /// nodes by id, in both directions and inside a range.
    #[test]
    fn pages_are_the_stable_sort(
        nodes in nodes(),
        descending in any::<bool>(),
        size in 1usize..7,
        low in prop::option::of(value()),
    ) {
        let range = low.clone().and_then(|low| ValueRange::above(low, true));
        let mut expected = nodes.clone();
        if range.is_some() {
            let low = low.expect("a range has a value");
            expected.retain(|(_, v)| compare(v, &low).is_some_and(Ordering::is_ge));
        }
        expected.sort_by(|(_, a), (_, b)| {
            PropertyValue::sort_key_order(Some(a), Some(b), descending)
        });

        let index = index(&nodes);
        let mut got = Vec::new();
        let mut last = None;
        loop {
            let page = index.page(range.as_ref(), last.as_ref(), descending, size);
            prop_assert!(page.len() <= size);
            let Some(end) = page.last() else { break };
            last = Some(end.clone());
            got.extend(page.iter().map(|e| e.id));
        }
        let expected: Vec<NodeId> = expected.iter().map(|(n, _)| id(*n)).collect();
        prop_assert_eq!(got, expected);
    }
}

#[test]
fn the_successor_of_a_prefix_skips_the_surrogates() {
    assert_eq!(prefix_successor("ab").as_deref(), Some("ac"));
    assert_eq!(prefix_successor("a\u{d7ff}").as_deref(), Some("a\u{e000}"));
    assert_eq!(prefix_successor("a\u{10ffff}").as_deref(), Some("b"));
    assert_eq!(prefix_successor("\u{10ffff}"), None);
    assert_eq!(prefix_successor(""), None);
}
