use super::*;
use crate::core::id::VersionId;
use crate::core::interning::InternedString;
use crate::core::property::PropertyMapBuilder;

fn test_node(id: u64, name: &str) -> Node {
    let props = PropertyMapBuilder::new().insert("name", name).build();
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    Node::new(
        NodeId::new(id).unwrap(),
        label,
        props,
        VersionId::new(1).unwrap(),
    )
}

fn test_node_with_age(id: u64, name: &str, age: i64) -> Node {
    let props = PropertyMapBuilder::new()
        .insert("name", name)
        .insert("age", age)
        .build();
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    Node::new(
        NodeId::new(id).unwrap(),
        label,
        props,
        VersionId::new(1).unwrap(),
    )
}

fn test_node_with_vector(id: u64, name: &str, embedding: Vec<f32>) -> Node {
    let props = PropertyMapBuilder::new()
        .insert("name", name)
        .insert_vector("embedding", &embedding)
        .build();
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    Node::new(
        NodeId::new(id).unwrap(),
        label,
        props,
        VersionId::new(1).unwrap(),
    )
}

/// Mock iterator for testing
struct MockIterator {
    items: std::vec::IntoIter<Result<QueryRow>>,
}

impl MockIterator {
    fn from_nodes(nodes: Vec<Node>) -> Self {
        let items: Vec<Result<QueryRow>> = nodes
            .into_iter()
            .map(|n| Ok(QueryRow::from_entity(EntityResult::Node(n))))
            .collect();
        MockIterator {
            items: items.into_iter(),
        }
    }

    fn from_results(results: Vec<Result<QueryRow>>) -> Self {
        MockIterator {
            items: results.into_iter(),
        }
    }
}

impl ResultIterator for MockIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.items.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.items.size_hint()
    }
}

// ==================== ResourceGuardIterator (Issue #3368 engine lane) ==

/// An inner iterator that panics if `next()` is ever called. Used to
/// prove the wall-clock check runs BEFORE any pull from the wrapped
/// iterator.
struct PanicIfPulledIterator;

impl ResultIterator for PanicIfPulledIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        panic!("inner iterator must not be pulled once the deadline has passed");
    }
}

fn resource_guard_test_rows(n: usize) -> Vec<Result<QueryRow>> {
    (0..n)
        .map(|i| {
            Ok(QueryRow::from_entity(EntityResult::NodeId(
                NodeId::new(i as u64 + 1).unwrap(),
            )))
        })
        .collect()
}

#[test]
fn resource_guard_unlimited_passes_all_rows_through_unchanged() {
    let inner = Box::new(MockIterator::from_results(resource_guard_test_rows(5)));
    let mut guard = ResourceGuardIterator::new(
        inner,
        crate::query::limits::QueryResourceLimits::unlimited(),
        None,
    );

    let mut count = 0;
    while let Some(row) = guard.next() {
        row.expect("unlimited guard must never error");
        count += 1;
    }
    assert_eq!(count, 5);
}

#[test]
fn resource_guard_past_deadline_short_circuits_without_pulling_inner() {
    let inner = Box::new(PanicIfPulledIterator);
    let limits = crate::query::limits::QueryResourceLimits {
        deadline: Some(std::time::Instant::now() - std::time::Duration::from_millis(10)),
        ..crate::query::limits::QueryResourceLimits::unlimited()
    };
    let mut guard = ResourceGuardIterator::new(inner, limits, None);

    let err = guard
        .next()
        .expect("must yield a result")
        .expect_err("deadline already passed");
    match err {
        crate::core::error::Error::Query(crate::core::error::QueryError::ResourceExhausted {
            dimension,
            retriable,
            ..
        }) => {
            assert_eq!(dimension, "wall_clock_timeout");
            assert!(retriable, "a timeout is safe to retry");
        }
        other => panic!("expected ResourceExhausted, got {other:?}"),
    }
    // Fused: once terminated, subsequent calls return None (and would
    // panic if they touched the inner PanicIfPulledIterator).
    assert!(guard.next().is_none());
}

#[test]
fn resource_guard_row_cap_emits_exactly_the_cap_then_errors() {
    let inner = Box::new(MockIterator::from_results(resource_guard_test_rows(5)));
    let limits = crate::query::limits::QueryResourceLimits {
        max_rows: Some(2),
        ..crate::query::limits::QueryResourceLimits::unlimited()
    };
    let mut guard = ResourceGuardIterator::new(inner, limits, None);

    assert!(guard.next().expect("row 1").is_ok());
    assert!(guard.next().expect("row 2").is_ok());

    let err = guard
        .next()
        .expect("must yield a result")
        .expect_err("row 3 exceeds the cap of 2");
    match err {
        crate::core::error::Error::Query(crate::core::error::QueryError::ResourceExhausted {
            dimension,
            limit,
            consumed,
            retriable,
        }) => {
            assert_eq!(dimension, "result_rows");
            assert_eq!(limit, 2);
            assert_eq!(consumed, 3);
            assert!(!retriable, "a row-cap breach is not retriable");
        }
        other => panic!("expected ResourceExhausted, got {other:?}"),
    }
    // Fused.
    assert!(guard.next().is_none());
}

#[test]
fn resource_guard_memory_cap_terminates_once_budget_exceeded() {
    let inner = Box::new(MockIterator::from_results(resource_guard_test_rows(50)));
    // A tiny budget: the very first row's estimated size already exceeds
    // it (a bare NodeId row is small but non-zero), so the guard must
    // still emit at least the rows that fit before terminating.
    let first_row_bytes = crate::query::limits::estimate_row_bytes(&QueryRow::from_entity(
        EntityResult::NodeId(NodeId::new(1).unwrap()),
    ));
    let limits = crate::query::limits::QueryResourceLimits {
        max_memory_bytes: Some(first_row_bytes * 3),
        ..crate::query::limits::QueryResourceLimits::unlimited()
    };
    let mut guard = ResourceGuardIterator::new(inner, limits, None);

    let mut ok_count = 0;
    loop {
        match guard.next() {
            Some(Ok(_)) => ok_count += 1,
            Some(Err(crate::core::error::Error::Query(
                crate::core::error::QueryError::ResourceExhausted {
                    dimension,
                    retriable,
                    ..
                },
            ))) => {
                assert_eq!(dimension, "memory_bytes");
                assert!(!retriable, "a memory-cap breach is not retriable");
                break;
            }
            Some(Err(other)) => panic!("unexpected error: {other:?}"),
            None => panic!("guard must terminate with an error before exhausting input"),
        }
    }
    // Terminated strictly before all 50 rows were consumed.
    assert!(ok_count < 50);
    // Fused.
    assert!(guard.next().is_none());
}

#[test]
fn resource_guard_records_counters_on_termination() {
    let counters = Arc::new(crate::query::limits::LimitCounters::default());

    let inner = Box::new(MockIterator::from_results(resource_guard_test_rows(3)));
    let limits = crate::query::limits::QueryResourceLimits {
        max_rows: Some(1),
        ..crate::query::limits::QueryResourceLimits::unlimited()
    };
    let mut guard = ResourceGuardIterator::new(inner, limits, Some(counters.clone()));
    assert!(guard.next().expect("row 1").is_ok());
    assert!(guard.next().expect("row 2").is_err());

    let snapshot = counters.snapshot();
    assert_eq!(snapshot.result_rows, 1);
    assert_eq!(snapshot.wall_clock_timeout, 0);
    assert_eq!(snapshot.memory_bytes, 0);
}

// ==================== Edge provenance-accessor tests (Issue #3354a) ====

/// Build an edge whose `current_version` is `version`, plus register that
/// version in `historical` with the given optional provenance bundle.
/// Returns the edge for feeding into a [`FilterIterator`].
fn edge_with_provenance(
    historical: &Arc<RwLock<HistoricalStorage>>,
    edge_id: u64,
    version: u64,
    provenance: Option<Provenance>,
) -> crate::core::graph::Edge {
    use crate::core::temporal::time;
    let label = GLOBAL_INTERNER.intern("KNOWS").unwrap();
    let src = NodeId::new(1).unwrap();
    let tgt = NodeId::new(2).unwrap();
    let props = PropertyMapBuilder::new().build();
    let version_id = VersionId::new(version).unwrap();
    let now = time::now();
    historical
        .write()
        .add_edge_version_with_provenance(
            crate::core::id::EdgeId::new(edge_id).unwrap(),
            version_id,
            now,
            now,
            label,
            src,
            tgt,
            props.clone(),
            false,
            provenance.map(std::sync::Arc::new),
        )
        .unwrap();
    crate::core::graph::Edge::new(
        crate::core::id::EdgeId::new(edge_id).unwrap(),
        label,
        src,
        tgt,
        props,
        version_id,
    )
}

/// Collect the ids of edge rows that survive `predicate` through a
/// `FilterIterator` fed only edge rows (the pass-through / provenance-leaf
/// path exercised by `evaluate_edge_predicate`).
fn filter_edge_ids(
    historical: &Arc<RwLock<HistoricalStorage>>,
    edges: Vec<crate::core::graph::Edge>,
    predicate: Predicate,
) -> Vec<u64> {
    let rows: Vec<Result<QueryRow>> = edges
        .into_iter()
        .map(|e| Ok(QueryRow::from_entity(EntityResult::Edge(e))))
        .collect();
    let input = Box::new(MockIterator::from_results(rows));
    let mut filter = FilterIterator::with_historical(input, predicate, Arc::clone(historical));
    let mut ids = Vec::new();
    while let Some(row) = filter.next() {
        if let EntityResult::Edge(e) = row.unwrap().entity {
            ids.push(e.id.as_u64());
        }
    }
    ids.sort_unstable();
    ids
}

#[test]
fn edge_confidence_accessor_filters_edge_rows() {
    // FIX 5 (Issue #3354a): a provenance accessor on EDGE rows filters by the
    // edge's own write-time provenance. `RETURN e` in AQL projects the
    // traversal node rather than the edge, so this path is covered here at
    // the FilterIterator level where edge rows exist.
    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let attributed = edge_with_provenance(
        &historical,
        1,
        10,
        Some(
            Provenance::builder()
                .source("hr-system")
                .confidence(0.95)
                .build()
                .unwrap(),
        ),
    );
    let unattributed = edge_with_provenance(&historical, 2, 11, None);

    let predicate = Predicate::Provenance(ProvenancePredicate::Accessor {
        field: crate::query::ir::ProvenanceField::Confidence,
        op: crate::query::ir::ProvenanceCmp::Ge,
        operand: crate::query::ir::ProvenanceOperand::Num(0.9),
    });
    let kept = filter_edge_ids(&historical, vec![attributed, unattributed], predicate);
    assert_eq!(kept, vec![1], "only the >=0.9-confidence edge survives");
}

#[test]
fn edge_provenance_is_null_selects_unattributed_edges() {
    // FIX 5 (Issue #3354a): `provenance(e) IS NULL` selects the edge rows
    // with no recorded provenance bundle (mirroring the node semantics).
    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let attributed = edge_with_provenance(
        &historical,
        1,
        10,
        Some(Provenance::builder().source("hr-system").build().unwrap()),
    );
    let unattributed = edge_with_provenance(&historical, 2, 11, None);

    let predicate = Predicate::Provenance(ProvenancePredicate::IsNull { negated: false });
    let kept = filter_edge_ids(&historical, vec![attributed, unattributed], predicate);
    assert_eq!(kept, vec![2], "only the unattributed edge is IS NULL");
}

#[test]
fn edge_non_provenance_leaf_is_pass_through() {
    // FIX 5 (Issue #3354a): in the single-entity pipeline a non-provenance
    // property leaf on an EDGE row is pass-through (evaluates true), so a
    // mixed `AND` filters an edge only on its provenance clause. Here the
    // property leaf `foo = 'x'` (never present on the edge) passes through,
    // and the confidence leaf decides the result.
    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let attributed = edge_with_provenance(
        &historical,
        1,
        10,
        Some(Provenance::builder().confidence(0.95).build().unwrap()),
    );
    let unattributed = edge_with_provenance(&historical, 2, 11, None);

    let predicate = Predicate::And(vec![
        Predicate::eq("foo", "x"),
        Predicate::Provenance(ProvenancePredicate::Accessor {
            field: crate::query::ir::ProvenanceField::Confidence,
            op: crate::query::ir::ProvenanceCmp::Ge,
            operand: crate::query::ir::ProvenanceOperand::Num(0.9),
        }),
    ]);
    let kept = filter_edge_ids(&historical, vec![attributed, unattributed], predicate);
    assert_eq!(
        kept,
        vec![1],
        "non-provenance leaf passes through; only the provenance clause filters edges"
    );
}

// ============ Edge-property WHERE / ORDER BY (Issue #3622) =============

/// Build a bare current-state edge carrying a single integer `since`
/// property. No historical version is registered (edge-property evaluation
/// does not read historical storage), so this is cheap.
fn edge_with_since(edge_id: u64, since: i64) -> crate::core::graph::Edge {
    let label = GLOBAL_INTERNER.intern("KNOWS").unwrap();
    let props = PropertyMapBuilder::new().insert("since", since).build();
    crate::core::graph::Edge::new(
        crate::core::id::EdgeId::new(edge_id).unwrap(),
        label,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        props,
        VersionId::new(edge_id).unwrap(),
    )
}

/// Feed edge rows through a `FilterIterator` in edge-property mode
/// (Issue #3622) and return the surviving edge ids (input order preserved).
fn filter_edge_ids_edge_mode(
    edges: Vec<crate::core::graph::Edge>,
    predicate: Predicate,
) -> Vec<u64> {
    let rows: Vec<Result<QueryRow>> = edges
        .into_iter()
        .map(|e| Ok(QueryRow::from_entity(EntityResult::Edge(e))))
        .collect();
    let input = Box::new(MockIterator::from_results(rows));
    let mut filter = FilterIterator::new(input, predicate).evaluate_edge_properties(true);
    let mut ids = Vec::new();
    while let Some(row) = filter.next() {
        if let EntityResult::Edge(e) = row.unwrap().entity {
            ids.push(e.id.as_u64());
        }
    }
    ids
}

/// Sort edge rows by `keys` in edge-property mode (Issue #3622) and return
/// the resulting edge ids in output order.
fn sort_edge_ids_edge_mode(
    edges: Vec<crate::core::graph::Edge>,
    keys: Vec<(SortKey, bool)>,
) -> Vec<u64> {
    let rows: Vec<Result<QueryRow>> = edges
        .into_iter()
        .map(|e| Ok(QueryRow::from_entity(EntityResult::Edge(e))))
        .collect();
    let input = Box::new(MockIterator::from_results(rows));
    let mut sort = SortIterator::new(input, keys).order_by_edge_properties(true);
    let mut ids = Vec::new();
    while let Some(row) = sort.next() {
        if let EntityResult::Edge(e) = row.unwrap().entity {
            ids.push(e.id.as_u64());
        }
    }
    ids
}

#[test]
fn edge_mode_filter_matches_edge_property_eq() {
    // In edge-property mode a bare `Eq` leaf is evaluated against the edge's
    // own properties: `since = 2021` keeps only edge 2.
    let edges = vec![edge_with_since(1, 2020), edge_with_since(2, 2021)];
    let predicate = Predicate::Eq {
        key: "since".to_string(),
        value: PredicateValue::Int(2021),
    };
    assert_eq!(filter_edge_ids_edge_mode(edges, predicate), vec![2]);
}

#[test]
fn edge_mode_filter_matches_edge_property_range() {
    // A comparison leaf also evaluates: `since > 2020` keeps only edge 2.
    let edges = vec![edge_with_since(1, 2020), edge_with_since(2, 2021)];
    let predicate = Predicate::Gt {
        key: "since".to_string(),
        value: PredicateValue::Int(2020),
    };
    assert_eq!(filter_edge_ids_edge_mode(edges, predicate), vec![2]);
}

