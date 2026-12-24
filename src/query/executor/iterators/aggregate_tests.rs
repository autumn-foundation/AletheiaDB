//! Grouped aggregation ([`AggregateIterator`]) against a naive reference that
//! keeps every row of every group: same groups, same discovery order, same
//! key values (the first row of a group names it), same aggregates.

use super::*;
use crate::core::id::VersionId;
use crate::core::property::PropertyMapBuilder;
use proptest::prelude::*;

struct Rows(std::vec::IntoIter<QueryRow>);

impl ResultIterator for Rows {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.0.next().map(Ok)
    }
}

/// The properties `a`, `b` and `v` of one row; `None` leaves the key out.
type Cells = [Option<PropertyValue>; 3];
const KEYS: [&str; 3] = ["agg_a", "agg_b", "agg_v"];

fn node_row(id: usize, cells: &Cells) -> QueryRow {
    let mut props = PropertyMapBuilder::new();
    for (key, value) in KEYS.iter().zip(cells) {
        if let Some(value) = value {
            props = props.insert(key, value.clone());
        }
    }
    QueryRow::from_entity(EntityResult::Node(Node::new(
        NodeId::new(id as u64 + 1).unwrap(),
        GLOBAL_INTERNER.intern("Person").unwrap(),
        props.build(),
        VersionId::new(1).unwrap(),
    )))
}

fn group_key(key: &str) -> AggregateGroupKey {
    AggregateGroupKey {
        property_key: key.to_string(),
        alias: format!("key_{key}"),
    }
}

fn spec(func: AggregateFunc, arg: AggregateArg, distinct: bool) -> AggregateSpec {
    AggregateSpec {
        func,
        distinct,
        alias: format!("{func:?}/{arg:?}/{distinct}"),
        arg,
    }
}

/// `count(*)`, `count(n)`, then every function over `v`, plain and `DISTINCT`.
fn all_aggregates() -> Vec<AggregateSpec> {
    let mut out = vec![
        spec(AggregateFunc::Count, AggregateArg::Star, false),
        spec(AggregateFunc::Count, AggregateArg::Entity, false),
    ];
    for func in [
        AggregateFunc::Count,
        AggregateFunc::Sum,
        AggregateFunc::Avg,
        AggregateFunc::Min,
        AggregateFunc::Max,
        AggregateFunc::Collect,
    ] {
        for distinct in [false, true] {
            out.push(spec(
                func,
                AggregateArg::Property(KEYS[2].to_string()),
                distinct,
            ));
        }
    }
    out
}

fn run(rows: Vec<QueryRow>, keys: &[&str], aggregates: Vec<AggregateSpec>) -> Vec<String> {
    let mut it = AggregateIterator::new(
        Box::new(Rows(rows.into_iter())),
        keys.iter().map(|k| group_key(k)).collect(),
        aggregates,
    );
    let mut out = Vec::new();
    while let Some(row) = it.next() {
        let row = row.unwrap();
        assert!(row.entity.is_null());
        out.push(format!("{:?}", row.columns.unwrap()));
    }
    out
}

/// The grouping identity of a value, written out as text: absent and null are
/// one group, `1` and `1.0` are one group, `0.0` and `-0.0` are one group, and
/// the string `"1"` is not the number.
fn identity(value: Option<&PropertyValue>) -> String {
    match value {
        None | Some(PropertyValue::Null) => "null".to_string(),
        Some(PropertyValue::Bool(b)) => format!("bool {b}"),
        Some(PropertyValue::Int(i)) => format!("whole {i}"),
        Some(PropertyValue::Float(f)) if f.is_finite() && f.fract() == 0.0 => {
            format!("whole {}", *f as i64)
        }
        Some(PropertyValue::Float(f)) => format!("float {:x}", f.to_bits()),
        Some(PropertyValue::String(s)) => format!("text {s}"),
        Some(other) => format!("other {other:?}"),
    }
}

fn reference_value(spec: &AggregateSpec, rows: &[&Cells]) -> PropertyValue {
    if !matches!(spec.arg, AggregateArg::Property(_)) {
        return PropertyValue::Int(rows.len() as i64);
    }
    let mut values: Vec<PropertyValue> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for value in rows.iter().filter_map(|c| c[2].as_ref()) {
        if matches!(value, PropertyValue::Null) {
            continue;
        }
        let id = identity(Some(value));
        if spec.distinct && seen.contains(&id) {
            continue;
        }
        seen.push(id);
        values.push(value.clone());
    }
    let numbers: Vec<f64> = values.iter().filter_map(property_as_f64).collect();
    // Not `iter().sum()`: that starts at `-0.0`, the aggregate at `0.0`.
    let sum = numbers.iter().fold(0.0, |a, b| a + b);
    let best = |want| {
        let mut best: Option<PropertyValue> = None;
        for v in &values {
            if best.as_ref().is_none_or(|b| compare_property(v, b) == want) {
                best = Some(v.clone());
            }
        }
        best.unwrap_or(PropertyValue::Null)
    };
    match spec.func {
        AggregateFunc::Count => PropertyValue::Int(values.len() as i64),
        AggregateFunc::Sum if values.iter().any(|v| matches!(v, PropertyValue::Float(_))) => {
            PropertyValue::Float(sum)
        }
        AggregateFunc::Sum => PropertyValue::Int(sum as i64),
        AggregateFunc::Avg if numbers.is_empty() => PropertyValue::Null,
        AggregateFunc::Avg => PropertyValue::Float(sum / numbers.len() as f64),
        AggregateFunc::Min => best(std::cmp::Ordering::Less),
        AggregateFunc::Max => best(std::cmp::Ordering::Greater),
        AggregateFunc::Collect => PropertyValue::Array(Arc::new(values)),
    }
}

