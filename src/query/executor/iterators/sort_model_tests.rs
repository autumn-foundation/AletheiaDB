//! [`SortIterator`] against an independent model of `ORDER BY`.
//!
//! The model decorates each row with plain Rust values and stable-sorts
//! those, so it shares no code with the iterator: not the key lookup, not the
//! comparator, not the null placement.

use super::*;
use crate::core::graph::{Edge, Node};
use crate::core::id::{EdgeId, VersionId};
use crate::core::property::PropertyMapBuilder;
use proptest::prelude::*;
use std::cmp::Ordering as Cmp;

/// The generated content of one row. `None` = absent.
#[derive(Debug, Clone)]
struct Spec {
    /// The row is an edge (`true`) or a node.
    is_edge: bool,
    age: Option<f64>,
    /// Store a whole `age` as a `Float`, not an `Int`.
    age_as_float: bool,
    name: Option<String>,
    flag: Option<bool>,
    /// A property that holds a string, a boolean or a number.
    mixed: Option<Val>,
    /// A computed column named `total`.
    total: Option<i64>,
    /// The traversed edge: its target and its `since` property.
    hop: Option<(u64, Option<i64>)>,
    score: Option<u8>,
    wallclock: Option<i64>,
}

fn arb_mixed() -> impl Strategy<Value = Val> {
    prop_oneof![
        "[a-c]{0,2}".prop_map(Val::Text),
        any::<bool>().prop_map(Val::Flag),
        (0_i64..12).prop_map(|v| Val::Num(v as f64 / 2.0)),
    ]
}

fn arb_spec() -> impl Strategy<Value = Spec> {
    (
        prop::bool::weighted(0.2),
        prop::option::weighted(0.8, (0_i64..12).prop_map(|v| v as f64 / 2.0)),
        any::<bool>(),
        prop::option::weighted(0.8, "[a-c]{0,2}"),
        prop::option::weighted(0.8, any::<bool>()),
        prop::option::weighted(0.8, arb_mixed()),
        prop::option::weighted(0.5, 0_i64..4),
        prop::option::weighted(0.7, (1_u64..5, prop::option::weighted(0.7, 0_i64..4))),
        prop::option::weighted(0.9, 0_u8..4),
        prop::option::weighted(0.7, 1_i64..5),
    )
        .prop_map(
            |(is_edge, age, age_as_float, name, flag, mixed, total, hop, score, wallclock)| Spec {
                is_edge,
                age,
                age_as_float,
                name,
                flag,
                mixed,
                total,
                hop,
                // `None` scores compare below every present score.
                score,
                wallclock,
            },
        )
}

fn edge(id: u64, target: u64, props: PropertyMap) -> Edge {
    Edge::new(
        EdgeId::new(id).unwrap(),
        GLOBAL_INTERNER.intern("SORT_MODEL_KNOWS").unwrap(),
        NodeId::new(100 + id % 3).unwrap(),
        NodeId::new(target).unwrap(),
        props,
        VersionId::new(id).unwrap(),
    )
}

/// The row a [`Spec`] describes. Its entity id is `i + 1`.
fn row(i: usize, s: &Spec) -> QueryRow {
    let id = i as u64 + 1;
    let mut props = PropertyMapBuilder::new();
    if let Some(age) = s.age {
        props = if age.fract() == 0.0 && !s.age_as_float {
            props.insert("age", age as i64)
        } else {
            props.insert("age", age)
        };
    }
    if let Some(name) = &s.name {
        props = props.insert("name", name.as_str());
    }
    if let Some(flag) = s.flag {
        props = props.insert("flag", flag);
    }
    props = match &s.mixed {
        Some(Val::Text(v)) => props.insert("mixed", v.as_str()),
        Some(Val::Flag(v)) => props.insert("mixed", *v),
        Some(Val::Num(v)) => props.insert("mixed", *v),
        None => props,
    };
    let entity = if s.is_edge {
        EntityResult::Edge(edge(id, id % 4 + 1, props.build()))
    } else {
        EntityResult::Node(Node::new(
            NodeId::new(id).unwrap(),
            GLOBAL_INTERNER.intern("SortModel").unwrap(),
            props.build(),
            VersionId::new(id).unwrap(),
        ))
    };
    let mut row = QueryRow::from_entity(entity);
    row.columns = s
        .total
        .map(|t| vec![("total".to_string(), PropertyValue::Int(t))]);
    row.edge = s.hop.map(|(target, since)| {
        let mut props = PropertyMapBuilder::new();
        if let Some(since) = since {
            props = props.insert("since", since);
        }
        edge(1_000 + id, target, props.build())
    });
    row.score = s.score.map(|v| f32::from(v) / 4.0);
    row.timestamp = s.wallclock.map(Timestamp::from);
    row
}

/// A comparable value of the model. The derived order puts the variants in
/// openCypher's order: strings, booleans, numbers.
#[derive(Debug, Clone, PartialEq, PartialOrd)]
enum Val {
    Text(String),
    Flag(bool),
    Num(f64),
}

/// The keys the model knows, and what each reads.
#[derive(Debug, Clone, Copy)]
enum Key {
    Age,
    Name,
    Flag,
    Mixed,
    Total,
    Missing,
    /// `type`, `target` and `id` of an edge row (edge mode only).
    RowTarget,
    RowId,
    HopSince,
    HopTarget,
    HopType,
    Score,
    Timestamp,
}