#[test]
fn edge_mode_filter_absent_property_excludes_all() {
    // `Eq` on a property no edge carries excludes every edge (absent != any).
    let edges = vec![edge_with_since(1, 2020), edge_with_since(2, 2021)];
    let predicate = Predicate::Eq {
        key: "missing".to_string(),
        value: PredicateValue::Int(1),
    };
    assert_eq!(
        filter_edge_ids_edge_mode(edges, predicate),
        Vec::<u64>::new()
    );
}

#[test]
fn default_mode_filter_passes_edge_property_leaf_through() {
    // Regression guard for the AQL/Cypher contract: WITHOUT edge mode a bare
    // property leaf on an edge row still passes through (mirrors the pinned
    // `edge_non_provenance_leaf_is_pass_through`), so both edges survive.
    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let predicate = Predicate::Eq {
        key: "since".to_string(),
        value: PredicateValue::Int(2021),
    };
    let kept = filter_edge_ids(
        &historical,
        vec![edge_with_since(1, 2020), edge_with_since(2, 2021)],
        predicate,
    );
    assert_eq!(
        kept,
        vec![1, 2],
        "default (non-edge) mode passes property leaves through on edge rows"
    );
}

#[test]
fn edge_mode_sort_orders_by_edge_property_desc() {
    // Edge rows are sorted by their own `since` property, descending.
    let edges = vec![
        edge_with_since(1, 2020),
        edge_with_since(2, 2022),
        edge_with_since(3, 2021),
    ];
    let keys = vec![(SortKey::Property("since".to_string()), true)];
    // 2022 (id 2), 2021 (id 3), 2020 (id 1).
    assert_eq!(sort_edge_ids_edge_mode(edges, keys), vec![2, 3, 1]);
}

#[test]
fn edge_mode_sort_orders_by_edge_property_asc() {
    let edges = vec![
        edge_with_since(1, 2020),
        edge_with_since(2, 2022),
        edge_with_since(3, 2021),
    ];
    let keys = vec![(SortKey::Property("since".to_string()), false)];
    // 2020 (id 1), 2021 (id 3), 2022 (id 2).
    assert_eq!(sort_edge_ids_edge_mode(edges, keys), vec![1, 3, 2]);
}

#[test]
fn edge_mode_sort_absent_property_places_nulls_last_asc() {
    // An edge missing the sort key sorts as null: last for ascending order.
    let edges = vec![
        edge_with_since(1, 2021),
        edge_with_no_props(2),
        edge_with_since(3, 2020),
    ];
    let keys = vec![(SortKey::Property("since".to_string()), false)];
    // 2020 (id 3), 2021 (id 1), then the null-key edge (id 2) last.
    assert_eq!(sort_edge_ids_edge_mode(edges, keys), vec![3, 1, 2]);
}

#[test]
fn default_mode_sort_leaves_edge_property_unsorted() {
    // Regression guard: WITHOUT edge mode a property sort key on edge rows
    // resolves to null for every row, so input order is preserved (stable
    // sort) -- the pre-#3622 node-only behavior.
    let edges = vec![
        edge_with_since(3, 2020),
        edge_with_since(1, 2022),
        edge_with_since(2, 2021),
    ];
    let rows: Vec<Result<QueryRow>> = edges
        .into_iter()
        .map(|e| Ok(QueryRow::from_entity(EntityResult::Edge(e))))
        .collect();
    let input = Box::new(MockIterator::from_results(rows));
    let keys = vec![(SortKey::Property("since".to_string()), true)];
    let mut sort = SortIterator::new(input, keys); // edge_mode defaults false
    let mut ids = Vec::new();
    while let Some(row) = sort.next() {
        if let EntityResult::Edge(e) = row.unwrap().entity {
            ids.push(e.id.as_u64());
        }
    }
    assert_eq!(
        ids,
        vec![3, 1, 2],
        "default mode leaves edge rows in input order (property key is null)"
    );
}

/// A bare current-state edge with no properties (for null-placement tests).
fn edge_with_no_props(edge_id: u64) -> crate::core::graph::Edge {
    let label = GLOBAL_INTERNER.intern("KNOWS").unwrap();
    crate::core::graph::Edge::new(
        crate::core::id::EdgeId::new(edge_id).unwrap(),
        label,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMapBuilder::new().build(),
        VersionId::new(edge_id).unwrap(),
    )
}

/// Build a bare current-state edge with an explicit label, source, and
/// target and no user properties -- for structural-field (`type`/`source`/
/// `target`/`id`) WHERE / ORDER BY tests (Issue #3622 review fix).
fn edge_typed(edge_id: u64, label: &str, source: u64, target: u64) -> crate::core::graph::Edge {
    let label = GLOBAL_INTERNER.intern(label).unwrap();
    crate::core::graph::Edge::new(
        crate::core::id::EdgeId::new(edge_id).unwrap(),
        label,
        NodeId::new(source).unwrap(),
        NodeId::new(target).unwrap(),
        PropertyMapBuilder::new().build(),
        VersionId::new(edge_id).unwrap(),
    )
}

/// Build a bare current-state edge carrying a single STRING property.
fn edge_with_str(edge_id: u64, key: &str, value: &str) -> crate::core::graph::Edge {
    let label = GLOBAL_INTERNER.intern("KNOWS").unwrap();
    let props = PropertyMapBuilder::new().insert(key, value).build();
    crate::core::graph::Edge::new(
        crate::core::id::EdgeId::new(edge_id).unwrap(),
        label,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        props,
        VersionId::new(edge_id).unwrap(),
    )
}

// ---- Reserved STRUCTURAL fields (type/label/source/target/id) -----------
// These live on the Edge struct, NOT in `properties`; edge_mode must resolve
// them there (Issue #3622 review fix) or every predicate/sort key on them is
// silently wrong.

#[test]
fn edge_mode_filter_matches_edge_type() {
    // `WHERE type = 'KNOWS'` resolves the edge's LABEL, not a `type` property
    // (which no edge has). Only the KNOWS edge (id 1) survives.
    let edges = vec![
        edge_typed(1, "KNOWS", 10, 20),
        edge_typed(2, "FOLLOWS", 30, 40),
    ];
    let predicate = Predicate::Eq {
        key: "type".to_string(),
        value: PredicateValue::String("KNOWS".to_string()),
    };
    assert_eq!(filter_edge_ids_edge_mode(edges, predicate), vec![1]);
}

/// An edge row answers a label check with its type, and never has a node id.
#[test]
fn edge_mode_filter_has_label_and_has_node_id() {
    let ids = |predicate| filter_edge_ids_edge_mode(vec![edge_with_since(1, 2020)], predicate);
    assert_eq!(ids(Predicate::HasLabel("KNOWS".into())), [1]);
    assert!(ids(Predicate::HasLabel("LIKES".into())).is_empty());
    assert!(ids(Predicate::HasNodeId(NodeId::new(1).unwrap())).is_empty());
}

#[test]
fn edge_mode_filter_matches_edge_label_alias() {
    // `label` is an accepted alias for the edge type.
    let edges = vec![
        edge_typed(1, "KNOWS", 10, 20),
        edge_typed(2, "FOLLOWS", 30, 40),
    ];
    let predicate = Predicate::Eq {
        key: "label".to_string(),
        value: PredicateValue::String("FOLLOWS".to_string()),
    };
    assert_eq!(filter_edge_ids_edge_mode(edges, predicate), vec![2]);
}

#[test]
fn edge_mode_filter_matches_edge_source_and_target() {
    // `source`/`target` resolve the endpoint NodeIds as integers.
    let edges = vec![
        edge_typed(1, "KNOWS", 10, 20),
        edge_typed(2, "KNOWS", 11, 20),
        edge_typed(3, "KNOWS", 10, 21),
    ];
    let by_source = Predicate::Eq {
        key: "source".to_string(),
        value: PredicateValue::Int(10),
    };
    assert_eq!(
        filter_edge_ids_edge_mode(edges.clone(), by_source),
        vec![1, 3],
        "source = 10 keeps the two edges out of node 10"
    );
    let by_target = Predicate::Eq {
        key: "target".to_string(),
        value: PredicateValue::Int(20),
    };
    assert_eq!(
        filter_edge_ids_edge_mode(edges, by_target),
        vec![1, 2],
        "target = 20 keeps the two edges into node 20"
    );
}

#[test]
fn edge_mode_filter_matches_edge_id() {
    // `id` resolves the edge's own EdgeId.
    let edges = vec![edge_typed(7, "KNOWS", 1, 2), edge_typed(9, "KNOWS", 1, 2)];
    let predicate = Predicate::Eq {
        key: "id".to_string(),
        value: PredicateValue::Int(9),
    };
    assert_eq!(filter_edge_ids_edge_mode(edges, predicate), vec![9]);
}

#[test]
fn edge_mode_filter_source_range() {
    // Comparison operators work on structural integer fields too.
    let edges = vec![
        edge_typed(1, "KNOWS", 5, 2),
        edge_typed(2, "KNOWS", 15, 2),
        edge_typed(3, "KNOWS", 25, 2),
    ];
    let predicate = Predicate::Gt {
        key: "source".to_string(),
        value: PredicateValue::Int(10),
    };
    assert_eq!(filter_edge_ids_edge_mode(edges, predicate), vec![2, 3]);
}

#[test]
fn edge_mode_sort_by_type_source_target() {
    // ORDER BY a structural field sorts by the resolved struct value, not a
    // null key. `type` sorts lexicographically; `source`/`target` numerically.
    let edges = vec![
        edge_typed(1, "KNOWS", 30, 5),
        edge_typed(2, "FOLLOWS", 10, 5),
        edge_typed(3, "LIKES", 20, 5),
    ];
    let by_type = vec![(SortKey::Property("type".to_string()), false)];
    // FOLLOWS < KNOWS < LIKES.
    assert_eq!(
        sort_edge_ids_edge_mode(edges.clone(), by_type),
        vec![2, 1, 3]
    );
    let by_source = vec![(SortKey::Property("source".to_string()), false)];
    // 10 (id 2) < 20 (id 3) < 30 (id 1).
    assert_eq!(sort_edge_ids_edge_mode(edges, by_source), vec![2, 3, 1]);
}

// ---- Recursive combinators (AND / OR / NOT) in edge_mode ----------------

#[test]
fn edge_mode_filter_and_combinator() {
    // `since > 2019 AND since < 2022` keeps only the middle edge (2021).
    let edges = vec![
        edge_with_since(1, 2018),
        edge_with_since(2, 2021),
        edge_with_since(3, 2023),
    ];
    let predicate = Predicate::And(vec![
        Predicate::Gt {
            key: "since".to_string(),
            value: PredicateValue::Int(2019),
        },
        Predicate::Lt {
            key: "since".to_string(),
            value: PredicateValue::Int(2022),
        },
    ]);
    assert_eq!(filter_edge_ids_edge_mode(edges, predicate), vec![2]);
}

#[test]
fn edge_mode_filter_or_combinator() {
    // `since = 2018 OR since = 2023` keeps the two extremes.
    let edges = vec![
        edge_with_since(1, 2018),
        edge_with_since(2, 2021),
        edge_with_since(3, 2023),
    ];
    let predicate = Predicate::Or(vec![
        Predicate::Eq {
            key: "since".to_string(),
            value: PredicateValue::Int(2018),
        },
        Predicate::Eq {
            key: "since".to_string(),
            value: PredicateValue::Int(2023),
        },
    ]);
    assert_eq!(filter_edge_ids_edge_mode(edges, predicate), vec![1, 3]);
}

#[test]
fn edge_mode_filter_not_combinator() {
    // `NOT (since = 2021)` drops only the 2021 edge.
    let edges = vec![
        edge_with_since(1, 2018),
        edge_with_since(2, 2021),
        edge_with_since(3, 2023),
    ];
    let predicate = Predicate::Not(Box::new(Predicate::Eq {
        key: "since".to_string(),
        value: PredicateValue::Int(2021),
    }));
    assert_eq!(filter_edge_ids_edge_mode(edges, predicate), vec![1, 3]);
}

#[test]
fn edge_mode_filter_mixes_structural_and_property() {
    // A combinator mixing a structural field and a user property.
    let mut e1 = edge_typed(1, "KNOWS", 10, 2);
    e1.properties = PropertyMapBuilder::new().insert("since", 2020).build();
    let mut e2 = edge_typed(2, "FOLLOWS", 10, 2);
    e2.properties = PropertyMapBuilder::new().insert("since", 2020).build();
    let predicate = Predicate::And(vec![
        Predicate::Eq {
            key: "type".to_string(),
            value: PredicateValue::String("KNOWS".to_string()),
        },
        Predicate::Eq {
            key: "since".to_string(),
            value: PredicateValue::Int(2020),
        },
    ]);
    assert_eq!(filter_edge_ids_edge_mode(vec![e1, e2], predicate), vec![1]);
}

// ---- String edge properties: equality, LIKE family, ordering ------------

#[test]
fn edge_mode_filter_string_equality() {
    let edges = vec![
        edge_with_str(1, "role", "admin"),
        edge_with_str(2, "role", "member"),
    ];
    let predicate = Predicate::Eq {
        key: "role".to_string(),
        value: PredicateValue::String("member".to_string()),
    };
    assert_eq!(filter_edge_ids_edge_mode(edges, predicate), vec![2]);
}

#[test]
fn edge_mode_filter_string_like_family() {
    let edges = vec![
        edge_with_str(1, "role", "administrator"),
        edge_with_str(2, "role", "moderator"),
        edge_with_str(3, "role", "member"),
    ];
    let contains = Predicate::Contains {
        key: "role".to_string(),
        substring: "era".to_string(),
    };
    assert_eq!(
        filter_edge_ids_edge_mode(edges.clone(), contains),
        vec![2],
        "only 'moderator' contains 'era'"
    );
    let starts = Predicate::StartsWith {
        key: "role".to_string(),
        prefix: "m".to_string(),
    };
    assert_eq!(
        filter_edge_ids_edge_mode(edges.clone(), starts),
        vec![2, 3],
        "'moderator' and 'member' start with 'm'"
    );
    let ends = Predicate::EndsWith {
        key: "role".to_string(),
        suffix: "ator".to_string(),
    };
    assert_eq!(
        filter_edge_ids_edge_mode(edges, ends),
        vec![1, 2],
        "'administrator' and 'moderator' end with 'ator'"
    );
}

#[test]
fn edge_mode_sort_string_lexicographic() {
    let edges = vec![
        edge_with_str(1, "role", "member"),
        edge_with_str(2, "role", "admin"),
        edge_with_str(3, "role", "owner"),
    ];
    let keys = vec![(SortKey::Property("role".to_string()), false)];
    // admin (2) < member (1) < owner (3).
    assert_eq!(sort_edge_ids_edge_mode(edges, keys), vec![2, 1, 3]);
}

// ---- Null placement (DESC) ---------------------------------------------

#[test]
fn edge_mode_sort_absent_property_places_nulls_first_desc() {
    // DESC: a missing sort key (null) orders FIRST (complements the ASC
    // nulls-last case).
    let edges = vec![
        edge_with_since(1, 2021),
        edge_with_no_props(2),
        edge_with_since(3, 2020),
    ];
    let keys = vec![(SortKey::Property("since".to_string()), true)];
    // null edge (id 2) first, then 2021 (id 1), then 2020 (id 3).
    assert_eq!(sort_edge_ids_edge_mode(edges, keys), vec![2, 1, 3]);
}

// ---- Multi-key ORDER BY + tie stability ---------------------------------

