//! `TemporalWindowAggregateIterator` against a model that states the window
//! contract directly: for every window and entity, search the entity's whole
//! timeline. The boundary contract is in [`crate::query::temporal_window`].

use super::*;
use crate::AletheiaDB;
use crate::api::transaction::WriteRequestOptions;
use crate::core::property::{PropertyMap, PropertyMapBuilder};
use crate::query::ir::WindowAggregateSpec;
use crate::query::temporal_window::{Window, WindowGranularity, WindowUnit, generate_windows};
use proptest::prelude::*;

const MINUTE: i64 = 60_000_000;

struct Rows(std::vec::IntoIter<NodeId>);

impl ResultIterator for Rows {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        let id = self.0.next()?;
        Some(Ok(QueryRow::from_entity(EntityResult::NodeId(id))))
    }
}

/// One write: valid time in half minutes, so that a version can start on a
/// window boundary or inside a window, one microsecond of offset, and the
/// value it gives to `v`.
type Write = (i64, i64, Option<PropertyValue>);

fn value() -> impl Strategy<Value = Option<PropertyValue>> {
    prop_oneof![
        4 => (-3i64..4).prop_map(|i| Some(PropertyValue::Int(i))),
        // Halves: a sum is exact, and equals an integer half of the time.
        2 => (-6i64..7).prop_map(|i| Some(PropertyValue::Float(i as f64 * 0.5))),
        1 => Just(Some(PropertyValue::from("text"))),
        1 => Just(Some(PropertyValue::Null)),
        1 => Just(None),
    ]
}

fn writes() -> impl Strategy<Value = Vec<Write>> {
    prop::collection::vec((1i64..40, -1i64..2, value()), 1..9)
}

fn properties(value: &Option<PropertyValue>) -> PropertyMap {
    let other = PropertyMapBuilder::new().insert("other", 1i64);
    match value {
        Some(v) => other.insert("v", v.clone()).build(),
        None => other.build(),
    }
}

struct Fixture {
    db: AletheiaDB,
    nodes: Vec<NodeId>,
    /// A transaction time in the middle of the updates.
    pin: Timestamp,
}

fn fixture(histories: &[Vec<Write>]) -> Fixture {
    let db = AletheiaDB::new().expect("db");
    let at = |w: &Write| {
        WriteRequestOptions::new().with_valid_from(Timestamp::from(w.0 * MINUTE / 2 + w.1))
    };
    let nodes: Vec<NodeId> = histories
        .iter()
        .map(|h| {
            db.create_node_with_options("Thing", properties(&h[0].2), at(&h[0]))
                .expect("node")
        })
        .collect();
    let mut pin = crate::core::temporal::time::now();
    for (i, (h, id)) in histories.iter().zip(&nodes).enumerate() {
        for w in &h[1..] {
            // Some backfills are refused; both sides then read the same rest.
            let _ = db.update_node_with_options(*id, properties(&w.2), at(w));
        }
        if i == histories.len() / 2 {
            pin = crate::core::temporal::time::now();
        }
    }
    if histories.len() > 2 {
        let _ = db.retract_node(nodes[1], Timestamp::from(15 * MINUTE));
    }
    Fixture { db, nodes, pin }
}

/// Every function with every argument the converter accepts for it. `never`
/// is a property that no write has.
fn aggregates() -> Vec<WindowAggregateSpec> {
    use WindowAggFunc::{Avg, Changes, Count, Max, Min, Sum};
    let mut out = Vec::new();
    for func in [Count, Sum, Avg, Min, Max, Changes] {
        let mut args: Vec<WindowAggArg> = ["v", "other", "window_tests_never"]
            .map(|k| WindowAggArg::Property(k.to_string()))
            .into();
        if matches!(func, Count | Changes) {
            args.push(WindowAggArg::Star);
        }
        for arg in args {
            let output_name = format!("{func:?} {arg:?}");
            out.push(WindowAggregateSpec {
                func,
                arg,
                output_name,
            });
        }
    }
    out
}

fn spec(from: i64, to: i64, minutes: u32, as_of: Timestamp) -> TemporalWindowSpec {
    TemporalWindowSpec {
        granularity: WindowGranularity {
            count: minutes,
            unit: WindowUnit::Minute,
        },
        range_start_micros: from,
        range_end_micros: to,
        as_of_system_time: as_of,
        aggregates: aggregates(),
    }
}

/// The aggregate columns of every window, in window order.
fn answer(fx: &Fixture, spec: &TemporalWindowSpec) -> Vec<Vec<PropertyValue>> {
    let mut iter = TemporalWindowAggregateIterator::new(
        Box::new(Rows(fx.nodes.clone().into_iter())),
        spec.clone(),
        Arc::clone(&fx.db.historical),
    );
    std::iter::from_fn(|| iter.next())
        .map(|r| {
            let columns = r.expect("row").columns.expect("columns");
            columns.into_iter().skip(2).map(|(_, v)| v).collect()
        })
        .collect()
}

/// A timeline as `(valid_from, properties)`, sorted: the latest write as of
/// `as_of` for each valid time.
fn timeline(fx: &Fixture, id: NodeId, as_of: Timestamp) -> Vec<(i64, PropertyMap)> {
    let mut latest = std::collections::BTreeMap::new();
    let history = fx.db.get_node_history(id).expect("history");
    for v in history.versions {
        let recorded = v.temporal.transaction_time().start();
        let from = v.temporal.valid_time().start().wallclock();
        let newer = |(seen, _): &(Timestamp, PropertyMap)| *seen < recorded;
        if recorded <= as_of && latest.get(&from).is_none_or(newer) {
            latest.insert(from, (recorded, v.properties));
        }
    }
    latest.into_iter().map(|(t, (_, p))| (t, p)).collect()
}

