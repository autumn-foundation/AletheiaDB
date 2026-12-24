//! `ORDER BY ... LIMIT`: a [`SortIterator`] under a [`LimitIterator`] keeps
//! only the rows the limit can return, and returns the same rows, in the same
//! order, with the same errors, as a full stable sort.

use super::*;
use crate::core::error::Error;
use crate::core::id::VersionId;
use crate::core::property::PropertyMapBuilder;
use crate::query::executor::profiling::{OpProfile, ProfilingIterator};
use proptest::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

/// Rows from a vector; counts pulls and records the last limit hint.
struct Rows {
    items: std::vec::IntoIter<Result<QueryRow>>,
    pulls: Arc<AtomicUsize>,
    hint: Arc<AtomicUsize>,
}

impl Rows {
    fn new(items: Vec<Result<QueryRow>>) -> Self {
        Self {
            items: items.into_iter(),
            pulls: Arc::new(AtomicUsize::new(0)),
            hint: Arc::new(AtomicUsize::new(usize::MAX)),
        }
    }
}

impl ResultIterator for Rows {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        let item = self.items.next();
        if item.is_some() {
            self.pulls.fetch_add(1, AtomicOrdering::Relaxed);
        }
        item
    }

    fn limit_hint(&mut self, max_rows: usize) {
        self.hint.store(max_rows, AtomicOrdering::Relaxed);
    }
}

/// A `Person` node `id` with an optional `age` and an optional `name`.
fn person(id: u64, age: Option<PropertyValue>, name: Option<&str>) -> QueryRow {
    let mut props = PropertyMapBuilder::new();
    if let Some(age) = age {
        props = props.insert("age", age);
    }
    if let Some(name) = name {
        props = props.insert("name", name);
    }
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    QueryRow::from_entity(EntityResult::Node(Node::new(
        NodeId::new(id).unwrap(),
        label,
        props.build(),
        VersionId::new(1).unwrap(),
    )))
}

fn ids(rows: &[QueryRow]) -> Vec<u64> {
    rows.iter()
        .map(|r| r.entity.as_node().unwrap().id.as_u64())
        .collect()
}

fn drain(mut it: impl ResultIterator) -> Result<Vec<QueryRow>> {
    let mut out = Vec::new();
    while let Some(row) = it.next() {
        out.push(row?);
    }
    Ok(out)
}

fn by_age_desc() -> Vec<(SortKey, bool)> {
    vec![(SortKey::Property("age".to_string()), true)]
}

/// `n` rows whose ages cycle through 0..10, so every age ties.
fn tied_rows(n: u64) -> Vec<Result<QueryRow>> {
    (1..=n)
        .map(|i| Ok(person(i, Some(PropertyValue::Int((i % 10) as i64)), None)))
        .collect()
}

#[test]
fn top_n_sort_holds_only_the_rows_the_limit_returns() {
    let mut sort = SortIterator::new(Box::new(Rows::new(tied_rows(1_000))), by_age_desc());
    sort.limit_hint(3);
    let first = sort.next().unwrap().unwrap();
    assert_eq!(first.entity.as_node().unwrap().id.as_u64(), 9);
    // `keep` rows plus the one row being compared, not the 1,000 input rows.
    assert!(sort.peak_held <= 4, "held {} rows", sort.peak_held);
}

#[test]
fn sort_without_a_hint_holds_every_row() {
    let mut sort = SortIterator::new(Box::new(Rows::new(tied_rows(100))), by_age_desc());
    let _ = sort.next();
    assert_eq!(sort.peak_held, 100);
}

/// `n` rows whose ages are a permutation of `0..n` (for an odd `n`).
fn shuffled_rows(n: u64) -> Vec<Result<QueryRow>> {
    (1..=n)
        .map(|i| {
            Ok(person(
                i,
                Some(PropertyValue::Int((i * 512 % n) as i64)),
                None,
            ))
        })
        .collect()
}