#[test]
fn edge_mode_sort_multi_key_with_tie_stability() {
    // Order by `since` ASC, then `id`... but `id` here is a genuine property
    // to keep the test independent of structural resolution; ties on `since`
    // retain input order (stable sort).
    let mk = |edge_id: u64, since: i64| {
        let label = GLOBAL_INTERNER.intern("KNOWS").unwrap();
        let props = PropertyMapBuilder::new()
            .insert("since", since)
            .insert("rank", (edge_id as i64) % 2) // 1,0,1,0 -> secondary key
            .build();
        crate::core::graph::Edge::new(
            crate::core::id::EdgeId::new(edge_id).unwrap(),
            label,
            NodeId::new(1).unwrap(),
            NodeId::new(2).unwrap(),
            props,
            VersionId::new(edge_id).unwrap(),
        )
    };
    // Two edges share since=2020; primary sorts them together, secondary
    // `rank` ASC orders rank 0 before rank 1.
    let edges = vec![mk(1, 2020), mk(2, 2020), mk(3, 2019)];
    let keys = vec![
        (SortKey::Property("since".to_string()), false),
        (SortKey::Property("rank".to_string()), false),
    ];
    // since: 2019 (id3) first; then the 2020 pair ordered by rank: id2(rank0),id1(rank1).
    assert_eq!(sort_edge_ids_edge_mode(edges, keys), vec![3, 2, 1]);
}

#[test]
fn edge_mode_sort_ties_retain_input_order() {
    // All equal keys -> stable sort preserves input order.
    let edges = vec![
        edge_with_since(5, 2020),
        edge_with_since(3, 2020),
        edge_with_since(8, 2020),
    ];
    let keys = vec![(SortKey::Property("since".to_string()), false)];
    assert_eq!(sort_edge_ids_edge_mode(edges, keys), vec![5, 3, 8]);
}

// ---- Operator coverage: Ne / Gte / Lte / Lt / Exists --------------------

#[test]
fn edge_mode_filter_ne_gte_lte_lt() {
    let edges = vec![
        edge_with_since(1, 2019),
        edge_with_since(2, 2020),
        edge_with_since(3, 2021),
    ];
    let ne = Predicate::Ne {
        key: "since".to_string(),
        value: PredicateValue::Int(2020),
    };
    assert_eq!(filter_edge_ids_edge_mode(edges.clone(), ne), vec![1, 3]);
    let gte = Predicate::Gte {
        key: "since".to_string(),
        value: PredicateValue::Int(2020),
    };
    assert_eq!(filter_edge_ids_edge_mode(edges.clone(), gte), vec![2, 3]);
    let lte = Predicate::Lte {
        key: "since".to_string(),
        value: PredicateValue::Int(2020),
    };
    assert_eq!(filter_edge_ids_edge_mode(edges.clone(), lte), vec![1, 2]);
    let lt = Predicate::Lt {
        key: "since".to_string(),
        value: PredicateValue::Int(2020),
    };
    assert_eq!(filter_edge_ids_edge_mode(edges, lt), vec![1]);
}

#[test]
fn edge_mode_filter_exists() {
    let edges = vec![edge_with_since(1, 2020), edge_with_no_props(2)];
    let predicate = Predicate::Exists("since".to_string());
    assert_eq!(
        filter_edge_ids_edge_mode(edges, predicate),
        vec![1],
        "only the edge carrying `since` exists"
    );
}

#[test]
fn edge_mode_filter_ne_on_missing_property_excludes_row() {
    // openCypher three-valued logic: `Ne` on an ABSENT edge property is null,
    // so the row is dropped, and `NOT` of that null is still null.
    let edges = vec![edge_with_since(1, 2020), edge_with_no_props(2)];
    let ne = Predicate::Ne {
        key: "since".to_string(),
        value: PredicateValue::Int(1999),
    };
    assert_eq!(
        filter_edge_ids_edge_mode(edges.clone(), ne),
        vec![1],
        "Ne on an absent property is null"
    );
    let not_eq = Predicate::Not(Box::new(Predicate::Eq {
        key: "since".to_string(),
        value: PredicateValue::Int(1999),
    }));
    assert_eq!(filter_edge_ids_edge_mode(edges, not_eq), vec![1]);
}

// ---- Empty edge stream through edge_mode Filter and Sort ----------------

#[test]
fn edge_mode_filter_empty_stream_is_empty() {
    let predicate = Predicate::Eq {
        key: "since".to_string(),
        value: PredicateValue::Int(2020),
    };
    assert_eq!(
        filter_edge_ids_edge_mode(Vec::new(), predicate),
        Vec::<u64>::new()
    );
}

#[test]
fn edge_mode_sort_empty_stream_is_empty() {
    let keys = vec![(SortKey::Property("since".to_string()), false)];
    assert_eq!(sort_edge_ids_edge_mode(Vec::new(), keys), Vec::<u64>::new());
}

// ==================== EmptyIterator Tests ====================

#[test]
fn test_empty_iterator() {
    let mut iter = EmptyIterator;
    assert!(iter.next().is_none());
    assert_eq!(iter.size_hint(), (0, Some(0)));
}

#[test]
fn test_empty_iterator_multiple_calls() {
    let mut iter = EmptyIterator;
    assert!(iter.next().is_none());
    assert!(iter.next().is_none());
    assert!(iter.next().is_none());
}

// ==================== FilterIterator Predicate Tests ====================

#[test]
fn test_filter_predicate_eq() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::eq("name", "Alice");

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_eq_false() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::eq("name", "Bob");

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_eq_missing_property() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::eq("missing", "value");

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_ne() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::ne("name", "Bob");

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_ne_same_value() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::ne("name", "Alice");

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_ne_missing_property() {
    let node = test_node(1, "Alice");
    // A missing property is null: `<>` and `NOT =` on it are null, not true.
    let ne = FilterIterator::new(Box::new(EmptyIterator), Predicate::ne("missing", "value"));
    assert!(!ne.evaluate(&node, None));
    let not_eq = FilterIterator::new(
        Box::new(EmptyIterator),
        Predicate::Not(Box::new(Predicate::eq("missing", "value"))),
    );
    assert!(!not_eq.evaluate(&node, None));
}

#[test]
fn test_filter_kleene_connectives() {
    let node = test_node(1, "Alice");
    let unknown = || Predicate::eq("missing", "value");
    let eval = |p: Predicate| FilterIterator::new(Box::new(EmptyIterator), p).evaluate(&node, None);
    // true OR null = true; false AND null = false, so NOT of it is true.
    assert!(eval(Predicate::Or(vec![unknown(), Predicate::True])));
    assert!(eval(Predicate::Not(Box::new(Predicate::And(vec![
        unknown(),
        Predicate::False
    ])))));
    // true AND null = null; NOT null = null.
    assert!(!eval(Predicate::Not(Box::new(Predicate::And(vec![
        unknown(),
        Predicate::True
    ])))));
    // Range and string ops on incomparable values are null.
    assert!(!eval(Predicate::Not(Box::new(Predicate::gt("name", 1i64)))));
    assert!(!eval(Predicate::Not(Box::new(Predicate::Contains {
        key: "missing".to_string(),
        substring: "x".to_string(),
    }))));
    // IN with a null element: no match gives null, a match gives true.
    let in_with_null = |v: &str| Predicate::In {
        key: "name".to_string(),
        values: vec![PredicateValue::String(v.to_string()), PredicateValue::Null],
    };
    assert!(eval(in_with_null("Alice")));
    assert!(!eval(Predicate::Not(Box::new(in_with_null("Bob")))));
    // IS NULL / IS NOT NULL markers on a stored null stay two-valued.
    assert!(eval(Predicate::Ne {
        key: "missing".to_string(),
        value: PredicateValue::Null,
    }));
}