fn model_window(
    timelines: &[Vec<(i64, PropertyMap)>],
    window: &Window,
    agg: &WindowAggregateSpec,
) -> PropertyValue {
    let read = |p: &PropertyMap| match &agg.arg {
        WindowAggArg::Star => None,
        WindowAggArg::Property(key) => p.get(key).cloned(),
    };
    if agg.func == WindowAggFunc::Changes {
        let mut changes = 0;
        for t in timelines {
            for (i, (from, props)) in t.iter().enumerate() {
                let before = i.checked_sub(1).and_then(|p| read(&t[p].1));
                let differs = agg.arg == WindowAggArg::Star || read(props) != before;
                let inside = (window.start_micros..window.end_micros).contains(from);
                changes += i64::from(inside && differs);
            }
        }
        return PropertyValue::Int(changes);
    }
    // What each entity is at the start of the window, if it is there at all.
    let samples: Vec<&PropertyMap> = timelines
        .iter()
        .filter_map(|t| {
            let held = t.iter().filter(|(from, _)| *from <= window.start_micros);
            held.map(|(_, p)| p).next_back()
        })
        .collect();
    if agg.func == WindowAggFunc::Count && agg.arg == WindowAggArg::Star {
        return PropertyValue::Int(samples.len() as i64);
    }
    let numbers: Vec<PropertyValue> = samples
        .into_iter()
        .filter_map(read)
        .filter(|v| property_as_f64(v).is_some())
        .collect();
    let sum: f64 = numbers.iter().filter_map(property_as_f64).sum();
    let float = numbers.iter().any(|v| matches!(v, PropertyValue::Float(_)));
    // The first of equal values wins: `Int(1)` and `Float(1.0)` are told apart.
    let pick = |wanted: std::cmp::Ordering| {
        let better = |a: PropertyValue, b: &PropertyValue| match b.total_order(&a) {
            o if o == wanted => b.clone(),
            _ => a,
        };
        let mut rest = numbers.iter();
        let first = rest.next().expect("a number").clone();
        rest.fold(first, better)
    };
    match agg.func {
        WindowAggFunc::Count => PropertyValue::Int(numbers.len() as i64),
        _ if numbers.is_empty() => PropertyValue::Null,
        WindowAggFunc::Sum if float => PropertyValue::Float(sum),
        WindowAggFunc::Sum => PropertyValue::Int(sum as i64),
        WindowAggFunc::Avg => PropertyValue::Float(sum / numbers.len() as f64),
        WindowAggFunc::Min => pick(std::cmp::Ordering::Less),
        WindowAggFunc::Max => pick(std::cmp::Ordering::Greater),
        WindowAggFunc::Changes => unreachable!("handled above"),
    }
}

fn model(fx: &Fixture, spec: &TemporalWindowSpec) -> Vec<Vec<PropertyValue>> {
    let timelines: Vec<_> = fx
        .nodes
        .iter()
        .map(|id| timeline(fx, *id, spec.as_of_system_time))
        .collect();
    generate_windows(
        spec.range_start_micros,
        spec.range_end_micros,
        spec.granularity,
    )
    .expect("windows")
    .iter()
    .map(|w| {
        let columns = spec.aggregates.iter();
        columns.map(|a| model_window(&timelines, w, a)).collect()
    })
    .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn windows_answer_what_a_search_of_every_timeline_answers(
        histories in prop::collection::vec(writes(), 1..6),
        from in -4i64..24,
        offset in -1i64..2,
        length in 1i64..30,
        minutes in 1u32..7,
    ) {
        let fx = fixture(&histories);
        let from = from * MINUTE + offset;
        // Not a multiple of the window size: the last window is cut short.
        let to = from + length * MINUTE - offset;
        for as_of in [crate::core::temporal::time::now(), fx.pin] {
            let spec = spec(from, to, minutes, as_of);
            prop_assert_eq!(answer(&fx, &spec), model(&fx, &spec));
        }
    }
}

/// Versions one microsecond before, on and after a boundary, before the range
/// and at its end.
#[test]
fn a_version_on_a_boundary_belongs_to_the_window_it_starts() {
    let int = |i: i64| Some(PropertyValue::Int(i));
    let history = vec![
        (1, 0, int(1)),
        (6, -1, int(2)),
        (6, 0, int(3)),
        (6, 1, int(4)),
        (10, 0, int(5)),
    ];
    let fx = fixture(&[history]);
    let now = crate::core::temporal::time::now();
    let mut spec = spec(MINUTE, 5 * MINUTE, 1, now);
    let v = || WindowAggArg::Property("v".to_string());
    spec.aggregates
        .retain(|a| a.arg == v() && matches!(a.func, WindowAggFunc::Max | WindowAggFunc::Changes));
    let rows = answer(&fx, &spec);
    // The write at half a minute precedes the range, the one at five ends it.
    let want = [(1, 0), (1, 1), (3, 2), (4, 0)];
    let want: Vec<_> = want
        .iter()
        .map(|&(max, changes)| vec![PropertyValue::Int(max), PropertyValue::Int(changes)])
        .collect();
    assert_eq!(rows, want);
}