#[test]
fn a_full_sort_reads_each_key_once_per_row() {
    let mut keys = by_age_desc();
    keys.push((SortKey::Property("name".to_string()), false));
    let mut sort = SortIterator::new(Box::new(Rows::new(shuffled_rows(1_001))), keys);
    let _ = sort.next();
    assert_eq!(sort.key_reads.get(), 2 * 1_001);
}

#[test]
fn a_top_n_sort_reads_each_dropped_row_once() {
    let mut sort = SortIterator::new(Box::new(Rows::new(shuffled_rows(1_001))), by_age_desc());
    sort.limit_hint(3);
    let _ = sort.next();
    // One read per row, plus one for each row that entered the top 3.
    let reads = sort.key_reads.get();
    assert!((1_001..1_101).contains(&reads), "{reads} key reads");
}

#[test]
fn top_n_keeps_input_order_among_ties() {
    // Ages 9 are ids 9, 19, 29, ...; a stable sort returns them in that order.
    let limit = LimitIterator::new(
        Box::new(SortIterator::new(
            Box::new(Rows::new(tied_rows(1_000))),
            by_age_desc(),
        )),
        2,
        5,
    );
    assert_eq!(ids(&drain(limit).unwrap()), vec![29, 39, 49, 59, 69]);
}

#[test]
fn top_n_with_limit_larger_than_input_returns_every_row_sorted() {
    let limit = LimitIterator::new(
        Box::new(SortIterator::new(
            Box::new(Rows::new(tied_rows(30))),
            by_age_desc(),
        )),
        0,
        1_000,
    );
    let got = ids(&drain(limit).unwrap());
    assert_eq!(got.len(), 30);
    assert_eq!(&got[..4], &[9, 19, 29, 8]);
}

#[test]
fn limit_zero_still_pulls_every_input_row() {
    let rows = Rows::new(tied_rows(50));
    let pulls = Arc::clone(&rows.pulls);
    let limit = LimitIterator::new(
        Box::new(SortIterator::new(Box::new(rows), by_age_desc())),
        0,
        0,
    );
    assert!(drain(limit).unwrap().is_empty());
    // The sort drains its input before the limit asks for anything; a limit of
    // 0 asks for nothing, so nothing is pulled at all -- as before the hint.
    assert_eq!(pulls.load(AtomicOrdering::Relaxed), 0);

    let rows = Rows::new(tied_rows(50));
    let pulls = Arc::clone(&rows.pulls);
    let mut sort = SortIterator::new(Box::new(rows), by_age_desc());
    sort.limit_hint(0);
    assert!(sort.next().is_none());
    assert_eq!(pulls.load(AtomicOrdering::Relaxed), 50);
}

#[test]
fn top_n_returns_an_input_error_after_the_kept_rows() {
    let mut items = tied_rows(200);
    items.insert(150, Err(Error::Other("boom".to_string())));
    let mut sort = SortIterator::new(Box::new(Rows::new(items)), by_age_desc());
    sort.limit_hint(3);
    assert!(matches!(sort.next(), Some(Err(Error::Other(m))) if m == "boom"));
}

#[test]
fn limit_hint_reaches_the_sort_through_skip_limit_and_wrappers() {
    // SKIP 20 LIMIT 5 plans as Limit(5, 0) over Limit(MAX, 20): the sort
    // needs 25 rows. Deadline and profiling wrappers forward the hint.
    let rows = Rows::new(tied_rows(10));
    let hint = Arc::clone(&rows.hint);
    let poll = DeadlinePoll::new(
        std::time::Instant::now() + std::time::Duration::from_secs(60),
        None,
    );
    let wrapped: Box<dyn ResultIterator> = Box::new(ProfilingIterator::new(
        Box::new(DeadlinePollIterator::new(Box::new(rows), poll)),
        Arc::new(OpProfile::new("Sort", 1)),
    ));
    let skip = LimitIterator::new(wrapped, 20, usize::MAX);
    assert_eq!(hint.load(AtomicOrdering::Relaxed), usize::MAX);
    let _limit = LimitIterator::new(Box::new(skip), 0, 5);
    assert_eq!(hint.load(AtomicOrdering::Relaxed), 25);
}