#[test]
fn test_filter_predicate_gt() {
    let node = test_node_with_age(1, "Alice", 30);
    let predicate = Predicate::gt("age", 18i64);

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_gt_equal_value() {
    let node = test_node_with_age(1, "Alice", 18);
    let predicate = Predicate::gt("age", 18i64);

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_gt_less_value() {
    let node = test_node_with_age(1, "Alice", 15);
    let predicate = Predicate::gt("age", 18i64);

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_lt() {
    let node = test_node_with_age(1, "Alice", 15);
    let predicate = Predicate::lt("age", 18i64);

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_lt_equal_value() {
    let node = test_node_with_age(1, "Alice", 18);
    let predicate = Predicate::lt("age", 18i64);

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_gte() {
    let node = test_node_with_age(1, "Alice", 18);
    let predicate = Predicate::Gte {
        key: "age".to_string(),
        value: PredicateValue::Int(18),
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_gte_greater() {
    let node = test_node_with_age(1, "Alice", 20);
    let predicate = Predicate::Gte {
        key: "age".to_string(),
        value: PredicateValue::Int(18),
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_gte_less() {
    let node = test_node_with_age(1, "Alice", 15);
    let predicate = Predicate::Gte {
        key: "age".to_string(),
        value: PredicateValue::Int(18),
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_lte() {
    let node = test_node_with_age(1, "Alice", 18);
    let predicate = Predicate::Lte {
        key: "age".to_string(),
        value: PredicateValue::Int(18),
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_lte_less() {
    let node = test_node_with_age(1, "Alice", 15);
    let predicate = Predicate::Lte {
        key: "age".to_string(),
        value: PredicateValue::Int(18),
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_lte_greater() {
    let node = test_node_with_age(1, "Alice", 20);
    let predicate = Predicate::Lte {
        key: "age".to_string(),
        value: PredicateValue::Int(18),
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_exists() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::exists("name");

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_exists_missing() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::exists("missing");

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_not_exists() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::NotExists("missing".to_string());

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_not_exists_present() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::NotExists("name".to_string());

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_contains() {
    let node = test_node(1, "Alice Johnson");
    let predicate = Predicate::contains("name", "John");

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_contains_not_found() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::contains("name", "Bob");

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_starts_with() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::StartsWith {
        key: "name".to_string(),
        prefix: "Ali".to_string(),
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_starts_with_not_match() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::StartsWith {
        key: "name".to_string(),
        prefix: "Bob".to_string(),
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_ends_with() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::EndsWith {
        key: "name".to_string(),
        suffix: "ice".to_string(),
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_ends_with_not_match() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::EndsWith {
        key: "name".to_string(),
        suffix: "Bob".to_string(),
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_in() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::In {
        key: "name".to_string(),
        values: vec![
            PredicateValue::String("Alice".to_string()),
            PredicateValue::String("Bob".to_string()),
            PredicateValue::String("Charlie".to_string()),
        ],
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_in_not_found() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::In {
        key: "name".to_string(),
        values: vec![
            PredicateValue::String("Bob".to_string()),
            PredicateValue::String("Charlie".to_string()),
        ],
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_and() {
    let props = PropertyMapBuilder::new()
        .insert("name", "Alice")
        .insert("age", 30i64)
        .build();

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        props,
        VersionId::new(1).unwrap(),
    );

    let predicate = Predicate::eq("name", "Alice").and(Predicate::gt("age", 18i64));

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_and_one_false() {
    let node = test_node_with_age(1, "Alice", 15);
    let predicate = Predicate::eq("name", "Alice").and(Predicate::gt("age", 18i64));

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_or() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::eq("name", "Alice").or(Predicate::eq("name", "Bob"));

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_or_second_true() {
    let node = test_node(1, "Bob");
    let predicate = Predicate::eq("name", "Alice").or(Predicate::eq("name", "Bob"));

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_or_both_false() {
    let node = test_node(1, "Charlie");
    let predicate = Predicate::eq("name", "Alice").or(Predicate::eq("name", "Bob"));

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_not() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::Not(Box::new(Predicate::eq("name", "Bob")));

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_not_negates_true() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::Not(Box::new(Predicate::eq("name", "Alice")));

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_true() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::True;

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_false() {
    let node = test_node(1, "Alice");
    let predicate = Predicate::False;

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_float_comparison() {
    let props = PropertyMapBuilder::new().insert("score", 3.5f64).build();
    let label = GLOBAL_INTERNER.intern("Score").unwrap();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        props,
        VersionId::new(1).unwrap(),
    );

    let predicate = Predicate::gt("score", 3.0f64);
    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));

    let predicate = Predicate::lt("score", 4.0f64);
    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_predicate_bool_comparison() {
    let props = PropertyMapBuilder::new().insert("active", true).build();
    let label = GLOBAL_INTERNER.intern("Status").unwrap();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        props,
        VersionId::new(1).unwrap(),
    );

    let predicate = Predicate::eq("active", true);
    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));

    let predicate = Predicate::eq("active", false);
    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

// ==================== FilterIterator Integration Tests ====================

#[test]
fn test_filter_iterator_passes_matching_nodes() {
    let nodes = vec![
        test_node_with_age(1, "Alice", 30),
        test_node_with_age(2, "Bob", 25),
        test_node_with_age(3, "Charlie", 35),
    ];

    let input = MockIterator::from_nodes(nodes);
    let predicate = Predicate::gt("age", 28i64);
    let mut filter = FilterIterator::new(Box::new(input), predicate);

    let mut results = Vec::new();
    while let Some(Ok(row)) = filter.next() {
        results.push(row);
    }

    assert_eq!(results.len(), 2);
    assert_eq!(results[0].entity.node_id(), Some(NodeId::new(1).unwrap())); // Alice (30)
    assert_eq!(results[1].entity.node_id(), Some(NodeId::new(3).unwrap())); // Charlie (35)
}

#[test]
fn test_filter_iterator_no_matches() {
    let nodes = vec![
        test_node_with_age(1, "Alice", 20),
        test_node_with_age(2, "Bob", 25),
    ];

    let input = MockIterator::from_nodes(nodes);
    let predicate = Predicate::gt("age", 100i64);
    let mut filter = FilterIterator::new(Box::new(input), predicate);

    assert!(filter.next().is_none());
}

#[test]
fn test_filter_iterator_propagates_errors() {
    let results = vec![
        Ok(QueryRow::from_entity(EntityResult::Node(test_node(
            1, "Alice",
        )))),
        Err(crate::core::error::Error::other("test error")),
    ];

    let input = MockIterator::from_results(results);
    let predicate = Predicate::True;
    let mut filter = FilterIterator::new(Box::new(input), predicate);

    // First result succeeds
    assert!(filter.next().unwrap().is_ok());
    // Second result is error
    assert!(filter.next().unwrap().is_err());
}

// ==================== LimitIterator Tests ====================

#[test]
fn test_limit_iterator() {
    let test_label = GLOBAL_INTERNER.intern("Test").unwrap();

    struct CountingIterator {
        count: usize,
        max: usize,
        label: InternedString,
    }

    impl ResultIterator for CountingIterator {
        fn next(&mut self) -> Option<Result<QueryRow>> {
            if self.count < self.max {
                self.count += 1;
                let node = Node::new(
                    NodeId::new(self.count as u64).unwrap(),
                    self.label,
                    PropertyMapBuilder::new().build(),
                    VersionId::new(1).unwrap(),
                );
                Some(Ok(QueryRow::from_entity(EntityResult::Node(node))))
            } else {
                None
            }
        }
    }

    let input = Box::new(CountingIterator {
        count: 0,
        max: 10,
        label: test_label,
    });
    let mut limit = LimitIterator::new(input, 2, 3);

    // Should skip 2, return 3
    let mut results = Vec::new();
    while let Some(Ok(row)) = limit.next() {
        results.push(row);
    }

    assert_eq!(results.len(), 3);
    // First result should be node 3 (after skipping 2)
    assert_eq!(results[0].entity.node_id(), Some(NodeId::new(3).unwrap()));
}

#[test]
fn test_limit_iterator_no_offset() {
    let nodes = vec![
        test_node(1, "Alice"),
        test_node(2, "Bob"),
        test_node(3, "Charlie"),
        test_node(4, "Dave"),
    ];

    let input = MockIterator::from_nodes(nodes);
    let mut limit = LimitIterator::new(Box::new(input), 0, 2);

    let mut results = Vec::new();
    while let Some(Ok(row)) = limit.next() {
        results.push(row);
    }

    assert_eq!(results.len(), 2);
    assert_eq!(results[0].entity.node_id(), Some(NodeId::new(1).unwrap()));
    assert_eq!(results[1].entity.node_id(), Some(NodeId::new(2).unwrap()));
}

#[test]
fn test_limit_iterator_offset_exceeds_input() {
    let nodes = vec![test_node(1, "Alice"), test_node(2, "Bob")];

    let input = MockIterator::from_nodes(nodes);
    let mut limit = LimitIterator::new(Box::new(input), 5, 10);

    // Offset exceeds input, should return nothing
    assert!(limit.next().is_none());
}

#[test]
fn test_limit_iterator_count_zero() {
    let nodes = vec![test_node(1, "Alice"), test_node(2, "Bob")];

    let input = MockIterator::from_nodes(nodes);
    let mut limit = LimitIterator::new(Box::new(input), 0, 0);

    // Count is 0, should return nothing
    assert!(limit.next().is_none());
}

#[test]
fn test_limit_iterator_count_exceeds_remaining() {
    let nodes = vec![test_node(1, "Alice"), test_node(2, "Bob")];

    let input = MockIterator::from_nodes(nodes);
    let mut limit = LimitIterator::new(Box::new(input), 1, 10);

    let mut results = Vec::new();
    while let Some(Ok(row)) = limit.next() {
        results.push(row);
    }

    // Skipped 1, only 1 remaining
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].entity.node_id(), Some(NodeId::new(2).unwrap()));
}

#[test]
fn test_limit_iterator_propagates_errors_during_skip() {
    let results = vec![
        Err(crate::core::error::Error::other("test error")),
        Ok(QueryRow::from_entity(EntityResult::Node(test_node(
            1, "Alice",
        )))),
    ];

    let input = MockIterator::from_results(results);
    let mut limit = LimitIterator::new(Box::new(input), 1, 5);

    // Should get error during skip phase
    let result = limit.next();
    assert!(result.is_some());
    assert!(result.unwrap().is_err());
}

#[test]
fn test_limit_iterator_size_hint() {
    let nodes = vec![
        test_node(1, "Alice"),
        test_node(2, "Bob"),
        test_node(3, "Charlie"),
    ];

    let input = MockIterator::from_nodes(nodes);
    let limit = LimitIterator::new(Box::new(input), 0, 2);

    // Size hint should respect the limit
    let (lower, upper) = limit.size_hint();
    assert!(lower <= 2);
    assert!(upper.map(|u| u <= 2).unwrap_or(true));
}

// ==================== VectorRerankIterator Tests ====================

#[test]
fn test_vector_rerank_no_vector_index_error() {
    let nodes = vec![test_node_with_vector(1, "Alice", vec![1.0, 0.0, 0.0, 0.0])];

    // Create CurrentStorage without vector index
    let current = Arc::new(CurrentStorage::new());

    let input = MockIterator::from_nodes(nodes);
    let query = Arc::from(vec![1.0f32, 0.0, 0.0, 0.0]);

    let mut rerank = VectorRerankIterator::new(Box::new(input), query, 10, current, None);

    // Should return error because no vector index is configured
    let result = rerank.next();
    assert!(result.is_some());
    assert!(result.unwrap().is_err());
}

#[test]
fn test_vector_rerank_size_hint_before_init() {
    let nodes = vec![test_node_with_vector(1, "Alice", vec![1.0, 0.0, 0.0, 0.0])];

    let current = Arc::new(CurrentStorage::new());
    let input = MockIterator::from_nodes(nodes);
    let query = Arc::from(vec![1.0f32, 0.0, 0.0, 0.0]);

    let rerank = VectorRerankIterator::new(Box::new(input), query, 5, current, None);

    // Before initialization, size_hint upper bound is k
    let (lower, upper) = rerank.size_hint();
    assert_eq!(lower, 0);
    assert_eq!(upper, Some(5));
}

// ==================== ProjectIterator Tests ====================

#[test]
fn test_project_iterator_filters_properties() {
    let props = PropertyMapBuilder::new()
        .insert("name", "Alice")
        .insert("age", 30)
        .insert("city", "Paris")
        .build();
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        props,
        VersionId::new(1).unwrap(),
    );

    let input = MockIterator::from_nodes(vec![node]);
    let mut project = ProjectIterator::new(
        Box::new(input),
        vec!["name".to_string(), "city".to_string()],
    );

    let row = project.next().unwrap().unwrap();
    let projected_node = row.entity.as_node().unwrap();

    assert_eq!(
        projected_node
            .properties
            .get("name")
            .unwrap()
            .as_str()
            .unwrap(),
        "Alice"
    );
    assert_eq!(
        projected_node
            .properties
            .get("city")
            .unwrap()
            .as_str()
            .unwrap(),
        "Paris"
    );
    assert!(projected_node.properties.get("age").is_none());
}

#[test]
fn test_project_iterator_missing_property() {
    let node = test_node(1, "Alice"); // Only has "name"
    let input = MockIterator::from_nodes(vec![node]);
    let mut project =
        ProjectIterator::new(Box::new(input), vec!["name".to_string(), "age".to_string()]);

    let row = project.next().unwrap().unwrap();
    let projected_node = row.entity.as_node().unwrap();

    assert_eq!(
        projected_node
            .properties
            .get("name")
            .unwrap()
            .as_str()
            .unwrap(),
        "Alice"
    );
    assert!(projected_node.properties.get("age").is_none());
}

#[test]
fn test_project_iterator_non_node_pass_through() {
    // Projecting on non-node entities (like EdgeId) should be a no-op currently
    // as the implementation only checks for Node
    let row = QueryRow::from_entity(EntityResult::NodeId(NodeId::new(1).unwrap()));
    let input = MockIterator::from_results(vec![Ok(row)]);

    let mut project = ProjectIterator::new(Box::new(input), vec!["name".to_string()]);

    let result = project.next().unwrap().unwrap();
    assert!(matches!(result.entity, EntityResult::NodeId(_)));
}

// ==================== MockIterator Tests ====================

#[test]
fn test_project_iterator_error_passthrough() {
    // ProjectIterator should pass through errors from the underlying iterator
    let err_row = Err(crate::core::error::Error::Storage(
        crate::core::error::StorageError::CorruptedData("test".to_string()),
    ));
    let mock_iter = MockIterator::from_results(vec![err_row]);

    let mut project_iter = ProjectIterator::new(Box::new(mock_iter), vec!["deep".to_string()]);

    let res = project_iter.next().unwrap();
    assert!(res.is_err());
}

#[test]
fn test_project_iterator_handles_recursion_error_gracefully() {
    // Create a property value that fails serialized_size()
    let mut deep_val = PropertyValue::Int(1);
    for _ in 0..101 {
        deep_val = PropertyValue::Array(std::sync::Arc::new(vec![deep_val.clone()]));
    }

    // We can create a Node by bypassing try_insert. Since PropertyMap uses Arc<HashMap...>, let's just make one.
    let mut map = std::collections::HashMap::new();
    let key = crate::core::interning::GLOBAL_INTERNER
        .intern("deep")
        .unwrap();
    map.insert(key, deep_val);

    let props = crate::core::PropertyMap {
        inner: std::sync::Arc::new(map.into_iter().collect()),
        cached_size: 100, // Lie about size to avoid computing it
    };

    let node = Node::new(
        NodeId::new(1).unwrap(),
        crate::core::interning::GLOBAL_INTERNER
            .intern("Test")
            .unwrap(),
        props,
        crate::core::id::VersionId::new(1).unwrap(),
    );

    let row = QueryRow::from_entity(EntityResult::Node(node));
    let mock_iter = MockIterator::from_results(vec![Ok(row)]);
    let mut project_iter = ProjectIterator::new(Box::new(mock_iter), vec!["deep".to_string()]);

    let res = project_iter.next().unwrap();
    assert!(
        res.is_err(),
        "ProjectIterator should gracefully handle property insertion errors"
    );
}

#[test]
fn test_mock_iterator_from_nodes() {
    let nodes = vec![test_node(1, "Alice"), test_node(2, "Bob")];

    let mut iter = MockIterator::from_nodes(nodes);

    let row1 = iter.next().unwrap().unwrap();
    assert_eq!(row1.entity.node_id(), Some(NodeId::new(1).unwrap()));

    let row2 = iter.next().unwrap().unwrap();
    assert_eq!(row2.entity.node_id(), Some(NodeId::new(2).unwrap()));

    assert!(iter.next().is_none());
}

#[test]
fn test_mock_iterator_size_hint() {
    let nodes = vec![test_node(1, "Alice"), test_node(2, "Bob")];

    let iter = MockIterator::from_nodes(nodes);

    let (lower, upper) = iter.size_hint();
    assert_eq!(lower, 2);
    assert_eq!(upper, Some(2));
}

// ==================== Type comparison edge cases ====================

#[test]
fn test_filter_type_mismatch_returns_false() {
    // String property compared to Int predicate
    let node = test_node(1, "Alice"); // name is String
    let predicate = Predicate::gt("name", 10i64); // Comparing String to Int

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None)); // Type mismatch returns false
}

#[test]
fn test_filter_contains_on_non_string_returns_false() {
    let node = test_node_with_age(1, "Alice", 30);
    let predicate = Predicate::contains("age", "30"); // age is Int, not String

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_starts_with_on_non_string_returns_false() {
    let node = test_node_with_age(1, "Alice", 30);
    let predicate = Predicate::StartsWith {
        key: "age".to_string(),
        prefix: "3".to_string(),
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

#[test]
fn test_filter_ends_with_on_non_string_returns_false() {
    let node = test_node_with_age(1, "Alice", 30);
    let predicate = Predicate::EndsWith {
        key: "age".to_string(),
        suffix: "0".to_string(),
    };

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

// ==================== Null handling ====================

#[test]
fn test_filter_null_equality() {
    let props = PropertyMapBuilder::new()
        .insert("name", "Alice")
        .insert("optional", PropertyValue::Null)
        .build();
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        props,
        VersionId::new(1).unwrap(),
    );

    // Null == Null should be true
    let predicate = Predicate::Eq {
        key: "optional".to_string(),
        value: PredicateValue::Null,
    };
    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

// ==================== Complex nested predicates ====================

#[test]
fn test_filter_deeply_nested_predicate() {
    let node = test_node_with_age(1, "Alice", 30);

    // (name == "Alice" AND age > 20) OR (name == "Bob")
    let predicate = Predicate::Or(vec![
        Predicate::And(vec![
            Predicate::eq("name", "Alice"),
            Predicate::gt("age", 20i64),
        ]),
        Predicate::eq("name", "Bob"),
    ]);

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_empty_and_is_true() {
    let node = test_node(1, "Alice");
    // Empty AND is vacuously true
    let predicate = Predicate::And(vec![]);

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(filter.evaluate(&node, None));
}

#[test]
fn test_filter_empty_or_is_false() {
    let node = test_node(1, "Alice");
    // Empty OR is vacuously false
    let predicate = Predicate::Or(vec![]);

    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert!(!filter.evaluate(&node, None));
}

// ==================== NodeLookupIterator Tests ====================

#[test]
fn test_node_lookup_iterator_success() {
    let current = Arc::new(CurrentStorage::new());

    // Create test nodes
    let node1 = current
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Alice").build(),
        )
        .unwrap();
    let node2 = current
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Bob").build(),
        )
        .unwrap();

    let node_ids = vec![node1, node2];
    let mut iter = NodeLookupIterator::new(node_ids, current);

    // Should get both nodes
    let row1 = iter.next().unwrap().unwrap();
    assert_eq!(row1.entity.node_id(), Some(node1));

    let row2 = iter.next().unwrap().unwrap();
    assert_eq!(row2.entity.node_id(), Some(node2));

    assert!(iter.next().is_none());
}

#[test]
fn test_node_lookup_iterator_missing_node() {
    let current = Arc::new(CurrentStorage::new());

    // Don't add the node
    let node_ids = vec![NodeId::new(999).unwrap()];
    let mut iter = NodeLookupIterator::new(node_ids, current);

    // Should return error for missing node
    let result = iter.next().unwrap();
    assert!(result.is_err());
}

#[test]
fn test_node_lookup_iterator_size_hint() {
    let current = Arc::new(CurrentStorage::new());
    let node_ids = vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()];
    let iter = NodeLookupIterator::new(node_ids, current);

    let (lower, upper) = iter.size_hint();
    assert_eq!(lower, 2);
    assert_eq!(upper, Some(2));
}

// ==================== NodeScanIterator Tests ====================

#[test]
fn test_node_scan_iterator_all_nodes() {
    let current = Arc::new(CurrentStorage::new());

    current
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Alice").build(),
        )
        .unwrap();
    current
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Bob").build(),
        )
        .unwrap();

    let mut iter = NodeScanIterator::new(None, current);

    let mut results = Vec::new();
    while let Some(Ok(row)) = iter.next() {
        results.push(row);
    }

    assert_eq!(results.len(), 2);
}

#[test]
fn test_node_scan_iterator_with_label_filter() {
    let current = Arc::new(CurrentStorage::new());

    let person = current
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Alice").build(),
        )
        .unwrap();
    current
        .create_node(
            "Company",
            PropertyMapBuilder::new().insert("name", "Acme").build(),
        )
        .unwrap();

    let mut iter = NodeScanIterator::new(Some("Person".to_string()), current);

    let mut results = Vec::new();
    while let Some(Ok(row)) = iter.next() {
        results.push(row);
    }

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].entity.node_id(), Some(person));
}

#[test]
fn test_node_scan_iterator_empty_storage() {
    let current = Arc::new(CurrentStorage::new());
    let mut iter = NodeScanIterator::new(None, current);

    assert!(iter.next().is_none());
}

#[test]
fn test_node_scan_iterator_skips_deleted_ids() {
    // The lazy id-range scan must tolerate gaps: deleting a node in the
    // middle of the id space leaves a `NodeNotFound` hole that the scan
    // skips rather than erroring on.
    let current = Arc::new(CurrentStorage::new());
    let a = current
        .create_node("Person", PropertyMapBuilder::new().insert("n", "a").build())
        .unwrap();
    let b = current
        .create_node("Person", PropertyMapBuilder::new().insert("n", "b").build())
        .unwrap();
    let c = current
        .create_node("Person", PropertyMapBuilder::new().insert("n", "c").build())
        .unwrap();

    current.delete_node(b).unwrap();

    let mut iter = NodeScanIterator::new(None, Arc::clone(&current));
    let mut ids = Vec::new();
    while let Some(Ok(row)) = iter.next() {
        ids.push(row.entity.node_id().unwrap());
    }

    assert_eq!(ids, vec![a, c], "scan should skip the deleted id {b:?}");
}

#[test]
fn test_node_scan_iterator_bounds_by_index_not_storage_id_gen() {
    // Regression (PR #3418): the scan bound must come from the index's
    // insert-maintained high-water-mark, NOT CurrentStorage's own
    // `node_id_gen`. The transactional write path allocates node ids from a
    // database-level generator and applies them via `insert_node_direct`,
    // leaving the storage-local generator at 0. If the scan bounded itself
    // by that generator it would see `max_id == 0` and yield zero rows for
    // every node in the database. Here we reproduce that path directly:
    // insert nodes whose ids did NOT come from `current.node_id_gen`.
    let current = Arc::new(CurrentStorage::new());
    let ts = crate::core::temporal::time::now();
    let label = GLOBAL_INTERNER.intern("Person").unwrap();

    let expected: Vec<NodeId> = (0u64..3)
        .map(|i| {
            let id = NodeId::new(i).unwrap();
            let node = Node::new(
                id,
                label,
                PropertyMapBuilder::new()
                    .insert("n", format!("{i}"))
                    .build(),
                VersionId::new(i + 1).unwrap(),
            );
            current.insert_node_direct(node, ts).unwrap();
            id
        })
        .collect();

    // The scan bound must reflect the ids inserted (index high-water-mark),
    // not the storage's own id generator (which insert_node_direct never
    // advances, so it is still 0). Under the pre-fix implementation this
    // returned 0 and the scan below yielded nothing.
    assert_eq!(
        current.get_max_node_id(),
        3,
        "scan bound must come from the index high-water-mark, not the storage id generator"
    );

    let mut iter = NodeScanIterator::new(None, Arc::clone(&current));
    let mut ids = Vec::new();
    while let Some(Ok(row)) = iter.next() {
        ids.push(row.entity.node_id().unwrap());
    }

    assert_eq!(
        ids, expected,
        "full scan must find nodes applied via insert_node_direct, \
             proving the bound comes from the index not the storage id generator"
    );
}

#[test]
fn test_node_scan_iterator_unknown_label_yields_nothing() {
    // A label filter whose label was never interned must yield zero rows,
    // NOT degrade into an unfiltered full scan.
    let current = Arc::new(CurrentStorage::new());
    current
        .create_node("Person", PropertyMapBuilder::new().insert("n", "a").build())
        .unwrap();

    let mut iter =
        NodeScanIterator::new(Some("NeverInternedLabel".to_string()), Arc::clone(&current));
    assert!(
        iter.next().is_none(),
        "unknown label must match no nodes, not all of them"
    );
    assert_eq!(iter.size_hint(), (0, Some(0)));
}

#[test]
fn test_node_scan_iterator_size_hint_is_bounded_without_materializing() {
    // size_hint reports a finite upper bound derived from the id range,
    // proving the iterator knows its bound without collecting all ids.
    let current = Arc::new(CurrentStorage::new());
    for i in 0..4 {
        current
            .create_node(
                "Person",
                PropertyMapBuilder::new()
                    .insert("n", format!("{i}"))
                    .build(),
            )
            .unwrap();
    }

    let mut iter = NodeScanIterator::new(None, Arc::clone(&current));
    // Upper bound equals the number of ids allocated so far.
    assert_eq!(iter.size_hint(), (0, Some(4)));

    iter.next();
    // After consuming one id the remaining upper bound shrinks.
    assert_eq!(iter.size_hint(), (0, Some(3)));
}

// ==================== EdgeScanIterator Tests ====================

/// Build a small graph (2 nodes, 2 KNOWS edges + 1 FOLLOWS edge) for edge
/// scan tests. Returns the storage and the count of KNOWS edges (2).
fn edge_scan_fixture() -> Arc<CurrentStorage> {
    let current = Arc::new(CurrentStorage::new());
    let a = current
        .create_node("Person", PropertyMapBuilder::new().insert("n", "a").build())
        .unwrap();
    let b = current
        .create_node("Person", PropertyMapBuilder::new().insert("n", "b").build())
        .unwrap();
    current
        .create_edge(a, b, "KNOWS", PropertyMapBuilder::new().build())
        .unwrap();
    current
        .create_edge(b, a, "KNOWS", PropertyMapBuilder::new().build())
        .unwrap();
    current
        .create_edge(a, b, "FOLLOWS", PropertyMapBuilder::new().build())
        .unwrap();
    current
}

fn drain(mut iter: EdgeScanIterator) -> Vec<crate::core::graph::Edge> {
    let mut edges = Vec::new();
    while let Some(item) = iter.next() {
        edges.push(item.unwrap().entity.as_edge().unwrap().clone());
    }
    edges
}

#[test]
fn test_edge_scan_iterator_all_edges() {
    // `edge_type: None` scans every edge regardless of type.
    let current = edge_scan_fixture();
    let edges = drain(EdgeScanIterator::new(None, current));
    assert_eq!(edges.len(), 3, "unfiltered scan yields all 3 edges");
}

#[test]
fn test_edge_scan_iterator_type_filter_matches_only_that_type() {
    // `edge_type: Some("KNOWS")` yields only the two KNOWS edges.
    let current = edge_scan_fixture();
    let edges = drain(EdgeScanIterator::new(Some("KNOWS".to_string()), current));
    assert_eq!(edges.len(), 2, "type filter must yield only KNOWS edges");
    assert!(
        edges.iter().all(|e| e.has_label_str("KNOWS")),
        "every yielded edge must be a KNOWS edge"
    );
}

#[test]
fn test_edge_scan_iterator_unknown_type_yields_nothing() {
    // A type filter whose type was never interned must yield zero rows,
    // NOT degrade into an unfiltered full scan (mirrors NodeScan).
    let current = edge_scan_fixture();
    let mut iter = EdgeScanIterator::new(Some("NONEXISTENT".to_string()), current);
    assert!(
        iter.next().is_none(),
        "unknown edge type must match no edges, not all of them"
    );
    assert_eq!(iter.size_hint(), (0, Some(0)));
}

#[test]
fn test_edge_scan_iterator_empty_storage() {
    let current = Arc::new(CurrentStorage::new());
    let mut iter = EdgeScanIterator::new(None, current);
    assert!(iter.next().is_none(), "no edges -> no rows");
}

#[test]
fn test_edge_scan_iterator_yields_edge_entities() {
    // Every yielded row must be an Edge entity (not a Node).
    let current = edge_scan_fixture();
    let mut iter = EdgeScanIterator::new(None, current);
    while let Some(item) = iter.next() {
        let row = item.unwrap();
        assert!(
            row.entity.as_edge().is_some(),
            "edge scan must yield Edge entities"
        );
    }
}

#[test]
fn test_edge_scan_iterator_skips_edge_deleted_after_snapshot() {
    // Exercises the `EdgeNotFound => continue` skip arm: the id snapshot is
    // taken at construction, then one edge is deleted from storage before
    // the scan is drained. The deleted id must be skipped (no panic, no
    // error) and only the surviving edges yielded.
    let current = edge_scan_fixture(); // 3 edges
    let all_ids = current.get_all_edge_ids();
    assert_eq!(all_ids.len(), 3, "fixture must start with 3 edges");

    // Construct the iterator first so it snapshots all 3 ids...
    let iter = EdgeScanIterator::new(None, Arc::clone(&current));
    // ...then delete one edge out from under the snapshot.
    current
        .delete_edge(all_ids[0])
        .expect("delete_edge should succeed");

    let edges = drain(iter);
    assert_eq!(
        edges.len(),
        2,
        "the edge deleted after the snapshot must be skipped, leaving 2"
    );
}

#[test]
fn test_edge_scan_iterator_size_hint_reports_edge_count() {
    // A full (unfiltered) scan's size_hint upper bound equals the number of
    // snapshotted edge ids.
    let current = edge_scan_fixture(); // 3 edges
    let iter = EdgeScanIterator::new(None, current);
    assert_eq!(iter.size_hint(), (0, Some(3)));
}

// ==================== VectorResultIterator Tests ====================

#[test]
fn test_vector_result_iterator_with_scores() {
    let current = Arc::new(CurrentStorage::new());

    let node1 = current
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert("name", "Alice")
                .insert_vector("embedding", &[1.0f32, 0.0, 0.0, 0.0])
                .build(),
        )
        .unwrap();
    let node2 = current
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert("name", "Bob")
                .insert_vector("embedding", &[0.0f32, 1.0, 0.0, 0.0])
                .build(),
        )
        .unwrap();

    let results = vec![(node1, 0.95), (node2, 0.85)];

    let mut iter = VectorResultIterator::new(results, current);

    let row1 = iter.next().unwrap().unwrap();
    assert_eq!(row1.entity.node_id(), Some(node1));
    assert_eq!(row1.score, Some(0.95));

    let row2 = iter.next().unwrap().unwrap();
    assert_eq!(row2.entity.node_id(), Some(node2));
    assert_eq!(row2.score, Some(0.85));

    assert!(iter.next().is_none());
}

#[test]
fn test_vector_result_iterator_missing_node() {
    let current = Arc::new(CurrentStorage::new());

    // Node doesn't exist
    let results = vec![(NodeId::new(999).unwrap(), 0.95)];
    let mut iter = VectorResultIterator::new(results, current);

    let result = iter.next().unwrap();
    assert!(result.is_err());
}

// ==================== TemporalNodeIterator Tests ====================

#[test]
fn test_temporal_node_iterator_returns_current_state() {
    use crate::core::version::AnchorConfig;
    use crate::storage::historical::HistoricalStorage;

    let current = Arc::new(CurrentStorage::new());
    let historical = Arc::new(RwLock::new(HistoricalStorage::with_config(
        AnchorConfig::default(),
    )));

    let props = PropertyMapBuilder::new().insert("name", "Alice").build();
    let node = current.create_node("Person", props.clone()).unwrap();

    // Add version to historical storage
    use crate::core::temporal::time;
    let now = time::now();
    let label = crate::core::interning::GLOBAL_INTERNER
        .intern("Person")
        .unwrap();
    {
        let mut hist = historical.write();
        hist.add_node_version(
            node,
            crate::core::id::VersionId::new(1).unwrap(),
            now,
            now,
            label,
            props,
            false, // not a tombstone
        )
        .unwrap();
    }

    let node_ids = vec![node];

    let mut iter = TemporalNodeIterator::new(node_ids, now, now, historical);

    let row = iter.next().unwrap().unwrap();
    assert_eq!(row.entity.node_id(), Some(node));
    assert_eq!(row.timestamp, Some(now));
}

#[test]
fn test_temporal_node_iterator_empty() {
    use crate::core::version::AnchorConfig;
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::with_config(
        AnchorConfig::default(),
    )));

    let node_ids = vec![];
    let now = crate::core::temporal::time::now();

    let mut iter = TemporalNodeIterator::new(node_ids, now, now, historical);

    assert!(iter.next().is_none());
}

// Characterization tests (Issue #356): capture the exact behavior of the
// temporal reconstruction path before/after flattening it into a shared
// helper. Behavior must not change.

/// Helper: extract the "name" string property from a QueryRow's node.
fn row_name(row: &QueryRow) -> String {
    let node = row.entity.as_node().expect("row should contain a node");
    match node.properties.get("name") {
        Some(PropertyValue::String(s)) => s.to_string(),
        other => panic!("unexpected name property: {other:?}"),
    }
}

/// Helper: historical storage with two versions of node 1:
/// name=Alice at t=1000, name=Alicia at t=2000 (valid == tx time).
fn historical_with_two_versions() -> Arc<RwLock<HistoricalStorage>> {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    {
        let mut hist = historical.write();
        hist.add_node_version(
            NodeId::new(1).unwrap(),
            VersionId::new(100).unwrap(),
            1000.into(),
            1000.into(),
            label,
            PropertyMapBuilder::new().insert("name", "Alice").build(),
            false, // not a tombstone
        )
        .unwrap();
        hist.add_node_version(
            NodeId::new(1).unwrap(),
            VersionId::new(101).unwrap(),
            2000.into(),
            2000.into(),
            label,
            PropertyMapBuilder::new().insert("name", "Alicia").build(),
            false, // not a tombstone
        )
        .unwrap();
    }
    historical
}

#[test]
fn test_temporal_node_iterator_not_found_before_first_version() {
    let historical = historical_with_two_versions();
    let node_ids = vec![NodeId::new(1).unwrap()];

    // Query before the node's first version: not found at that time
    let mut iter = TemporalNodeIterator::new(node_ids, 500.into(), 500.into(), historical);

    let result = iter.next().unwrap();
    assert!(result.is_err());
}

#[test]
fn test_temporal_node_iterator_multiple_versions_selects_point_in_time() {
    let historical = historical_with_two_versions();

    // Between the two versions: the older version's properties are returned
    let mut iter = TemporalNodeIterator::new(
        vec![NodeId::new(1).unwrap()],
        1500.into(),
        1500.into(),
        historical.clone(),
    );
    let row = iter.next().unwrap().unwrap();
    assert_eq!(row_name(&row), "Alice");
    assert_eq!(row.timestamp, Some(1500.into()));

    // At/after the second version: the newer version's properties are returned
    let mut iter = TemporalNodeIterator::new(
        vec![NodeId::new(1).unwrap()],
        2500.into(),
        2500.into(),
        historical,
    );
    let row = iter.next().unwrap().unwrap();
    assert_eq!(row_name(&row), "Alicia");
}

#[test]
fn test_temporal_node_iterator_boundary_timestamps() {
    let historical = historical_with_two_versions();

    // Exactly at the first version's start: that version is visible
    let mut iter = TemporalNodeIterator::new(
        vec![NodeId::new(1).unwrap()],
        1000.into(),
        1000.into(),
        historical.clone(),
    );
    let row = iter.next().unwrap().unwrap();
    assert_eq!(row_name(&row), "Alice");

    // Exactly at the second version's start: the new version wins
    // (intervals are half-open: the old version ends at 2000, the new begins)
    let mut iter = TemporalNodeIterator::new(
        vec![NodeId::new(1).unwrap()],
        2000.into(),
        2000.into(),
        historical,
    );
    let row = iter.next().unwrap().unwrap();
    assert_eq!(row_name(&row), "Alicia");
}

#[test]
fn test_temporal_node_iterator_tombstone_semantics() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    {
        let mut hist = historical.write();
        hist.add_node_version(
            NodeId::new(1).unwrap(),
            VersionId::new(100).unwrap(),
            1000.into(),
            1000.into(),
            label,
            PropertyMapBuilder::new().insert("name", "Alice").build(),
            false, // not a tombstone
        )
        .unwrap();
        // Tombstone (deletion) at t=2000
        hist.add_node_version(
            NodeId::new(1).unwrap(),
            VersionId::new(101).unwrap(),
            2000.into(),
            2000.into(),
            label,
            PropertyMapBuilder::new().build(),
            true, // tombstone
        )
        .unwrap();
    }

    // Before the deletion: node is visible with its original properties
    let mut iter = TemporalNodeIterator::new(
        vec![NodeId::new(1).unwrap()],
        1500.into(),
        1500.into(),
        historical.clone(),
    );
    let row = iter.next().unwrap().unwrap();
    assert_eq!(row_name(&row), "Alice");

    // After the deletion: node is not found at that time
    let mut iter = TemporalNodeIterator::new(
        vec![NodeId::new(1).unwrap()],
        2500.into(),
        2500.into(),
        historical,
    );
    let result = iter.next().unwrap();
    assert!(result.is_err());
}

#[test]
fn test_batch_temporal_node_iterator_multiple_versions_selects_point_in_time() {
    // The batch iterator must reconstruct the same point-in-time state as
    // the per-node iterator (shared logic, Issue #356).
    let historical = historical_with_two_versions();

    let mut iter = BatchTemporalNodeIterator::new(
        vec![NodeId::new(1).unwrap()],
        1500.into(),
        1500.into(),
        historical,
    )
    .unwrap();

    let row = iter.next().unwrap().unwrap();
    assert_eq!(row_name(&row), "Alice");
    assert_eq!(row.timestamp, Some(1500.into()));
}

// ==================== BatchTemporalNodeIterator Tests ====================

#[test]
fn test_batch_temporal_node_iterator_success() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let mut hist = historical.write();

    // Add 3 nodes
    for i in 1..=3 {
        let node_id = NodeId::new(i).unwrap();
        let version_id = VersionId::new(i * 100).unwrap();
        let label = GLOBAL_INTERNER.intern("Person").unwrap();
        let timestamp = ((i * 1000) as i64).into();

        let props = PropertyMapBuilder::new()
            .insert("name", format!("Person{i}").as_str())
            .build();

        hist.add_node_version(
            node_id, version_id, timestamp, timestamp, label, props, false,
        )
        .unwrap();
    }
    drop(hist);

    // Create batch iterator
    let node_ids = vec![
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        NodeId::new(3).unwrap(),
    ];
    let mut iter =
        BatchTemporalNodeIterator::new(node_ids, 5000.into(), 5000.into(), historical).unwrap();

    // Verify all nodes retrieved
    let mut count = 0;
    while let Some(Ok(_)) = iter.next() {
        count += 1;
    }
    assert_eq!(count, 3);
}

#[test]
fn test_batch_temporal_node_iterator_node_not_found() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));

    let node_ids = vec![NodeId::new(999).unwrap()];
    let mut iter =
        BatchTemporalNodeIterator::new(node_ids, 1000.into(), 1000.into(), historical).unwrap();

    let result = iter.next().unwrap();
    assert!(result.is_err());
}

#[test]
fn test_batch_temporal_node_iterator_empty() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let node_ids = vec![];
    let mut iter =
        BatchTemporalNodeIterator::new(node_ids, 1000.into(), 1000.into(), historical).unwrap();

    assert!(iter.next().is_none());
}

// ==================== TemporalNodeScanIterator Tests (Issue #356) ====================
//
// These tests verify the refactored iterator with helper methods:
// - get_temporal_version(): Handles timestamp-based node retrieval
// - apply_label_filter(): Manages label-based filtering
// - filter_node(): Orchestrates filtering logic

#[test]
fn test_temporal_node_scan_iterator_get_temporal_version_success() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let node_id = NodeId::new(1).unwrap();
    let version_id = VersionId::new(100).unwrap();
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let timestamp: Timestamp = 1000.into();

    let props = PropertyMapBuilder::new().insert("name", "Alice").build();

    {
        let mut hist = historical.write();
        hist.add_node_version(
            node_id, version_id, timestamp, timestamp, label, props, false,
        )
        .unwrap();
    }

    // Test the get_temporal_version helper method directly
    let iter = TemporalNodeScanIterator::new(
        vec![node_id],
        timestamp,
        timestamp,
        historical.clone(),
        None, // No label filter
    );

    let guard = historical.read();
    let result = iter.get_temporal_version(node_id, &guard);
    assert!(result.is_ok());

    let node = result.unwrap();
    assert_eq!(node.id, node_id);
}

#[test]
fn test_temporal_node_scan_iterator_get_temporal_version_not_found() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let node_id = NodeId::new(999).unwrap();
    let timestamp: Timestamp = 1000.into();

    let iter = TemporalNodeScanIterator::new(
        vec![node_id],
        timestamp,
        timestamp,
        historical.clone(),
        None,
    );

    let guard = historical.read();
    let result = iter.get_temporal_version(node_id, &guard);
    assert!(result.is_err());
}

#[test]
fn test_temporal_node_scan_iterator_apply_label_filter_matches() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let timestamp: Timestamp = 1000.into();

    // Intern label BEFORE creating iterator (simulates real-world usage
    // where labels are interned when nodes are created in storage)
    let label = GLOBAL_INTERNER.intern("Person").unwrap();

    // Create iterator with "Person" label filter
    let iter = TemporalNodeScanIterator::new(
        vec![],
        timestamp,
        timestamp,
        historical,
        Some("Person".to_string()),
    );

    let props = PropertyMapBuilder::new().insert("name", "Alice").build();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        props,
        VersionId::new(1).unwrap(),
    );

    // Label matches, should return true
    assert!(iter.apply_label_filter(&node));
}

#[test]
fn test_temporal_node_scan_iterator_apply_label_filter_no_match() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let timestamp: Timestamp = 1000.into();

    // Intern both labels BEFORE creating iterator
    let _company_label = GLOBAL_INTERNER.intern("Company").unwrap();
    let person_label = GLOBAL_INTERNER.intern("Person").unwrap();

    // Create iterator with "Company" label filter
    let iter = TemporalNodeScanIterator::new(
        vec![],
        timestamp,
        timestamp,
        historical,
        Some("Company".to_string()),
    );

    let props = PropertyMapBuilder::new().insert("name", "Alice").build();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        person_label,
        props,
        VersionId::new(1).unwrap(),
    );

    // Label doesn't match (Company != Person), should return false
    assert!(!iter.apply_label_filter(&node));
}