fn reference(cells: &[Cells], keys: &[usize], aggregates: &[AggregateSpec]) -> Vec<String> {
    let mut groups: Vec<(Vec<String>, Vec<&Cells>)> = Vec::new();
    if keys.is_empty() {
        groups.push((Vec::new(), Vec::new()));
    }
    for row in cells {
        let id: Vec<String> = keys.iter().map(|k| identity(row[*k].as_ref())).collect();
        match groups.iter_mut().find(|(g, _)| *g == id) {
            Some((_, rows)) => rows.push(row),
            None => groups.push((id, vec![row])),
        }
    }
    groups
        .iter()
        .map(|(_, rows)| {
            let mut columns: Vec<(String, PropertyValue)> = keys
                .iter()
                .map(|k| {
                    let value = rows[0][*k].clone().unwrap_or(PropertyValue::Null);
                    (format!("key_{}", KEYS[*k]), value)
                })
                .collect();
            columns.extend(
                aggregates
                    .iter()
                    .map(|s| (s.alias.clone(), reference_value(s, rows))),
            );
            format!("{columns:?}")
        })
        .collect()
}

/// Few values, so groups fill up, and every pair that must or must not share
/// a group: null and absent, `1`/`1.0`/`"1"`, the signed zeros, NaN, a string
/// and an array.
fn value() -> impl Strategy<Value = Option<PropertyValue>> {
    prop_oneof![
        Just(None),
        Just(Some(PropertyValue::Null)),
        any::<bool>().prop_map(|b| Some(PropertyValue::Bool(b))),
        (0_i64..3).prop_map(|i| Some(PropertyValue::Int(i))),
        prop_oneof![
            Just(0.0),
            Just(-0.0),
            Just(1.0),
            Just(1.5),
            Just(f64::NAN),
            Just(f64::INFINITY)
        ]
        .prop_map(|f: f64| Some(PropertyValue::Float(f))),
        prop_oneof![Just(""), Just("1"), Just("x"), Just("null")]
            .prop_map(|s| Some(PropertyValue::from(s))),
        (0_i64..2).prop_map(|i| Some(PropertyValue::Array(Arc::new(vec![PropertyValue::Int(i)])))),
    ]
}

proptest! {
    #[test]
    fn aggregation_matches_a_naive_reference(
        cells in prop::collection::vec([value(), value(), value()], 0..60),
        key_count in 0_usize..=2,
    ) {
        let keys: Vec<usize> = (0..key_count).collect();
        let names: Vec<&str> = keys.iter().map(|k| KEYS[*k]).collect();
        let rows = cells.iter().enumerate().map(|(i, c)| node_row(i, c)).collect();
        prop_assert_eq!(
            run(rows, &names, all_aggregates()),
            reference(&cells, &keys, &all_aggregates())
        );
    }
}

#[test]
fn a_group_is_named_by_its_first_row() {
    let rows = vec![
        node_row(0, &[Some(PropertyValue::Float(1.0)), None, None]),
        node_row(1, &[Some(PropertyValue::Int(1)), None, None]),
        node_row(2, &[None, None, None]),
        node_row(3, &[Some(PropertyValue::Null), None, None]),
    ];
    let count = vec![spec(AggregateFunc::Count, AggregateArg::Star, false)];
    let got = run(rows, &[KEYS[0]], count);
    assert_eq!(got.len(), 2);
    assert!(
        got[0].contains("Float(1.0)") && got[0].contains("Int(2)"),
        "{got:?}"
    );
    assert!(
        got[1].contains("Null") && got[1].contains("Int(2)"),
        "{got:?}"
    );
}

/// A property key no write has interned yet when the query starts must still
/// be read once a later row carries it.
#[test]
fn a_key_interned_after_the_query_starts_still_groups() {
    struct Late(usize);
    impl ResultIterator for Late {
        fn next(&mut self) -> Option<Result<QueryRow>> {
            self.0 += 1;
            let key = "agg_key_interned_by_the_second_row";
            let props = match self.0 {
                1 => PropertyMapBuilder::new(),
                2 | 3 => PropertyMapBuilder::new().insert(key, 7_i64),
                _ => return None,
            };
            Some(Ok(QueryRow::from_entity(EntityResult::Node(Node::new(
                NodeId::new(self.0 as u64).unwrap(),
                GLOBAL_INTERNER.intern("Person").unwrap(),
                props.build(),
                VersionId::new(1).unwrap(),
            )))))
        }
    }
    let key = "agg_key_interned_by_the_second_row";
    let mut it = AggregateIterator::new(
        Box::new(Late(0)),
        vec![group_key(key)],
        vec![spec(
            AggregateFunc::Sum,
            AggregateArg::Property(key.to_string()),
            false,
        )],
    );
    let columns = |row: Option<Result<QueryRow>>| format!("{:?}", row.unwrap().unwrap().columns);
    assert!(columns(it.next()).contains("Null"));
    let second = columns(it.next());
    assert!(
        second.contains("Int(7)") && second.contains("Int(14)"),
        "{second}"
    );
    assert!(it.next().is_none());
}