impl Key {
    fn sort_key(self) -> SortKey {
        let prop = |k: &str| SortKey::Property(k.to_string());
        let hop = |k: &str| SortKey::EdgeProperty(k.to_string());
        match self {
            Key::Age => prop("age"),
            Key::Name => prop("name"),
            Key::Flag => prop("flag"),
            Key::Mixed => prop("mixed"),
            Key::Total => prop("total"),
            Key::Missing => prop("sort_model_never_interned"),
            Key::RowTarget => prop("target"),
            Key::RowId => prop("id"),
            Key::HopSince => hop("since"),
            Key::HopTarget => hop("target"),
            Key::HopType => hop("type"),
            Key::Score => SortKey::Score,
            Key::Timestamp => SortKey::Timestamp,
        }
    }

    /// The value this key reads on row `i`; `None` sorts as null.
    fn value(self, i: usize, s: &Spec, edge_mode: bool) -> Option<Val> {
        let id = i as u64 + 1;
        // An edge row's own properties count only in edge mode.
        let own = !s.is_edge || edge_mode;
        match self {
            Key::Age => s.age.filter(|_| own).map(Val::Num),
            Key::Name => s.name.clone().filter(|_| own).map(Val::Text),
            Key::Flag => s.flag.filter(|_| own).map(Val::Flag),
            Key::Mixed => s.mixed.clone().filter(|_| own),
            Key::Total => s.total.map(|t| Val::Num(t as f64)),
            Key::Missing => None,
            Key::RowTarget => (s.is_edge && edge_mode).then_some(Val::Num((id % 4 + 1) as f64)),
            Key::RowId => (s.is_edge && edge_mode).then_some(Val::Num(id as f64)),
            Key::HopSince => s.hop?.1.map(|v| Val::Num(v as f64)),
            Key::HopTarget => s.hop.map(|(t, _)| Val::Num(t as f64)),
            Key::HopType => s.hop.map(|_| Val::Text("SORT_MODEL_KNOWS".to_string())),
            Key::Score => s.score.map(|v| Val::Num(f64::from(v))),
            Key::Timestamp => s.wallclock.map(|v| Val::Num(v as f64)),
        }
    }

    /// Ascending order of two values of this key.
    fn ascending(self, a: Option<&Val>, b: Option<&Val>) -> Cmp {
        match (a, b) {
            (Some(a), Some(b)) => a.partial_cmp(b).unwrap(),
            (None, None) => Cmp::Equal,
            // Property nulls order last; a row with no score or timestamp
            // orders first.
            (None, Some(_)) if matches!(self, Key::Score | Key::Timestamp) => Cmp::Less,
            (Some(_), None) if matches!(self, Key::Score | Key::Timestamp) => Cmp::Greater,
            (None, Some(_)) => Cmp::Greater,
            (Some(_), None) => Cmp::Less,
        }
    }
}

fn arb_key() -> impl Strategy<Value = Key> {
    prop::sample::select(vec![
        Key::Age,
        Key::Name,
        Key::Flag,
        Key::Mixed,
        Key::Total,
        Key::Missing,
        Key::RowTarget,
        Key::RowId,
        Key::HopSince,
        Key::HopTarget,
        Key::HopType,
        Key::Score,
        Key::Timestamp,
    ])
}

/// Row numbers in the order the model puts them.
fn model(specs: &[Spec], keys: &[(Key, bool)], edge_mode: bool) -> Vec<usize> {
    let mut rows: Vec<(usize, Vec<Option<Val>>)> = specs
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let values = keys.iter().map(|(k, _)| k.value(i, s, edge_mode));
            (i, values.collect())
        })
        .collect();
    rows.sort_by(|(ai, a), (bi, b)| {
        keys.iter()
            .enumerate()
            .map(|(n, (key, descending))| {
                let ord = key.ascending(a[n].as_ref(), b[n].as_ref());
                if *descending { ord.reverse() } else { ord }
            })
            .find(|ord| ord.is_ne())
            .unwrap_or_else(|| ai.cmp(bi))
    });
    rows.into_iter().map(|(i, _)| i).collect()
}

fn row_number(row: &QueryRow) -> usize {
    let id = match &row.entity {
        EntityResult::Node(n) => n.id.as_u64(),
        EntityResult::Edge(e) => e.id.as_u64(),
        other => panic!("unexpected entity {other:?}"),
    };
    id as usize - 1
}

struct Rows(std::vec::IntoIter<QueryRow>);

impl ResultIterator for Rows {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.0.next().map(Ok)
    }
}

fn sorted(
    specs: &[Spec],
    keys: &[(Key, bool)],
    edge_mode: bool,
    keep: Option<usize>,
) -> Vec<usize> {
    let rows: Vec<QueryRow> = specs.iter().enumerate().map(|(i, s)| row(i, s)).collect();
    let keys = keys.iter().map(|(k, d)| (k.sort_key(), *d)).collect();
    let mut sort = SortIterator::new(Box::new(Rows(rows.into_iter())), keys)
        .order_by_edge_properties(edge_mode);
    if let Some(keep) = keep {
        sort.limit_hint(keep);
    }
    let mut out = Vec::new();
    while let Some(row) = sort.next() {
        out.push(row_number(&row.unwrap()));
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// Every kind of sort key, on node and edge rows, in both edge modes: the
    /// full sort is the model's order, and a top-N sort is its first rows.
    #[test]
    fn sort_matches_the_model(
        specs in prop::collection::vec(arb_spec(), 0..90),
        keys in prop::collection::vec((arb_key(), any::<bool>()), 1..4),
        edge_mode in any::<bool>(),
        keep in 0_usize..100,
    ) {
        let want = model(&specs, &keys, edge_mode);
        prop_assert_eq!(&sorted(&specs, &keys, edge_mode, None), &want);
        let top: Vec<usize> = want.into_iter().take(keep).collect();
        prop_assert_eq!(sorted(&specs, &keys, edge_mode, Some(keep)), top);
    }
}