#[test]
fn test_temporal_node_scan_iterator_apply_label_filter_no_filter() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let timestamp: Timestamp = 1000.into();

    // Create iterator with no label filter
    let iter = TemporalNodeScanIterator::new(vec![], timestamp, timestamp, historical, None);

    let label = GLOBAL_INTERNER.intern("AnyLabel").unwrap();
    let props = PropertyMapBuilder::new().build();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        props,
        VersionId::new(1).unwrap(),
    );

    // No filter, should always return true
    assert!(iter.apply_label_filter(&node));
}

#[test]
fn test_temporal_node_scan_iterator_filter_node_success() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let node_id = NodeId::new(1).unwrap();
    let version_id = VersionId::new(100).unwrap();
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let timestamp: Timestamp = 1000.into();

    let props = PropertyMapBuilder::new().insert("name", "Alice").build();

    {
        let mut hist = historical.write();
        hist.add_node_version(
            node_id, version_id, timestamp, timestamp, label, props, false,
        )
        .unwrap();
    }

    // Test filter_node orchestrator with matching label
    let iter = TemporalNodeScanIterator::new(
        vec![node_id],
        timestamp,
        timestamp,
        historical.clone(),
        Some("Person".to_string()),
    );

    let guard = historical.read();
    let result = iter.filter_node(node_id, &guard);

    // Should return Some(Ok(QueryRow)) for matching node
    assert!(result.is_some());
    let query_row = result.unwrap();
    assert!(query_row.is_ok());
    assert_eq!(query_row.unwrap().entity.node_id(), Some(node_id));
}

