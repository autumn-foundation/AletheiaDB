//! `TemporalJoinIterator`: a batch of matched rows answers exactly what each
//! row answers alone, in row order. A row alone shares no participant history
//! with any other row, so this is the reference for sharing one.

use super::*;
use crate::AletheiaDB;
use crate::api::transaction::WriteRequestOptions;
use crate::core::property::PropertyMapBuilder;
use crate::query::ir::{AlignOutputItem, AlignParticipant};
use crate::query::temporal_join::AlignMode;
use proptest::prelude::*;

struct Rows(std::vec::IntoIter<QueryRow>);

impl ResultIterator for Rows {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.0.next().map(Ok)
    }
}

/// How one entity's valid-time history ends.
#[derive(Debug, Clone, Copy)]
enum End {
    Open,
    Retracted(i64),
    Deleted(i64),
}

/// Valid times of an entity's writes, in write order, and how it ends. A
/// repeated or earlier time is a correction or a backfill.
#[derive(Debug, Clone)]
struct History {
    writes: Vec<i64>,
    end: End,
}

fn history() -> impl Strategy<Value = History> {
    let end = prop_oneof![
        3 => Just(End::Open),
        1 => (1i64..60).prop_map(End::Retracted),
        1 => (1i64..60).prop_map(End::Deleted),
    ];
    (prop::collection::vec(1i64..40, 1..6), end).prop_map(|(writes, end)| History { writes, end })
}

fn at(t: i64) -> WriteRequestOptions {
    WriteRequestOptions::new().with_valid_from(Timestamp::from(t))
}

struct Fixture {
    db: AletheiaDB,
    /// `(source, edge, target)` of every matched row.
    matches: Vec<(NodeId, EdgeId, NodeId)>,
    /// A transaction time in the middle of the updates.
    pin: Timestamp,
}

/// `pairs` index into `histories`; a pair may repeat, or name one node twice.
fn fixture(histories: &[History], pairs: &[(usize, usize)]) -> Fixture {
    let db = AletheiaDB::new().expect("db");
    let level = |v: usize| PropertyMapBuilder::new().insert("v", v as i64).build();
    let nodes: Vec<NodeId> = histories
        .iter()
        .map(|h| {
            db.create_node_with_options("Thing", level(0), at(h.writes[0]))
                .expect("node")
        })
        .collect();
    let matches = pairs
        .iter()
        .map(|&(a, b)| {
            let (a, b) = (nodes[a % nodes.len()], nodes[b % nodes.len()]);
            let none = PropertyMapBuilder::new().build();
            let edge = db
                .create_edge_with_options(a, b, "REL", none, at(5))
                .expect("edge");
            (a, edge, b)
        })
        .collect::<Vec<_>>();
    let mut pin = crate::core::temporal::time::now();
    for (i, (h, id)) in histories.iter().zip(&nodes).enumerate() {
        for (v, t) in h.writes.iter().enumerate().skip(1) {
            // Some backfills are refused; both sides then read the same rest.
            let _ = db.update_node_with_options(*id, level(v), at(*t));
        }
        if i == histories.len() / 2 {
            pin = crate::core::temporal::time::now();
        }
    }
    for (i, (_, edge, _)) in matches.iter().enumerate() {
        if i % 3 == 1 {
            let _ = db.retract_edge(*edge, Timestamp::from(25));
        }
    }
    for (h, id) in histories.iter().zip(&nodes) {
        match h.end {
            End::Open => {}
            End::Retracted(t) => drop(db.retract_node_detach(*id, Timestamp::from(t))),
            End::Deleted(t) => {
                drop(db.delete_node_with_valid_time(*id, Some(Timestamp::from(t))));
            }
        }
    }
    Fixture { db, matches, pin }
}

fn spec(mode: AlignMode, driver_index: usize, as_of: Timestamp) -> TemporalAlignSpec {
    let participant = |var: &str, node_source, edge_gate_path_index| AlignParticipant {
        var: var.to_string(),
        node_source,
        edge_gate_path_index,
    };
    let item = |participant_index, key: Option<&str>, name: &str| AlignOutputItem {
        participant_index,
        key: key.map(str::to_string),
        output_name: name.to_string(),
    };
    TemporalAlignSpec {
        mode,
        driver_index,
        range_start_micros: 1,
        range_end_micros: 50,
        as_of_system_time: as_of,
        participants: vec![
            participant("a", AlignNodeSource::PathIndex(0), None),
            participant("b", AlignNodeSource::PathIndex(2), Some(1)),
        ],
        output_items: vec![
            item(0, None, "a"),
            item(1, None, "b"),
            item(0, Some("v"), "av"),
            item(1, Some("v"), "bv"),
        ],
    }
}

fn align(
    fx: &Fixture,
    spec: &TemporalAlignSpec,
    matches: &[(NodeId, EdgeId, NodeId)],
) -> Vec<Vec<(String, PropertyValue)>> {
    let rows: Vec<QueryRow> = matches
        .iter()
        .map(|&(a, e, b)| {
            QueryRow::with_path(
                EntityResult::NodeId(b),
                vec![EntityId::Node(a), EntityId::Edge(e), EntityId::Node(b)],
            )
        })
        .collect();
    let mut iter = TemporalJoinIterator::new(
        Box::new(Rows(rows.into_iter())),
        spec.clone(),
        Arc::clone(&fx.db.historical),
    );
    std::iter::from_fn(|| iter.next())
        .map(|r| r.expect("row").columns.expect("columns"))
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn a_batch_answers_what_each_row_answers_alone(
        histories in prop::collection::vec(history(), 1..6),
        pairs in prop::collection::vec((0usize..6, 0usize..6), 1..14),
        driver in 0usize..2,
    ) {
        let fx = fixture(&histories, &pairs);
        let now = crate::core::temporal::time::now();
        for mode in [AlignMode::Events, AlignMode::Overlap] {
            for as_of in [now, fx.pin] {
                let spec = spec(mode, driver, as_of);
                let batch = align(&fx, &spec, &fx.matches);
                let alone: Vec<_> = fx
                    .matches
                    .iter()
                    .flat_map(|m| align(&fx, &spec, std::slice::from_ref(m)))
                    .collect();
                prop_assert_eq!(batch, alone);
            }
        }
    }
}

/// One node in both roles of a row, between rows that share it.
#[test]
fn a_node_in_both_roles_of_a_row_keeps_its_history() {
    let open = |writes: &[i64]| History {
        writes: writes.to_vec(),
        end: End::Open,
    };
    let fx = fixture(
        &[open(&[1, 10, 20]), open(&[3, 12])],
        &[(1, 0), (0, 0), (0, 0), (1, 0), (0, 1)],
    );
    let now = crate::core::temporal::time::now();
    let rows = align(&fx, &spec(AlignMode::Events, 0, now), &fx.matches);
    let v = |i: i64| PropertyValue::Int(i);
    let states: Vec<_> = rows.iter().map(|r| (&r[3].1, &r[4].1)).collect();
    // Edges hold from 5 on; edges 1 and 4 close at 25, after every event.
    let null = PropertyValue::Null;
    let looped = [(v(0), null.clone()), (v(1), v(1)), (v(2), v(2))];
    let shared = [(v(0), null.clone()), (v(1), v(1))];
    let last = [(v(0), null), (v(1), v(0)), (v(2), v(1))];
    let want: Vec<_> = [&shared[..], &looped, &looped, &shared, &last]
        .concat()
        .into_iter()
        .collect();
    assert_eq!(states, want.iter().map(|(a, b)| (a, b)).collect::<Vec<_>>());
}