#[test]
fn provenance_sort_key_ignores_the_hint() {
    let mut sort = SortIterator::new(
        Box::new(Rows::new(tied_rows(40))),
        vec![(
            SortKey::Provenance(crate::query::ir::ProvenanceField::Confidence),
            true,
        )],
    );
    sort.limit_hint(2);
    let _ = sort.next();
    assert_eq!(sort.peak_held, 40);
}

/// One generated row: an `age` that is an `Int`, a `Float` or absent, and a
/// `name` that is a short string or absent. Each key holds one comparable
/// type (or null), so the comparator is a total order (#4075 is out of scope).
fn arb_row() -> impl Strategy<Value = (Option<PropertyValue>, Option<String>)> {
    let age = prop_oneof![
        3 => (0_i64..6).prop_map(|v| Some(PropertyValue::Int(v))),
        1 => (0_i64..6).prop_map(|v| Some(PropertyValue::Float(v as f64 + 0.5))),
        1 => Just(None),
    ];
    let name = prop_oneof![
        3 => "[a-c]{0,2}".prop_map(Some),
        1 => Just(None),
    ];
    (age, name)
}

fn arb_keys() -> impl Strategy<Value = Vec<(SortKey, bool)>> {
    let key = prop_oneof![
        Just(SortKey::Property("age".to_string())),
        Just(SortKey::Property("name".to_string())),
        Just(SortKey::Property("missing".to_string())),
    ];
    prop::collection::vec((key, any::<bool>()), 1..3)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// `Limit(Sort)` and `Limit(Limit(Sort))` return exactly the rows of a full
    /// stable sort, skipped and truncated, whatever the hint.
    #[test]
    fn top_n_matches_a_full_stable_sort(
        rows in prop::collection::vec(arb_row(), 0..120),
        keys in arb_keys(),
        offset in 0_usize..40,
        count in prop_oneof![0_usize..40, Just(usize::MAX)],
    ) {
        let make = || -> Vec<Result<QueryRow>> {
            rows.iter()
                .enumerate()
                .map(|(i, (age, name))| Ok(person(i as u64 + 1, age.clone(), name.as_deref())))
                .collect()
        };
        // The model: every row, stable-sorted by the same comparator, no hint.
        let full = drain(SortIterator::new(Box::new(Rows::new(make())), keys.clone())).unwrap();
        let want: Vec<u64> = ids(&full).into_iter().skip(offset).take(count).collect();

        let one = LimitIterator::new(
            Box::new(SortIterator::new(Box::new(Rows::new(make())), keys.clone())),
            offset,
            count,
        );
        prop_assert_eq!(&ids(&drain(one).unwrap()), &want);

        // SKIP/LIMIT as the planner builds it.
        let skip = LimitIterator::new(
            Box::new(SortIterator::new(Box::new(Rows::new(make())), keys)),
            offset,
            usize::MAX,
        );
        let two = LimitIterator::new(Box::new(skip), 0, count);
        prop_assert_eq!(ids(&drain(two).unwrap()), want);
    }
}

/// A NaN score compares with no other score. It ties with a missing score, so
/// the comparator stays a total order and real scores sort around it.
#[test]
fn nan_scores_sort_as_missing_scores() {
    let scores = [Some(0.5), Some(f32::NAN), Some(0.9), None, Some(0.1)];
    let rows = (1..)
        .zip(scores)
        .map(|(id, score)| {
            let mut row = person(id, None, None);
            row.score = score;
            Ok(row)
        })
        .collect();
    let mut sort = SortIterator::new(Box::new(Rows::new(rows)), vec![(SortKey::Score, true)]);
    let mut ids = Vec::new();
    while let Some(row) = sort.next() {
        ids.push(row.unwrap().entity.as_node().unwrap().id.as_u64());
    }
    assert_eq!(ids, [3, 1, 5, 2, 4]);
}