#[test]
fn test_temporal_node_scan_iterator_filter_node_label_mismatch() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let node_id = NodeId::new(1).unwrap();
    let version_id = VersionId::new(100).unwrap();
    // Intern both labels before use
    let _company_label = GLOBAL_INTERNER.intern("Company").unwrap();
    let person_label = GLOBAL_INTERNER.intern("Person").unwrap();
    let timestamp: Timestamp = 1000.into();

    let props = PropertyMapBuilder::new().insert("name", "Alice").build();

    {
        let mut hist = historical.write();
        hist.add_node_version(
            node_id,
            version_id,
            timestamp,
            timestamp,
            person_label,
            props,
            false, // not a tombstone
        )
        .unwrap();
    }

    // Test filter_node with non-matching label
    let iter = TemporalNodeScanIterator::new(
        vec![node_id],
        timestamp,
        timestamp,
        historical.clone(),
        Some("Company".to_string()), // Different label
    );

    let guard = historical.read();
    let result = iter.filter_node(node_id, &guard);

    // Should return None when label doesn't match
    assert!(result.is_none());
}

#[test]
fn test_temporal_node_scan_iterator_filter_node_not_found() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let node_id = NodeId::new(999).unwrap();
    let timestamp: Timestamp = 1000.into();

    let iter = TemporalNodeScanIterator::new(
        vec![node_id],
        timestamp,
        timestamp,
        historical.clone(),
        None,
    );

    let guard = historical.read();
    let result = iter.filter_node(node_id, &guard);

    // Should return Some(Err(...)) when node not found
    assert!(result.is_some());
    assert!(result.unwrap().is_err());
}

#[test]
fn test_temporal_node_scan_iterator_full_iteration() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let timestamp: Timestamp = 5000.into();

    // Add 3 Person nodes and 1 Company node
    {
        let mut hist = historical.write();
        for i in 1..=3 {
            let node_id = NodeId::new(i).unwrap();
            let version_id = VersionId::new(i * 100).unwrap();
            let label = GLOBAL_INTERNER.intern("Person").unwrap();

            let props = PropertyMapBuilder::new()
                .insert("name", format!("Person{i}").as_str())
                .build();

            hist.add_node_version(
                node_id, version_id, timestamp, timestamp, label, props, false,
            )
            .unwrap();
        }

        // Add Company node
        let company_label = GLOBAL_INTERNER.intern("Company").unwrap();
        hist.add_node_version(
            NodeId::new(4).unwrap(),
            VersionId::new(400).unwrap(),
            timestamp,
            timestamp,
            company_label,
            PropertyMapBuilder::new().insert("name", "Acme").build(),
            false, // not a tombstone
        )
        .unwrap();
    }

    // Iterate with "Person" filter - should get 3 results
    let node_ids = vec![
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        NodeId::new(3).unwrap(),
        NodeId::new(4).unwrap(),
    ];

    let mut iter = TemporalNodeScanIterator::new(
        node_ids,
        timestamp,
        timestamp,
        historical,
        Some("Person".to_string()),
    );

    let mut count = 0;
    while let Some(result) = iter.next() {
        assert!(result.is_ok());
        count += 1;
    }

    assert_eq!(count, 3); // Only Person nodes, not Company
}

#[test]
fn test_temporal_node_scan_iterator_no_label_filter() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let timestamp: Timestamp = 5000.into();

    // Add 2 nodes with different labels
    {
        let mut hist = historical.write();

        let person_label = GLOBAL_INTERNER.intern("Person").unwrap();
        hist.add_node_version(
            NodeId::new(1).unwrap(),
            VersionId::new(100).unwrap(),
            timestamp,
            timestamp,
            person_label,
            PropertyMapBuilder::new().insert("name", "Alice").build(),
            false, // not a tombstone
        )
        .unwrap();

        let company_label = GLOBAL_INTERNER.intern("Company").unwrap();
        hist.add_node_version(
            NodeId::new(2).unwrap(),
            VersionId::new(200).unwrap(),
            timestamp,
            timestamp,
            company_label,
            PropertyMapBuilder::new().insert("name", "Acme").build(),
            false, // not a tombstone
        )
        .unwrap();
    }

    // Iterate without label filter - should get all nodes
    let node_ids = vec![NodeId::new(1).unwrap(), NodeId::new(2).unwrap()];

    let mut iter = TemporalNodeScanIterator::new(node_ids, timestamp, timestamp, historical, None);

    let mut count = 0;
    while let Some(result) = iter.next() {
        assert!(result.is_ok());
        count += 1;
    }

    assert_eq!(count, 2); // Both nodes returned
}

#[test]
fn test_temporal_node_scan_iterator_size_hint() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let timestamp: Timestamp = 1000.into();

    let node_ids = vec![
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        NodeId::new(3).unwrap(),
    ];

    let iter = TemporalNodeScanIterator::new(node_ids, timestamp, timestamp, historical, None);

    let (lower, upper) = iter.size_hint();
    assert_eq!(lower, 3);
    assert_eq!(upper, Some(3));
}

#[test]
fn test_temporal_node_scan_iterator_empty() {
    use crate::storage::historical::HistoricalStorage;

    let historical = Arc::new(RwLock::new(HistoricalStorage::new()));
    let timestamp: Timestamp = 1000.into();

    let mut iter = TemporalNodeScanIterator::new(vec![], timestamp, timestamp, historical, None);

    assert!(iter.next().is_none());
}

#[test]
fn test_vector_rerank_heap_logic() {
    use crate::core::property::PropertyMapBuilder;
    use crate::index::vector::{DistanceMetric, HnswConfig};

    // This test verifies that the heap logic correctly maintains the top-k items
    // and orders them correctly (descending score).

    let current = Arc::new(CurrentStorage::new());
    // Enable vector index
    current
        .enable_vector_index("embedding", HnswConfig::new(4, DistanceMetric::Cosine))
        .unwrap();

    // Create 5 nodes with predictable embeddings/scores relative to query [1,0,0,0]
    // Node 1: [1,0,0,0] -> score 1.0 (Best)
    // Node 2: [0,1,0,0] -> score 0.0
    // Node 3: [0.5, 0.866, 0, 0] -> score 0.5
    // Node 4: [0.8, 0.6, 0, 0] -> score 0.8
    // Node 5: [-1, 0, 0, 0] -> score -1.0 (Worst)

    let create_node = |name: &str, vec: Vec<f32>| {
        let props = PropertyMapBuilder::new()
            .insert("name", name)
            .insert_vector("embedding", &vec)
            .build();
        current.create_node("Person", props).unwrap()
    };

    let n1 = create_node("N1", vec![1.0, 0.0, 0.0, 0.0]);
    let n2 = create_node("N2", vec![0.0, 1.0, 0.0, 0.0]);
    let n3 = create_node("N3", vec![0.5, 0.866, 0.0, 0.0]);
    let n4 = create_node("N4", vec![0.8, 0.6, 0.0, 0.0]);
    let n5 = create_node("N5", vec![-1.0, 0.0, 0.0, 0.0]);

    // Case 1: k=3. Expect top 3: N1 (1.0), N4 (0.8), N3 (0.5)
    let nodes = vec![n1, n2, n3, n4, n5];
    let input = Box::new(NodeLookupIterator::new(nodes.clone(), current.clone()));
    let query_embedding: Arc<[f32]> = vec![1.0, 0.0, 0.0, 0.0].into();

    let mut rerank =
        VectorRerankIterator::new(input, query_embedding.clone(), 3, current.clone(), None);

    let mut results = Vec::new();
    while let Some(Ok(row)) = rerank.next() {
        results.push(row);
    }

    assert_eq!(results.len(), 3);
    assert_eq!(results[0].entity.node_id(), Some(n1)); // 1.0
    assert_eq!(results[1].entity.node_id(), Some(n4)); // 0.8
    assert_eq!(results[2].entity.node_id(), Some(n3)); // 0.5

    // Case 2: k=1. Expect top 1: N1
    let input = Box::new(NodeLookupIterator::new(nodes.clone(), current.clone()));
    let mut rerank =
        VectorRerankIterator::new(input, query_embedding.clone(), 1, current.clone(), None);
    let mut results = Vec::new();
    while let Some(Ok(row)) = rerank.next() {
        results.push(row);
    }
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].entity.node_id(), Some(n1));

    // Case 3: k=10 (more than available). Expect all 5 sorted.
    let input = Box::new(NodeLookupIterator::new(nodes.clone(), current.clone()));
    let mut rerank =
        VectorRerankIterator::new(input, query_embedding.clone(), 10, current.clone(), None);
    let mut results = Vec::new();
    while let Some(Ok(row)) = rerank.next() {
        results.push(row);
    }
    assert_eq!(results.len(), 5);
    assert_eq!(results[0].entity.node_id(), Some(n1));
    assert_eq!(results[4].entity.node_id(), Some(n5));

    // Case 4: k=0. Expect 0 results.
    let input = Box::new(NodeLookupIterator::new(nodes, current.clone()));
    let mut rerank = VectorRerankIterator::new(input, query_embedding, 0, current.clone(), None);
    let mut results = Vec::new();
    while let Some(Ok(row)) = rerank.next() {
        results.push(row);
    }
    assert_eq!(results.len(), 0);
}

#[test]
fn test_vector_rerank_iterator_safely_handles_empty_input() {
    // 🛡️ Sentry: Ensure `take().unwrap()` was removed and gracefully handles missing input
    let current = Arc::new(CurrentStorage::new());
    let embedding: Arc<[f32]> = Arc::new([1.0, 0.0]);
    let input = Box::new(EmptyIterator);

    let mut iter =
        VectorRerankIterator::new(input, embedding, 10, current, Some("embedding".to_string()));

    // First call will take the input and exhaust it, and build self.sorted = Some(empty)
    assert!(iter.next().is_none());

    // A second call will see self.sorted.is_some(), but it's empty
    assert!(iter.next().is_none());

    // Let's explicitly trigger the path where input is missing but we're trying to init
    iter.sorted = None; // Force re-initialization

    // This used to unwrap and panic because input was taken in the first call
    assert!(iter.next().is_none());
}

// ==================== evaluate_null Tests ====================

/// Exhaustively covers every arm of [`FilterIterator::evaluate_null`]:
/// comparisons/membership/string predicates over a null binding are
/// not-true, `IS NULL` (encoded `Eq { value: Null }`) is true,
/// `IS NOT NULL` (encoded `Ne { value: Null }`) is false, a null binding
/// has no properties (`Exists` false / `NotExists` true), and the
/// boolean connectives compose (with `Not` documented as two-valued).
#[test]
fn test_evaluate_null_all_predicate_arms() {
    let filter = FilterIterator::new(Box::new(EmptyIterator), Predicate::True);
    let eval = |p: &Predicate| filter.evaluate_null(p);

    // Constants.
    assert!(eval(&Predicate::True));
    assert!(!eval(&Predicate::False));

    // IS NULL / IS NOT NULL encodings.
    assert!(eval(&Predicate::Eq {
        key: "x".into(),
        value: PredicateValue::Null,
    }));
    assert!(!eval(&Predicate::Ne {
        key: "x".into(),
        value: PredicateValue::Null,
    }));

    // Eq/Ne against non-null values are not-true.
    assert!(!eval(&Predicate::eq("x", 1i64)));
    assert!(!eval(&Predicate::ne("x", 1i64)));

    // Ordering comparisons are not-true.
    assert!(!eval(&Predicate::Gt {
        key: "x".into(),
        value: PredicateValue::Int(1),
    }));
    assert!(!eval(&Predicate::Lt {
        key: "x".into(),
        value: PredicateValue::Int(1),
    }));
    assert!(!eval(&Predicate::Gte {
        key: "x".into(),
        value: PredicateValue::Int(1),
    }));
    assert!(!eval(&Predicate::Lte {
        key: "x".into(),
        value: PredicateValue::Int(1),
    }));

    // Membership and string predicates are not-true.
    assert!(!eval(&Predicate::In {
        key: "x".into(),
        values: vec![PredicateValue::Int(1), PredicateValue::Null],
    }));
    assert!(!eval(&Predicate::Contains {
        key: "x".into(),
        substring: "a".into(),
    }));
    assert!(!eval(&Predicate::StartsWith {
        key: "x".into(),
        prefix: "a".into(),
    }));
    assert!(!eval(&Predicate::EndsWith {
        key: "x".into(),
        suffix: "a".into(),
    }));

    // A null binding has no label and no id.
    assert!(!eval(&Predicate::HasLabel("Person".into())));
    assert!(!eval(&Predicate::HasNodeId(NodeId::new(1).unwrap())));

    // A null binding has no properties.
    assert!(!eval(&Predicate::Exists("x".into())));
    assert!(eval(&Predicate::NotExists("x".into())));

    // Connectives compose.
    assert!(eval(&Predicate::And(vec![
        Predicate::True,
        Predicate::NotExists("x".into()),
    ])));
    assert!(!eval(&Predicate::And(vec![
        Predicate::True,
        Predicate::eq("x", 1i64),
    ])));
    assert!(eval(&Predicate::Or(vec![
        Predicate::eq("x", 1i64),
        Predicate::Eq {
            key: "x".into(),
            value: PredicateValue::Null,
        },
    ])));
    assert!(!eval(&Predicate::Or(vec![
        Predicate::False,
        Predicate::eq("x", 1i64),
    ])));

    // Not is two-valued (documented deviation from openCypher 3VL):
    // NOT (not-true) is true.
    assert!(eval(&Predicate::Not(Box::new(Predicate::eq("x", 1i64)))));
    assert!(!eval(&Predicate::Not(Box::new(Predicate::True))));
}

// ==================== OptionalApplyIterator Tests ====================

fn optional_test_storages() -> (
    Arc<CurrentStorage>,
    Arc<RwLock<crate::storage::historical::HistoricalStorage>>,
) {
    let current = Arc::new(CurrentStorage::new());
    let historical = Arc::new(RwLock::new(
        crate::storage::historical::HistoricalStorage::with_config(
            crate::core::version::AnchorConfig::default(),
        ),
    ));
    (current, historical)
}

/// The unmatched fallback row must preserve the seed row's metadata
/// (score, path, timestamp), with only the entity replaced by Null.
#[test]
fn test_optional_apply_unmatched_preserves_seed_metadata() {
    use crate::query::planner::physical::OptionalPhysicalStep;

    let (current, historical) = optional_test_storages();

    let seed = QueryRow::with_score(EntityResult::Node(test_node(1, "Alice")), 0.75)
        .at_time(Timestamp::from(12345i64));
    let input = Box::new(MockIterator::from_results(vec![Ok(seed)]));

    // A Filter(False) step can never match: the seed row falls back to
    // the null form.
    let mut iter = OptionalApplyIterator::new(
        input,
        vec![OptionalPhysicalStep::Filter(Predicate::False)],
        current,
        historical,
    );

    let row = iter.next().expect("one row expected").expect("no error");
    assert!(row.entity.is_null(), "unmatched seed must bind null");
    assert_eq!(row.score, Some(0.75), "seed score must be preserved");
    assert_eq!(
        row.timestamp,
        Some(Timestamp::from(12345i64)),
        "seed timestamp must be preserved"
    );
    assert!(iter.next().is_none());
}

/// The standalone (leading OPTIONAL MATCH) form has no seed row: the
/// unmatched fallback is a bare null row.
#[test]
fn test_optional_apply_standalone_unmatched_bare_null_row() {
    use crate::query::planner::physical::OptionalPhysicalStep;

    let (current, historical) = optional_test_storages();

    let mut iter = OptionalApplyIterator::new(
        Box::new(EmptyIterator),
        vec![OptionalPhysicalStep::Scan],
        current,
        historical,
    );

    let row = iter.next().expect("one row expected").expect("no error");
    assert!(row.entity.is_null());
    assert!(row.score.is_none());
    assert!(row.path.is_none());
    assert!(row.timestamp.is_none());
    assert!(iter.next().is_none());
}

/// The matched case: a seed row whose optional traversal produces rows
/// yields those rows (not a null fallback), then moves to the next seed.
#[test]
fn test_optional_apply_matched_rows_pass_through() {
    use crate::query::planner::physical::OptionalPhysicalStep;

    let (current, historical) = optional_test_storages();
    let alice = current
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Alice").build(),
        )
        .unwrap();
    let bob = current
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Bob").build(),
        )
        .unwrap();
    current
        .create_edge(alice, bob, "KNOWS", PropertyMapBuilder::new().build())
        .unwrap();

    let seed = QueryRow::from_entity(EntityResult::Node(current.get_node(alice).unwrap()));
    let input = Box::new(MockIterator::from_results(vec![Ok(seed)]));

    let mut iter = OptionalApplyIterator::new(
        input,
        vec![OptionalPhysicalStep::Traverse {
            direction: Direction::Outgoing,
            labels: vec!["KNOWS".to_string()],
            min_depth: 1,
            depth: 1,
            temporal_context: None,
        }],
        current,
        historical,
    );

    let row = iter.next().expect("one row expected").expect("no error");
    assert_eq!(
        row.entity.node_id(),
        Some(bob),
        "matched optional must yield the traversal target, not null"
    );
    // The matched seed must NOT be followed by a fabricated null row.
    assert!(iter.next().is_none());
}

/// An error from the input (seed) iterator is propagated as-is.
#[test]
fn test_optional_apply_input_error_propagates() {
    use crate::query::planner::physical::OptionalPhysicalStep;

    let (current, historical) = optional_test_storages();
    let input = Box::new(MockIterator::from_results(vec![Err(
        crate::core::error::Error::other("test error"),
    )]));

    let mut iter = OptionalApplyIterator::new(
        input,
        vec![OptionalPhysicalStep::Filter(Predicate::True)],
        current,
        historical,
    );

    assert!(iter.next().expect("error row expected").is_err());
    assert!(iter.next().is_none());
}

/// An error inside the optional sub-pipeline abandons the seed: the
/// error is surfaced and NO fabricated null row follows for that seed.
#[test]
fn test_optional_apply_inner_error_abandons_seed() {
    let (current, historical) = optional_test_storages();
    let no_input = Box::new(MockIterator::from_results(vec![]));
    let mut iter = OptionalApplyIterator::new(no_input, Vec::new(), current, historical);
    // The state in the middle of a seed, with a sub-pipeline that fails.
    iter.current_seed = Some(QueryRow::from_entity(EntityResult::Node(test_node(
        1, "Alice",
    ))));
    iter.inner = Some(Box::new(MockIterator::from_results(vec![Err(
        crate::core::error::Error::other("test error"),
    )])));

    assert!(iter.next().expect("error row expected").is_err());
    // The errored seed must not fall back to a null row.
    assert!(iter.next().is_none());
}

/// An orphaned edge matches nothing (Issue #4263), so a seed whose only edge
/// leads to a deleted node gives the null row.
#[test]
fn test_optional_apply_orphaned_edge_gives_the_null_row() {
    use crate::query::planner::physical::OptionalPhysicalStep;

    let (current, historical) = optional_test_storages();
    let alice = current
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Alice").build(),
        )
        .unwrap();
    let bob = current
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Bob").build(),
        )
        .unwrap();
    current
        .create_edge(alice, bob, "KNOWS", PropertyMapBuilder::new().build())
        .unwrap();
    let seed = QueryRow::from_entity(EntityResult::Node(current.get_node(alice).unwrap()));
    // The low-level delete_node keeps the edge.
    current.delete_node(bob).unwrap();

    let input = Box::new(MockIterator::from_results(vec![Ok(seed)]));
    let mut iter = OptionalApplyIterator::new(
        input,
        vec![OptionalPhysicalStep::Traverse {
            direction: Direction::Outgoing,
            labels: vec!["KNOWS".to_string()],
            min_depth: 1,
            depth: 1,
            temporal_context: None,
        }],
        current,
        historical,
    );

    let row = iter.next().expect("null row expected").unwrap();
    assert!(row.entity.as_node().is_none());
    assert!(iter.next().is_none());
}

/// size_hint: at least one row per remaining input row, no upper bound.
#[test]
fn test_optional_apply_size_hint() {
    use crate::query::planner::physical::OptionalPhysicalStep;

    let (current, historical) = optional_test_storages();
    let input = Box::new(MockIterator::from_nodes(vec![
        test_node(1, "Alice"),
        test_node(2, "Bob"),
    ]));

    let iter = OptionalApplyIterator::new(
        input,
        vec![OptionalPhysicalStep::Filter(Predicate::True)],
        current,
        historical,
    );
    assert_eq!(iter.size_hint(), (2, None));
}

/// SeedRowIterator yields its single row exactly once, with exact hints.
#[test]
fn test_seed_row_iterator() {
    let row = QueryRow::from_entity(EntityResult::Node(test_node(1, "Alice")));
    let mut iter = SeedRowIterator::new(row);

    assert_eq!(iter.size_hint(), (1, Some(1)));
    assert!(iter.next().expect("one row").is_ok());
    assert_eq!(iter.size_hint(), (0, Some(0)));
    assert!(iter.next().is_none());
}

/// FilterIterator applies null semantics to null-binding rows from an
/// unmatched OPTIONAL MATCH: IS NULL keeps them, comparisons drop them.
#[test]
fn test_filter_iterator_null_row_semantics() {
    // `x IS NULL` (encoded Eq { value: Null }) keeps the null row.
    let input = Box::new(MockIterator::from_results(vec![Ok(QueryRow::from_entity(
        EntityResult::Null,
    ))]));
    let mut keep = FilterIterator::new(
        input,
        Predicate::Eq {
            key: "x".into(),
            value: PredicateValue::Null,
        },
    );
    let row = keep.next().expect("one row expected").expect("no error");
    assert!(row.entity.is_null());
    assert!(keep.next().is_none());

    // A comparison against the null binding is not-true: row dropped.
    let input = Box::new(MockIterator::from_results(vec![Ok(QueryRow::from_entity(
        EntityResult::Null,
    ))]));
    let mut dropped = FilterIterator::new(input, Predicate::eq("x", 1i64));
    assert!(dropped.next().is_none());
}

// ==================== Temporal traversal candidates (Issue #3964) ====================

/// Nodes 1 -> 2 over edge 10 (`KNOWS`), all written at t=1000, in historical
/// storage only. The current adjacency has no edge.
fn temporal_traversal_storages(
    with_adjacency_index: bool,
) -> (Arc<CurrentStorage>, Arc<RwLock<HistoricalStorage>>) {
    use crate::index::temporal_adjacency::{TemporalAdjacencyConfig, TemporalAdjacencyIndex};

    let mut hist = HistoricalStorage::new();
    if with_adjacency_index {
        hist.set_temporal_adjacency_index(Arc::new(TemporalAdjacencyIndex::new(
            TemporalAdjacencyConfig::default(),
        )));
    }
    let person = GLOBAL_INTERNER.intern("Person").unwrap();
    for (id, version) in [(1, 1), (2, 2)] {
        hist.add_node_version(
            NodeId::new(id).unwrap(),
            VersionId::new(version).unwrap(),
            1000.into(),
            1000.into(),
            person,
            PropertyMapBuilder::new().build(),
            false,
        )
        .unwrap();
    }
    hist.add_edge_version(
        EdgeId::new(10).unwrap(),
        VersionId::new(3).unwrap(),
        1000.into(),
        1000.into(),
        GLOBAL_INTERNER.intern("KNOWS").unwrap(),
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMapBuilder::new().build(),
        false,
    )
    .unwrap();
    (Arc::new(CurrentStorage::new()), Arc::new(RwLock::new(hist)))
}

/// The node ids that a one-hop traversal from `start` reaches at `at`.
fn temporal_hop_at(
    storages: &(Arc<CurrentStorage>, Arc<RwLock<HistoricalStorage>>),
    at: i64,
    start: u64,
    direction: Direction,
    label: Option<&str>,
) -> Vec<NodeId> {
    let seed = Node::new(
        NodeId::new(start).unwrap(),
        GLOBAL_INTERNER.intern("Person").unwrap(),
        PropertyMapBuilder::new().build(),
        VersionId::new(start).unwrap(),
    );
    let input = Box::new(MockIterator::from_results(vec![Ok(QueryRow::from_entity(
        EntityResult::Node(seed),
    ))]));
    let mut iter = TraversalIterator::new(
        input,
        direction,
        label.map(str::to_string).into_iter().collect(),
        1,
        1,
        Arc::clone(&storages.0),
        Arc::clone(&storages.1),
        Some((at.into(), at.into())),
    );
    let mut ids = Vec::new();
    while let Some(row) = iter.next() {
        ids.push(row.unwrap().entity.node_id().unwrap());
    }
    ids
}

/// [`temporal_hop_at`] at t=1500.
fn temporal_hop(
    storages: &(Arc<CurrentStorage>, Arc<RwLock<HistoricalStorage>>),
    start: u64,
    direction: Direction,
    label: Option<&str>,
) -> Vec<NodeId> {
    temporal_hop_at(storages, 1500, start, direction, label)
}

#[test]
fn temporal_traversal_uses_temporal_adjacency_index() {
    let s = temporal_traversal_storages(true);
    let (n1, n2) = (NodeId::new(1).unwrap(), NodeId::new(2).unwrap());
    assert_eq!(temporal_hop(&s, 1, Direction::Outgoing, None), [n2]);
    assert_eq!(
        temporal_hop(&s, 1, Direction::Outgoing, Some("KNOWS")),
        [n2]
    );
    assert_eq!(temporal_hop(&s, 2, Direction::Incoming, None), [n1]);
    assert_eq!(
        temporal_hop(&s, 2, Direction::Incoming, Some("KNOWS")),
        [n1]
    );
    assert_eq!(temporal_hop(&s, 2, Direction::Both, Some("KNOWS")), [n1]);
    assert_eq!(temporal_hop(&s, 1, Direction::Both, None), [n2]);
}

#[test]
fn temporal_traversal_filters_label_from_edge_version() {
    let s = temporal_traversal_storages(true);
    GLOBAL_INTERNER.intern("LIKES").unwrap();
    assert!(temporal_hop(&s, 1, Direction::Outgoing, Some("LIKES")).is_empty());
    assert!(temporal_hop(&s, 2, Direction::Incoming, Some("LIKES")).is_empty());
    let never = "label_never_interned_issue_3964";
    assert!(temporal_hop(&s, 1, Direction::Both, Some(never)).is_empty());
}

#[test]
fn temporal_traversal_without_index_reads_current_adjacency() {
    // No temporal adjacency index and no current edge: nothing is found.
    let s = temporal_traversal_storages(false);
    assert!(temporal_hop(&s, 1, Direction::Outgoing, None).is_empty());

    // The current edge is a candidate. Its history decides if it is visible.
    let current = Arc::new(CurrentStorage::new());
    let a = current
        .create_node("Person", PropertyMapBuilder::new().build())
        .unwrap();
    let b = current
        .create_node("Person", PropertyMapBuilder::new().build())
        .unwrap();
    let edge = current
        .create_edge(a, b, "KNOWS", PropertyMapBuilder::new().build())
        .unwrap();
    let mut hist = HistoricalStorage::new();
    let person = GLOBAL_INTERNER.intern("Person").unwrap();
    for (node, version) in [(a, 1), (b, 2)] {
        hist.add_node_version(
            node,
            VersionId::new(version).unwrap(),
            1000.into(),
            1000.into(),
            person,
            PropertyMapBuilder::new().build(),
            false,
        )
        .unwrap();
    }
    hist.add_edge_version(
        edge,
        VersionId::new(3).unwrap(),
        2000.into(),
        2000.into(),
        GLOBAL_INTERNER.intern("KNOWS").unwrap(),
        a,
        b,
        PropertyMapBuilder::new().build(),
        false,
    )
    .unwrap();
    let s = (current, Arc::new(RwLock::new(hist)));
    // At t=1500 the edge is not yet visible. At t=2500 it is.
    assert!(temporal_hop(&s, a.as_u64(), Direction::Outgoing, None).is_empty());
    assert_eq!(
        temporal_hop_at(&s, 2500, a.as_u64(), Direction::Outgoing, None),
        [b]
    );
}

/// An edge without an index entry (the per-node capacity is full) is still a
/// candidate through the current adjacency (Issue #3964).
#[test]
fn temporal_traversal_reads_current_adjacency_when_index_is_full() {
    use crate::index::temporal_adjacency::{TemporalAdjacencyConfig, TemporalAdjacencyIndex};

    let current = Arc::new(CurrentStorage::new());
    let a = current
        .create_node("Person", PropertyMapBuilder::new().build())
        .unwrap();
    let b = current
        .create_node("Person", PropertyMapBuilder::new().build())
        .unwrap();
    let edge = current
        .create_edge(a, b, "KNOWS", PropertyMapBuilder::new().build())
        .unwrap();
    let mut hist = HistoricalStorage::new();
    // A capacity of zero refuses every entry.
    hist.set_temporal_adjacency_index(Arc::new(TemporalAdjacencyIndex::new(
        TemporalAdjacencyConfig {
            max_entries_per_node: 0,
        },
    )));
    let person = GLOBAL_INTERNER.intern("Person").unwrap();
    for (node, version) in [(a, 1), (b, 2)] {
        hist.add_node_version(
            node,
            VersionId::new(version).unwrap(),
            1000.into(),
            1000.into(),
            person,
            PropertyMapBuilder::new().build(),
            false,
        )
        .unwrap();
    }
    hist.add_edge_version(
        edge,
        VersionId::new(3).unwrap(),
        1000.into(),
        1000.into(),
        GLOBAL_INTERNER.intern("KNOWS").unwrap(),
        a,
        b,
        PropertyMapBuilder::new().build(),
        false,
    )
    .unwrap();
    assert!(
        hist.get_outgoing_edges_at_time(a, 1500.into(), 1500.into())
            .is_empty()
    );
    let s = (current, Arc::new(RwLock::new(hist)));
    assert_eq!(temporal_hop(&s, a.as_u64(), Direction::Outgoing, None), [b]);
    assert_eq!(
        temporal_hop(&s, b.as_u64(), Direction::Incoming, Some("KNOWS")),
        [a]
    );
    assert_eq!(
        temporal_hop(&s, a.as_u64(), Direction::Both, Some("KNOWS")),
        [b]
    );
}

/// The same traversal with the temporal version index set. Then
/// `find_edge_version_at_time` uses the index, not the version chain.
#[test]
fn temporal_traversal_with_temporal_version_index() {
    let s = temporal_traversal_storages(true);
    {
        let mut hist = s.1.write();
        hist.set_temporal_indexes(Arc::new(crate::index::temporal::TemporalIndexes::new()));
        hist.rebuild_temporal_index_from_versions();
    }
    let (n1, n2) = (NodeId::new(1).unwrap(), NodeId::new(2).unwrap());
    assert_eq!(
        temporal_hop(&s, 1, Direction::Outgoing, Some("KNOWS")),
        [n2]
    );
    assert_eq!(temporal_hop(&s, 2, Direction::Incoming, None), [n1]);
    assert!(temporal_hop_at(&s, 500, 1, Direction::Outgoing, None).is_empty());
}

// ==================== FilterIterator resolved-key cache ====================

/// A key the interner has not seen when the filter is built is not cached, so
/// a row that carries it (written, and the key interned, after the filter was
/// built) still matches through the `PropertyMap::get` fallback.
#[test]
fn filter_key_interned_after_construction_still_matches() {
    let key = "bolt_resolved_keys_late_interned_key";
    assert!(GLOBAL_INTERNER.get_id(key).is_none());
    let filter = FilterIterator::new(Box::new(EmptyIterator), Predicate::eq(key, 7i64));
    assert!(filter.keys.0.is_empty());

    let props = PropertyMapBuilder::new().insert(key, 7i64).build();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        GLOBAL_INTERNER.intern("Person").unwrap(),
        props,
        VersionId::new(1).unwrap(),
    );
    assert!(filter.evaluate(&node, None));
}

/// Keys are collected once each from every leaf kind and through every
/// combinator, including the edge-scoped wrapper.
#[test]
fn resolved_keys_collect_dedup_through_combinators() {
    for k in ["rk_a", "rk_b", "rk_c", "rk_d"] {
        GLOBAL_INTERNER.intern(k).unwrap();
    }
    let predicate = Predicate::And(vec![
        Predicate::eq("rk_a", 1i64),
        Predicate::Or(vec![
            Predicate::Exists("rk_b".to_string()),
            Predicate::Not(Box::new(Predicate::NotExists("rk_a".to_string()))),
        ]),
        Predicate::EdgeScoped(Box::new(Predicate::gt("rk_c", 2i64))),
        Predicate::ne("rk_d", 3i64),
        Predicate::True,
    ]);
    let keys = ResolvedKeys::new(&predicate);
    let names: Vec<&str> = keys.0.iter().map(|(k, _)| &**k).collect();
    assert_eq!(names, ["rk_a", "rk_b", "rk_c", "rk_d"]);
    for (k, id) in &keys.0 {
        assert_eq!(GLOBAL_INTERNER.get_id(&**k), Some(*id));
    }
}

/// Past `MAX_KEYS`, the remaining keys are not cached and still evaluate
/// through the fallback lookup.
#[test]
fn resolved_keys_cap_falls_back_for_extra_keys() {
    let n = ResolvedKeys::MAX_KEYS + 2;
    let names: Vec<String> = (0..n).map(|i| format!("rk_cap_{i}")).collect();
    let mut builder = PropertyMapBuilder::new();
    for (i, k) in names.iter().enumerate() {
        builder = builder.insert(k.as_str(), i as i64);
    }
    let props = builder.build();
    let predicate = Predicate::And(
        names
            .iter()
            .enumerate()
            .map(|(i, k)| Predicate::eq(k.as_str(), i as i64))
            .collect(),
    );
    let filter = FilterIterator::new(Box::new(EmptyIterator), predicate);
    assert_eq!(filter.keys.0.len(), ResolvedKeys::MAX_KEYS);

    let node = Node::new(
        NodeId::new(1).unwrap(),
        GLOBAL_INTERNER.intern("Person").unwrap(),
        props,
        VersionId::new(1).unwrap(),
    );
    assert!(filter.evaluate(&node, None));

    let last = names.last().unwrap().as_str();
    let wrong = FilterIterator::new(
        Box::new(EmptyIterator),
        Predicate::And(vec![
            Predicate::eq(names[0].as_str(), 0i64),
            Predicate::eq(last, -1i64),
        ]),
    );
    assert!(!wrong.evaluate(&node, None));
}

// ==================== DeadlinePollIterator (Warden: deadline between operators) ==

#[test]
fn deadline_poll_past_deadline_errors_before_pulling() {
    let past = std::time::Instant::now() - std::time::Duration::from_millis(1);
    let counters = Arc::new(crate::query::limits::LimitCounters::default());
    let mut poll = DeadlinePollIterator::new(
        Box::new(PanicIfPulledIterator),
        DeadlinePoll::new(past, Some(Arc::clone(&counters))),
    );
    match poll.next() {
        Some(Err(crate::core::error::Error::Query(
            crate::core::error::QueryError::ResourceExhausted {
                dimension,
                retriable,
                ..
            },
        ))) => {
            assert_eq!(dimension, "wall_clock_timeout");
            assert!(retriable);
        }
        other => panic!("expected a wall-clock breach, got {other:?}"),
    }
    // Fused: no second error, no pull.
    assert!(poll.next().is_none());
    assert_eq!(counters.snapshot().wall_clock_timeout, 1);
}

#[test]
fn deadline_poll_passes_rows_before_the_deadline() {
    let future = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let inner = Box::new(MockIterator::from_results(resource_guard_test_rows(3)));
    let mut poll = DeadlinePollIterator::new(inner, DeadlinePoll::new(future, None));
    let mut rows = 0;
    while let Some(row) = poll.next() {
        row.expect("row before the deadline");
        rows += 1;
    }
    assert_eq!(rows, 3);
    assert_eq!(poll.size_hint().0, 0);
}

/// An inner breach passes through once and fuses both wrappers, so it is
/// counted once.
#[test]
fn inner_breach_fuses_outer_wrappers() {
    let past = std::time::Instant::now() - std::time::Duration::from_millis(1);
    let future = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let counters = Arc::new(crate::query::limits::LimitCounters::default());
    let inner = DeadlinePollIterator::new(
        Box::new(PanicIfPulledIterator),
        DeadlinePoll::new(past, Some(Arc::clone(&counters))),
    );
    let middle = DeadlinePollIterator::new(
        Box::new(inner),
        DeadlinePoll::new(future, Some(Arc::clone(&counters))),
    );
    let mut guard = ResourceGuardIterator::new(
        Box::new(middle),
        crate::query::limits::QueryResourceLimits {
            deadline: Some(future),
            max_rows: None,
            max_memory_bytes: None,
        },
        Some(Arc::clone(&counters)),
    );
    assert!(matches!(guard.next(), Some(Err(_))));
    assert!(guard.next().is_none());
    assert_eq!(counters.snapshot().wall_clock_timeout, 1);
}

/// A `Filter` that keeps nothing polls the deadline in its own loop and
/// reports the breach once.
#[test]
fn filter_polls_the_deadline_while_it_discards() {
    let past = std::time::Instant::now() - std::time::Duration::from_millis(1);
    let counters = Arc::new(crate::query::limits::LimitCounters::default());
    let mut filter = FilterIterator::new(
        Box::new(PanicIfPulledIterator),
        Predicate::eq("missing", 1i64),
    )
    .with_deadline_poll(Some(DeadlinePoll::new(past, Some(Arc::clone(&counters)))));
    assert!(matches!(filter.next(), Some(Err(_))));
    assert!(filter.next().is_none());
    assert_eq!(counters.snapshot().wall_clock_timeout, 1);
}

/// Reference BFS for [`traversal_reuses_neighbor_buffer_across_expansions`]:
/// the nodes first reached at a depth in `1..=max_depth` from `start`.
fn reference_reach(
    edges: &[(usize, usize, &str)],
    start: usize,
    max_depth: usize,
    direction: Direction,
    label: Option<&str>,
) -> Vec<usize> {
    let mut seen = std::collections::BTreeSet::from([start]);
    let mut frontier = vec![start];
    let mut reached = Vec::new();
    for _ in 0..max_depth {
        let mut next = Vec::new();
        for &node in &frontier {
            for &(src, dst, edge_label) in edges {
                if label.is_some_and(|l| l != edge_label) {
                    continue;
                }
                let out = matches!(direction, Direction::Outgoing | Direction::Both);
                let inc = matches!(direction, Direction::Incoming | Direction::Both);
                for far in [
                    (out && src == node).then_some(dst),
                    (inc && dst == node).then_some(src),
                ]
                .into_iter()
                .flatten()
                {
                    if seen.insert(far) {
                        next.push(far);
                        reached.push(far);
                    }
                }
            }
        }
        frontier = next;
    }
    reached.sort_unstable();
    reached
}

/// A traversal expands nodes of very different degrees (a hub of 12, then
/// nodes of 0 to 3) through one `TraversalIterator`. Every hop must list only
/// that node's own neighbors: a reused neighbor buffer must not carry pairs
/// from an earlier, larger expansion into a later one.
#[test]
fn traversal_reuses_neighbor_buffer_across_expansions() {
    let db = crate::AletheiaDB::new().unwrap();
    let ids: Vec<NodeId> = (0..40)
        .map(|i| {
            let label = if i == 0 { "Hub" } else { "P" };
            db.create_node(
                label,
                PropertyMapBuilder::new().insert("i", i as i64).build(),
            )
            .unwrap()
        })
        .collect();
    let mut edges: Vec<(usize, usize, &str)> = (1..=12).map(|t| (0, t, "KNOWS")).collect();
    for i in 1..40 {
        for k in 0..(i % 4) {
            let dst = (i * 7 + k * 11 + 3) % 40;
            let label = if (i + k) % 3 == 0 { "LIKES" } else { "KNOWS" };
            edges.push((i, dst, label));
        }
    }
    for &(src, dst, label) in &edges {
        db.create_edge(ids[src], ids[dst], label, PropertyMapBuilder::new().build())
            .unwrap();
    }

    for (arrow, direction) in [
        (("-", "->"), Direction::Outgoing),
        (("<-", "-"), Direction::Incoming),
        (("-", "-"), Direction::Both),
    ] {
        for label in [Some("KNOWS"), None] {
            let rel = label.map_or_else(|| "*1..3".to_string(), |l| format!(":{l}*1..3"));
            let query = format!("MATCH (n:Hub){}[{rel}]{}(m) RETURN m", arrow.0, arrow.1);
            let rows = db.execute_aql(&query).unwrap().collect_all().unwrap();
            let mut got: Vec<usize> = rows
                .iter()
                .map(|row| {
                    let id = row.entity.node_id().unwrap();
                    ids.iter().position(|n| *n == id).unwrap()
                })
                .collect();
            got.sort_unstable();
            let want = reference_reach(&edges, 0, 3, direction, label);
            assert_eq!(got, want, "{query}");
        }
    }
}
