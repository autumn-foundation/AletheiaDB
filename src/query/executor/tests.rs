use super::*;
use crate::core::id::NodeId;
use crate::core::property::PropertyMapBuilder;
use crate::core::version::AnchorConfig;
use crate::index::vector::DistanceMetric;
use crate::index::vector::hnsw::HnswConfig;
use crate::query::planner::physical::PhysicalOp;

fn create_test_storage() -> (Arc<CurrentStorage>, Arc<RwLock<HistoricalStorage>>) {
    let current = Arc::new(CurrentStorage::new());
    let historical = Arc::new(RwLock::new(HistoricalStorage::with_config(
        AnchorConfig::default(),
    )));
    (current, historical)
}

fn create_test_storage_with_data() -> (
    Arc<CurrentStorage>,
    Arc<RwLock<HistoricalStorage>>,
    NodeId,
    NodeId,
) {
    let current = Arc::new(CurrentStorage::new());
    let historical = Arc::new(RwLock::new(HistoricalStorage::with_config(
        AnchorConfig::default(),
    )));

    // Enable vector index
    current
        .enable_vector_index("embedding", HnswConfig::new(4, DistanceMetric::Cosine))
        .unwrap();

    // Create test nodes
    let alice_props = PropertyMapBuilder::new()
        .insert("name", "Alice")
        .insert_vector("embedding", &[1.0f32, 0.0, 0.0, 0.0])
        .build();
    let alice = current.create_node("Person", alice_props.clone()).unwrap();

    let bob_props = PropertyMapBuilder::new()
        .insert("name", "Bob")
        .insert_vector("embedding", &[0.9f32, 0.1, 0.0, 0.0])
        .build();
    let bob = current.create_node("Person", bob_props.clone()).unwrap();

    // Create edge
    current
        .create_edge(alice, bob, "KNOWS", PropertyMapBuilder::new().build())
        .unwrap();

    // Add versions to historical storage (needed for temporal queries)
    use crate::core::temporal::time;
    let now = time::now();
    let alice_label = crate::core::interning::GLOBAL_INTERNER
        .intern("Person")
        .unwrap();
    let bob_label = alice_label;
    {
        let mut hist = historical.write();
        hist.add_node_version(
            alice,
            crate::core::id::VersionId::new(1).unwrap(),
            now,
            now,
            alice_label,
            alice_props,
            false, // not a tombstone
        )
        .unwrap();
        hist.add_node_version(
            bob,
            crate::core::id::VersionId::new(2).unwrap(),
            now,
            now,
            bob_label,
            bob_props,
            false, // not a tombstone
        )
        .unwrap();
    }

    (current, historical, alice, bob)
}

#[test]
fn test_execution_config_default() {
    let config = ExecutionConfig::default();

    assert_eq!(config.max_buffer_size, 10_000);
    assert!(!config.parallel);
    assert_eq!(config.timeout_ms, 0);
}

#[test]
fn test_execution_config_custom() {
    let config = ExecutionConfig {
        max_buffer_size: 1000,
        parallel: true,
        timeout_ms: 5000,
        ..ExecutionConfig::default()
    };

    assert_eq!(config.max_buffer_size, 1000);
    assert!(config.parallel);
    assert_eq!(config.timeout_ms, 5000);
}

#[test]
fn test_executor_new() {
    let (current, historical) = create_test_storage();
    let executor = QueryExecutor::new(current, historical);

    // Just verify it was created
    assert_eq!(executor.config.max_buffer_size, 10_000);
}

#[test]
fn test_executor_with_config() {
    let (current, historical) = create_test_storage();
    let config = ExecutionConfig {
        max_buffer_size: 500,
        parallel: true,
        timeout_ms: 1000,
        ..ExecutionConfig::default()
    };
    let executor = QueryExecutor::with_config(current, historical, config);

    assert_eq!(executor.config.max_buffer_size, 500);
    assert!(executor.config.parallel);
}

#[test]
fn test_execute_node_lookup() {
    let (current, historical, alice, _bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    let plan = PhysicalPlan {
        root: PhysicalOp::NodeLookup {
            node_ids: vec![alice],
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].entity.node_id(), Some(alice));
}

#[test]
fn test_execute_node_scan() {
    let (current, historical, _alice, _bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    let plan = PhysicalPlan {
        root: PhysicalOp::NodeScan {
            label: Some("Person".to_string()),
            estimated_rows: 100,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 2); // Alice and Bob
}

// ==================== Per-query resource limits (Issue #3368 engine
// lane) wiring: ExecutionConfig.limits -> QueryExecutor::execute ====

fn scan_person_plan() -> PhysicalPlan {
    PhysicalPlan {
        root: PhysicalOp::NodeScan {
            label: Some("Person".to_string()),
            estimated_rows: 100,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    }
}

#[test]
fn execute_with_unlimited_config_is_unaffected() {
    let (current, historical, _alice, _bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    let results = executor
        .execute(scan_person_plan())
        .expect("execution failed");
    let rows = results.collect_all().expect("collection failed");
    assert_eq!(rows.len(), 2);
}

#[test]
fn execute_installs_row_guard_when_limits_configured() {
    let (current, historical, _alice, _bob) = create_test_storage_with_data();
    let limits = crate::query::limits::QueryResourceLimits {
        max_rows: Some(1),
        ..crate::query::limits::QueryResourceLimits::unlimited()
    };
    let config = ExecutionConfig {
        limits,
        ..ExecutionConfig::default()
    };
    let executor = QueryExecutor::with_config(current, historical, config);

    let results = executor
        .execute(scan_person_plan())
        .expect("execution failed");
    let err = results
        .collect_all()
        .expect_err("row cap of 1 over 2 matching nodes must fail");
    match err {
        crate::core::error::Error::Query(crate::core::error::QueryError::ResourceExhausted {
            dimension,
            retriable,
            ..
        }) => {
            assert_eq!(dimension, "result_rows");
            assert!(!retriable);
        }
        other => panic!("expected ResourceExhausted, got {other:?}"),
    }
}

#[test]
fn execute_installs_timeout_guard_when_deadline_already_passed() {
    let (current, historical, _alice, _bob) = create_test_storage_with_data();
    let limits = crate::query::limits::QueryResourceLimits {
        deadline: Some(std::time::Instant::now() - std::time::Duration::from_secs(1)),
        ..crate::query::limits::QueryResourceLimits::unlimited()
    };
    let config = ExecutionConfig {
        limits,
        ..ExecutionConfig::default()
    };
    let executor = QueryExecutor::with_config(current, historical, config);

    let results = executor
        .execute(scan_person_plan())
        .expect("execution failed");
    let err = results
        .collect_all()
        .expect_err("a deadline already in the past must fail immediately");
    match err {
        crate::core::error::Error::Query(crate::core::error::QueryError::ResourceExhausted {
            dimension,
            retriable,
            ..
        }) => {
            assert_eq!(dimension, "wall_clock_timeout");
            assert!(retriable);
        }
        other => panic!("expected ResourceExhausted, got {other:?}"),
    }
}

#[test]
fn execute_profiled_also_honors_limits() {
    let (current, historical, _alice, _bob) = create_test_storage_with_data();
    let limits = crate::query::limits::QueryResourceLimits {
        max_rows: Some(1),
        ..crate::query::limits::QueryResourceLimits::unlimited()
    };
    let config = ExecutionConfig {
        limits,
        ..ExecutionConfig::default()
    };
    let executor = QueryExecutor::with_config(current, historical, config);

    let (results, _registry) = executor
        .execute_profiled(&scan_person_plan())
        .expect("execution failed");
    let err = results
        .collect_all()
        .expect_err("row cap of 1 over 2 matching nodes must fail");
    assert!(matches!(
        err,
        crate::core::error::Error::Query(crate::core::error::QueryError::ResourceExhausted { .. })
    ));
}

#[test]
fn test_execute_hnsw_search() {
    let (current, historical, _alice, _bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    let plan = PhysicalPlan {
        root: PhysicalOp::HnswSearch {
            embedding: vec![1.0f32, 0.0, 0.0, 0.0].into(),
            k: 2,
            label_filter: None,
            property_key: None,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 2);
}

#[test]
fn test_execute_hnsw_search_with_label() {
    let (current, historical, _alice, _bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    let plan = PhysicalPlan {
        root: PhysicalOp::HnswSearch {
            embedding: vec![1.0f32, 0.0, 0.0, 0.0].into(),
            k: 2,
            label_filter: Some("Person".to_string()),
            property_key: None,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 2);
}

/// A label search finds `k` nodes of a label that is rare among the nearest
/// nodes, also when only the index can compute the metric.
#[test]
fn a_labelled_hnsw_search_finds_a_rare_label() {
    for metric in [
        DistanceMetric::Cosine,
        DistanceMetric::Euclidean,
        DistanceMetric::Haversine,
    ] {
        let (current, historical) = create_test_storage();
        current
            .enable_vector_index("embedding", HnswConfig::new(2, metric))
            .unwrap();
        let add = |label: &str, v: [f32; 2]| {
            let props = PropertyMapBuilder::new()
                .insert_vector("embedding", &v)
                .build();
            current.create_node(label, props).unwrap()
        };
        for i in 0..200u8 {
            add("RareLabelNoise", [1.0, f32::from(i) * 0.0005]);
        }
        let far = add("RareLabel", [0.6, 0.8]);
        let near = add("RareLabel", [0.8, 0.6]);

        let executor = QueryExecutor::new(current, historical);
        let search = |label: &str, k| {
            let plan = PhysicalPlan {
                root: PhysicalOp::HnswSearch {
                    embedding: vec![1.0f32, 0.0].into(),
                    k,
                    label_filter: Some(label.to_string()),
                    property_key: None,
                },
                estimated_cost: Default::default(),
                temporal_context: None,
                parallel: false,
                include_provenance: false,
            };
            let rows = executor.execute(plan).unwrap().collect_all().unwrap();
            rows.iter()
                .map(|row| row.entity.as_node().unwrap().id)
                .collect::<Vec<_>>()
        };
        assert_eq!(search("RareLabel", 1), [near], "{metric:?}");
        assert_eq!(search("RareLabel", 3), [near, far], "{metric:?}");
        assert!(search("RareLabelMissing", 3).is_empty(), "{metric:?}");
    }
}

#[test]
fn test_execute_indexed_traversal() {
    let (current, historical, alice, bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    let plan = PhysicalPlan {
        root: PhysicalOp::IndexedTraversal {
            input: Box::new(PhysicalOp::NodeLookup {
                node_ids: vec![alice],
            }),
            direction: crate::query::ir::Direction::Outgoing,
            labels: vec!["KNOWS".to_string()],
            min_depth: 1,
            depth: 1,
            temporal_context: None,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].entity.node_id(), Some(bob));
}

#[test]
fn test_execute_filter() {
    let (current, historical, alice, _bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    let plan = PhysicalPlan {
        root: PhysicalOp::Filter {
            input: Box::new(PhysicalOp::NodeScan {
                label: Some("Person".to_string()),
                estimated_rows: 100,
            }),
            predicate: crate::query::Predicate::eq("name", "Alice"),
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].entity.node_id(), Some(alice));
}

#[test]
fn test_execute_vector_rerank() {
    let (current, historical, alice, bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    let plan = PhysicalPlan {
        root: PhysicalOp::VectorRerank {
            input: Box::new(PhysicalOp::NodeScan {
                label: Some("Person".to_string()),
                estimated_rows: 100,
            }),
            embedding: vec![1.0f32, 0.0, 0.0, 0.0].into(),
            k: 2,
            property_key: None,
            metric: crate::core::vector::DistanceMetric::Cosine,
            threshold: None,
            score_alias: None,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 2);
    // Alice should be first (exact match)
    assert_eq!(rows[0].entity.node_id(), Some(alice));
    assert_eq!(rows[1].entity.node_id(), Some(bob));
}

#[test]
fn test_execute_limit() {
    let (current, historical, _alice, _bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    let plan = PhysicalPlan {
        root: PhysicalOp::Limit {
            input: Box::new(PhysicalOp::NodeScan {
                label: Some("Person".to_string()),
                estimated_rows: 100,
            }),
            count: 1,
            offset: 0,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 1);
}

#[test]
fn test_execute_limit_with_offset() {
    let (current, historical, _alice, _bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    let plan = PhysicalPlan {
        root: PhysicalOp::Limit {
            input: Box::new(PhysicalOp::NodeScan {
                label: Some("Person".to_string()),
                estimated_rows: 100,
            }),
            count: 10,
            offset: 1,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 1); // Skipped 1, only 1 remaining
}

#[test]
fn test_execute_empty() {
    let (current, historical) = create_test_storage();
    let executor = QueryExecutor::new(current, historical);

    let plan = PhysicalPlan {
        root: PhysicalOp::Empty,
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert!(rows.is_empty());
}

#[test]
fn test_subtree_yields_edges_detects_edge_rooted_streams() {
    use crate::query::ir::{Predicate, SortKey};
    // Bare EdgeScan is an edge stream.
    let edge_scan = PhysicalOp::EdgeScan {
        edge_type: None,
        estimated_rows: 0,
    };
    assert!(subtree_yields_edges(&edge_scan));
    let now = crate::core::temporal::time::now();
    let temporal_edge_scan = PhysicalOp::TemporalEdgeScan {
        edge_type: None,
        read_time: ReadTime::At {
            valid_time: now,
            transaction_time: now,
        },
    };
    assert!(subtree_yields_edges(&temporal_edge_scan));
    // The namespace scope wraps it, like every other scan.
    assert!(is_scoped_source_leaf(&temporal_edge_scan));

    // Filter/Sort/Limit over an EdgeScan preserve the edge typing.
    let filtered = PhysicalOp::Filter {
        input: Box::new(PhysicalOp::EdgeScan {
            edge_type: None,
            estimated_rows: 0,
        }),
        predicate: Predicate::True,
    };
    let sorted_over_filter = PhysicalOp::Sort {
        input: Box::new(filtered),
        keys: vec![(SortKey::Property("since".to_string()), true)],
    };
    assert!(subtree_yields_edges(&sorted_over_filter));

    // A NodeScan-rooted stream (the AQL/Cypher shape) is NOT edge-typed.
    let node_scan = PhysicalOp::NodeScan {
        label: None,
        estimated_rows: 0,
    };
    assert!(!subtree_yields_edges(&node_scan));
    let filter_over_nodes = PhysicalOp::Filter {
        input: Box::new(PhysicalOp::NodeScan {
            label: None,
            estimated_rows: 0,
        }),
        predicate: Predicate::True,
    };
    assert!(!subtree_yields_edges(&filter_over_nodes));
}

#[test]
fn test_plan_needs_edge_binding_detects_edge_var_references() {
    use crate::query::ir::{Direction, Predicate, PredicateValue, SortKey};

    let traversal = |input: PhysicalOp| PhysicalOp::IndexedTraversal {
        input: Box::new(input),
        direction: Direction::Outgoing,
        labels: vec!["KNOWS".to_string()],
        min_depth: 1,
        depth: 1,
        temporal_context: None,
    };
    let node_scan = || PhysicalOp::NodeScan {
        label: Some("Person".to_string()),
        estimated_rows: 0,
    };

    // Filter carrying an `EdgeScoped` leaf above a traversal -> needs binding.
    let edge_where = PhysicalOp::Filter {
        input: Box::new(traversal(node_scan())),
        predicate: Predicate::EdgeScoped(Box::new(Predicate::Gt {
            key: "since".to_string(),
            value: PredicateValue::Int(2020),
        })),
    };
    assert!(plan_needs_edge_binding(&edge_where));

    // Sort with an `EdgeProperty` key (even nested under a Project) -> needs binding.
    let edge_order = PhysicalOp::Sort {
        input: Box::new(PhysicalOp::Project {
            input: Box::new(traversal(node_scan())),
            properties: vec!["name".to_string()],
        }),
        keys: vec![(SortKey::EdgeProperty("since".to_string()), false)],
    };
    assert!(plan_needs_edge_binding(&edge_order));

    // A node-only WHERE + ORDER BY over the same traversal -> no binding.
    let node_only = PhysicalOp::Sort {
        input: Box::new(PhysicalOp::Filter {
            input: Box::new(traversal(node_scan())),
            predicate: Predicate::Gt {
                key: "age".to_string(),
                value: PredicateValue::Int(18),
            },
        }),
        keys: vec![(SortKey::Property("age".to_string()), false)],
    };
    assert!(!plan_needs_edge_binding(&node_only));

    // A bare traversal references no edge var.
    assert!(!plan_needs_edge_binding(&traversal(node_scan())));
}

#[test]
fn test_row_needs_builds_paths_only_when_a_reader_sees_them() {
    use crate::query::ir::{
        AlignNodeSource, AlignParticipant, Direction, Predicate, TemporalAlignSpec,
    };
    use crate::query::planner::physical::PhysicalPlan;
    use crate::query::temporal_join::AlignMode;

    let traversal = |input: PhysicalOp| PhysicalOp::IndexedTraversal {
        input: Box::new(input),
        direction: Direction::Outgoing,
        labels: vec!["KNOWS".to_string()],
        min_depth: 1,
        depth: 2,
        temporal_context: None,
    };
    let node_scan = || PhysicalOp::NodeScan {
        label: Some("Person".to_string()),
        estimated_rows: 0,
    };
    let plan = |root: PhysicalOp, include_provenance: bool| PhysicalPlan {
        root,
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance,
    };

    // A traversal under a WHERE: nothing reads the path, and the top of the
    // plan drops it without provenance.
    let filtered = || PhysicalOp::Filter {
        input: Box::new(traversal(traversal(node_scan()))),
        predicate: Predicate::True,
    };
    let needs = RowNeeds::of(&plan(filtered(), false));
    assert!(!needs.paths);
    assert!(!needs.bind_edge);
    assert!(!plan_reads_paths(&filtered()));

    // With provenance the caller sees the path.
    assert!(RowNeeds::of(&plan(filtered(), true)).paths);

    // A temporal align reads path positions, wherever it sits.
    let align = PhysicalOp::Limit {
        input: Box::new(PhysicalOp::TemporalAlign {
            input: Box::new(traversal(node_scan())),
            spec: TemporalAlignSpec {
                mode: AlignMode::Events,
                driver_index: 0,
                range_start_micros: 0,
                range_end_micros: 1,
                as_of_system_time: 1.into(),
                participants: vec![AlignParticipant {
                    var: "a".to_string(),
                    node_source: AlignNodeSource::PathIndex(0),
                    edge_gate_path_index: None,
                }],
                output_items: Vec::new(),
            },
        }),
        offset: 0,
        count: 10,
    };
    assert!(plan_reads_paths(&align));
    assert!(RowNeeds::of(&plan(align, false)).paths);

    // Either branch of a binary operator counts.
    let union = PhysicalOp::Union {
        left: Box::new(node_scan()),
        right: Box::new(filtered()),
    };
    assert!(!plan_reads_paths(&union));
}

/// Planner-invariant guard (Issue #3622 review fix): every `Filter`/`Sort`
/// node in the physical plan for a SQL `FROM edges WHERE ... ORDER BY ...`
/// query must root an `EdgeScan` stream (through only row-preserving unary
/// ops), so `edge_mode` engages and edge properties are actually evaluated.
///
/// If a future optimization inserts a non-whitelisted physical op between a
/// `Filter`/`Sort` and its rooting `EdgeScan`, `subtree_yields_edges` would
/// return `false`, `edge_mode` would silently turn off, and the lane would
/// return ALL edges (pass-through) instead of the filtered/sorted set. This
/// test fails LOUDLY in CI rather than letting that regress silently.
#[cfg(feature = "sql")]
#[test]
fn sql_edge_plan_filter_sort_subtrees_stay_edge_typed() {
    use crate::query::planner::{QueryPlanner, Statistics};
    use crate::sql::parse_sql;

    // Walk the plan, asserting Filter/Sort subtrees are edge-typed and
    // counting them so the assertion is not vacuous.
    fn walk(op: &PhysicalOp, filters: &mut usize, sorts: &mut usize) {
        match op {
            PhysicalOp::Filter { input, .. } => {
                *filters += 1;
                assert!(
                    subtree_yields_edges(input),
                    "Filter over SQL `FROM edges` must root an edge stream; \
                         a non-whitelisted op broke the invariant: {input:?}"
                );
            }
            PhysicalOp::Sort { input, .. } => {
                *sorts += 1;
                assert!(
                    subtree_yields_edges(input),
                    "Sort over SQL `FROM edges` must root an edge stream; \
                         a non-whitelisted op broke the invariant: {input:?}"
                );
            }
            _ => {}
        }
        match op {
            PhysicalOp::Filter { input, .. }
            | PhysicalOp::Sort { input, .. }
            | PhysicalOp::Limit { input, .. }
            | PhysicalOp::Project { input, .. }
            | PhysicalOp::Distinct { input, .. }
            | PhysicalOp::VectorRerank { input, .. } => walk(input, filters, sorts),
            _ => {}
        }
    }

    let query = parse_sql("SELECT * FROM edges WHERE since > 2020 ORDER BY since DESC LIMIT 5")
        .expect("parse edge SQL");
    let planner = QueryPlanner::new(
        Arc::new(Statistics::default()),
        Arc::new(CurrentStorage::new()),
    );
    let plan = planner.plan(query).expect("plan edge SQL");

    let (mut filters, mut sorts) = (0usize, 0usize);
    walk(&plan.root, &mut filters, &mut sorts);
    assert!(
        filters >= 1 && sorts >= 1,
        "the edge WHERE+ORDER BY plan must contain a Filter and a Sort \
             (found {filters} filters, {sorts} sorts) -- otherwise the guard is vacuous"
    );
}

/// AQL/Cypher edge-touching regression (Issue #3622 review fix): an AQL
/// traversal over `KNOWS` edges (a) returns the correct target nodes AND
/// (b) never lowers to `QueryOp::ScanEdges` -- the ONLY logical op that
/// becomes the physical `EdgeScan` that `subtree_yields_edges` keys
/// `edge_mode` on. So `edge_mode` can never engage for AQL/Cypher and
/// behavior is identical to trunk. This is the executable end-to-end
/// counterpart to the synthetic `subtree_yields_edges` unit assertion.
#[test]
fn aql_edge_traversal_never_enters_edge_mode() {
    use crate::core::property::PropertyValue;
    use crate::query::ir::QueryOp;
    use crate::query::parse_query;

    let db = crate::AletheiaDB::new().expect("create db");
    let alice = db
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Alice").build(),
        )
        .expect("alice");
    let bob = db
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Bob").build(),
        )
        .expect("bob");
    let carol = db
        .create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Carol").build(),
        )
        .expect("carol");
    db.create_edge(
        alice,
        bob,
        "KNOWS",
        PropertyMapBuilder::new().insert("since", 2020).build(),
    )
    .expect("edge alice->bob");
    db.create_edge(
        bob,
        carol,
        "KNOWS",
        PropertyMapBuilder::new().insert("since", 2021).build(),
    )
    .expect("edge bob->carol");

    let query = parse_query("MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN b").expect("parse AQL");
    // (b) No `ScanEdges` => the physical plan has no `EdgeScan` => `edge_mode`
    // stays off. If AQL/Cypher ever started sharing the SQL edge scan, this
    // fails loudly before any silent semantic drift.
    assert!(
        !query
            .ops
            .iter()
            .any(|op| matches!(op, QueryOp::ScanEdges { .. })),
        "AQL traversal must not emit ScanEdges (would wrongly enable edge_mode)"
    );

    // (a) Correct target nodes end-to-end (Alice->Bob, Bob->Carol).
    let rows = db
        .execute_query(query)
        .expect("execute AQL")
        .collect_all()
        .expect("collect rows");
    let mut names: Vec<String> = rows
        .iter()
        .filter_map(|r| r.entity.as_node())
        .filter_map(|n| match n.get_property("name") {
            Some(PropertyValue::String(s)) => Some(s.to_string()),
            _ => None,
        })
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec!["Bob".to_string(), "Carol".to_string()],
        "AQL KNOWS traversal must return the correct target nodes (trunk behavior)"
    );
}

#[test]
fn test_execute_temporal_node_lookup() {
    let (current, historical, alice, _bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    let now = crate::core::temporal::time::now();
    let plan = PhysicalPlan {
        root: PhysicalOp::TemporalNodeLookup {
            node_ids: vec![alice],
            valid_time: now,
            transaction_time: now,
            use_batch: false,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    // This will return empty since there's no historical data yet
    // but it exercises the code path
    let results = executor.execute(plan).expect("Execution failed");
    let _rows: Vec<_> = results.collect_all().expect("Collection failed");
    // Result may be empty or have current data depending on implementation
}

#[test]
fn test_execute_nested_operations() {
    let (current, historical, alice, bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    // Traverse -> Filter -> Limit
    let plan = PhysicalPlan {
        root: PhysicalOp::Limit {
            input: Box::new(PhysicalOp::Filter {
                input: Box::new(PhysicalOp::IndexedTraversal {
                    input: Box::new(PhysicalOp::NodeLookup {
                        node_ids: vec![alice],
                    }),
                    direction: crate::query::ir::Direction::Outgoing,
                    labels: vec!["KNOWS".to_string()],
                    min_depth: 1,
                    depth: 1,
                    temporal_context: None,
                }),
                predicate: crate::query::Predicate::eq("name", "Bob"),
            }),
            count: 10,
            offset: 0,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].entity.node_id(), Some(bob));
}

// ==================== Profiling (PROFILE) Tests ====================

#[test]
fn test_execute_profiled_records_per_operator_rows() {
    let (current, historical, alice, bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    // Limit (count well above input) over a NodeLookup of two ids, so both
    // operators forward both rows.
    let plan = PhysicalPlan {
        root: PhysicalOp::Limit {
            input: Box::new(PhysicalOp::NodeLookup {
                node_ids: vec![alice, bob],
            }),
            count: 100,
            offset: 0,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let (results, registry) = executor
        .execute_profiled(&plan)
        .expect("Profiled execution failed");

    // The registry is seeded in plan-tree pre-order: [Limit, NodeLookup].
    assert_eq!(registry.len(), 2);
    assert_eq!(registry[0].op_name(), "Limit");
    assert_eq!(registry[0].depth(), 0);
    assert_eq!(registry[1].op_name(), "NodeLookup");
    assert_eq!(registry[1].depth(), 1);

    // Stats are only meaningful after the (lazy) stream is drained.
    assert_eq!(
        registry[0].actual_rows(),
        0,
        "no rows counted before draining"
    );

    let rows: Vec<_> = results.collect_all().expect("Collection failed");
    assert_eq!(rows.len(), 2);

    // Both operators emitted the two rows.
    assert_eq!(registry[1].actual_rows(), 2, "NodeLookup emitted 2 rows");
    assert_eq!(registry[0].actual_rows(), 2, "Limit forwarded 2 rows");
}

#[test]
fn test_execute_profiled_annotations_align_with_explain() {
    let (current, historical, alice, _bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    let plan = PhysicalPlan {
        root: PhysicalOp::Limit {
            input: Box::new(PhysicalOp::NodeLookup {
                node_ids: vec![alice],
            }),
            count: 10,
            offset: 0,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let (results, registry) = executor
        .execute_profiled(&plan)
        .expect("Profiled execution failed");
    let _ = results.collect_all().expect("Collection failed");

    // Feed the per-operator annotations back into the plan renderer and
    // confirm each operator line carries its own stats, in order.
    let annotations: Vec<String> = registry.iter().map(|p| p.annotation()).collect();
    let explained = plan.explain_annotated(&annotations);
    let lines: Vec<&str> = explained.lines().collect();
    // Header + 2 operator lines.
    assert_eq!(lines.len(), 3);
    assert!(lines[1].contains("Limit"));
    assert!(lines[1].contains("actual rows: 1"));
    assert!(lines[2].contains("NodeLookup"));
    assert!(lines[2].contains("actual rows: 1"));
}

// ==================== SimilarTo Tests ====================

#[test]
fn test_similar_to_node_execution() {
    use crate::core::PropertyMapBuilder;
    use crate::index::vector::{DistanceMetric, HnswConfig};

    let (storage, historical) = create_test_storage();
    let executor = QueryExecutor::new(Arc::clone(&storage), historical);

    // Enable vector index first
    storage
        .enable_vector_index("embedding", HnswConfig::new(3, DistanceMetric::Cosine))
        .unwrap();

    // Create test nodes with embeddings
    let embedding1 = vec![1.0, 0.0, 0.0];
    let embedding2 = vec![0.9, 0.1, 0.0]; // Similar to embedding1
    let embedding3 = vec![0.0, 1.0, 0.0]; // Different from embedding1

    let node1 = storage
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert("title", "Doc1")
                .insert_vector("embedding", &embedding1)
                .build(),
        )
        .unwrap();

    let node2 = storage
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert("title", "Doc2")
                .insert_vector("embedding", &embedding2)
                .build(),
        )
        .unwrap();

    let _node3 = storage
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert("title", "Doc3")
                .insert_vector("embedding", &embedding3)
                .build(),
        )
        .unwrap();

    // Execute SimilarTo query
    let plan = PhysicalPlan {
        root: PhysicalOp::SimilarToNode {
            source_node: node1,
            property_key: "embedding".to_string(),
            k: 5,
            label_filter: None,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    // Should find node2 as most similar (excluding node1 itself)
    assert!(!rows.is_empty());
    assert_eq!(rows[0].entity.node_id(), Some(node2));
}

#[test]
fn test_similar_to_with_label_filter() {
    use crate::core::PropertyMapBuilder;
    use crate::index::vector::{DistanceMetric, HnswConfig};

    let (storage, historical) = create_test_storage();
    let executor = QueryExecutor::new(Arc::clone(&storage), historical);

    // Enable vector index first
    storage
        .enable_vector_index("embedding", HnswConfig::new(3, DistanceMetric::Cosine))
        .unwrap();

    let embedding = vec![1.0, 0.0, 0.0];

    let node1 = storage
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &embedding)
                .build(),
        )
        .unwrap();

    // Create similar node with different label
    let _node2 = storage
        .create_node(
            "Other",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[0.9, 0.1, 0.0])
                .build(),
        )
        .unwrap();

    // Create similar node with same label
    let node3 = storage
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[0.95, 0.05, 0.0])
                .build(),
        )
        .unwrap();

    let plan = PhysicalPlan {
        root: PhysicalOp::SimilarToNode {
            source_node: node1,
            property_key: "embedding".to_string(),
            k: 5,
            label_filter: Some("Doc".to_string()),
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    // Should only find node3 (Doc label), not node2 (Other label)
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].entity.node_id(), Some(node3));
}

#[test]
fn test_similar_to_source_node_not_found() {
    use crate::index::vector::{DistanceMetric, HnswConfig};

    let (storage, historical) = create_test_storage();

    // Enable vector index so we can test the "node not found" error
    storage
        .enable_vector_index("embedding", HnswConfig::new(3, DistanceMetric::Cosine))
        .unwrap();

    let executor = QueryExecutor::new(storage, historical);

    let nonexistent_node = NodeId::new(9999).unwrap();

    let plan = PhysicalPlan {
        root: PhysicalOp::SimilarToNode {
            source_node: nonexistent_node,
            property_key: "embedding".to_string(),
            k: 5,
            label_filter: None,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let result = executor.execute(plan);
    assert!(result.is_err());
    if let Err(e) = result {
        assert!(e.to_string().contains("Source node"));
    }
}

#[test]
fn test_similar_to_missing_vector_property() {
    use crate::core::PropertyMapBuilder;
    use crate::index::vector::{DistanceMetric, HnswConfig};

    let (storage, historical) = create_test_storage();
    let executor = QueryExecutor::new(Arc::clone(&storage), historical);

    // Enable vector index so we can test the "missing property" error
    storage
        .enable_vector_index("embedding", HnswConfig::new(3, DistanceMetric::Cosine))
        .unwrap();

    // Create node without vector property
    let node = storage
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert("title", "No embedding")
                .build(),
        )
        .unwrap();

    let plan = PhysicalPlan {
        root: PhysicalOp::SimilarToNode {
            source_node: node,
            property_key: "embedding".to_string(),
            k: 5,
            label_filter: None,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let result = executor.execute(plan);
    assert!(result.is_err());
    if let Err(e) = result {
        assert!(e.to_string().contains("does not have a vector property"));
    }
}

#[test]
fn test_similar_to_custom_property_key() {
    use crate::core::PropertyMapBuilder;
    use crate::index::vector::{DistanceMetric, HnswConfig};

    let (storage, historical) = create_test_storage();
    let executor = QueryExecutor::new(Arc::clone(&storage), historical);

    // Enable vector index on custom property first
    storage
        .enable_vector_index("custom_vector", HnswConfig::new(3, DistanceMetric::Cosine))
        .unwrap();

    let embedding1 = vec![1.0, 0.0, 0.0];
    let embedding2 = vec![0.9, 0.1, 0.0];

    let node1 = storage
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("custom_vector", &embedding1)
                .build(),
        )
        .unwrap();

    let node2 = storage
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("custom_vector", &embedding2)
                .build(),
        )
        .unwrap();

    let plan = PhysicalPlan {
        root: PhysicalOp::SimilarToNode {
            source_node: node1,
            property_key: "custom_vector".to_string(),
            k: 5,
            label_filter: None,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert!(!rows.is_empty());
    assert_eq!(rows[0].entity.node_id(), Some(node2));
}

#[test]
fn test_similar_to_no_vector_index() {
    use crate::core::PropertyMapBuilder;

    let (storage, historical) = create_test_storage();
    let executor = QueryExecutor::new(Arc::clone(&storage), historical);

    let embedding = vec![1.0, 0.0, 0.0];

    let node1 = storage
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &embedding)
                .build(),
        )
        .unwrap();

    // NOTE: Vector index NOT enabled for "embedding" property

    let plan = PhysicalPlan {
        root: PhysicalOp::SimilarToNode {
            source_node: node1,
            property_key: "embedding".to_string(),
            k: 5,
            label_filter: None,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let result = executor.execute(plan);
    assert!(
        result.is_err(),
        "Should return error when vector index is not enabled"
    );

    // Verify error message indicates index not found
    if let Err(e) = result {
        let error_msg = format!("{e}");
        assert!(
            error_msg.contains("index") || error_msg.contains("Index"),
            "Error should mention missing index: {error_msg}"
        );
    }
}

#[test]
fn test_similar_to_fewer_results_than_k() {
    use crate::core::PropertyMapBuilder;
    use crate::index::vector::{DistanceMetric, HnswConfig};

    let (storage, historical) = create_test_storage();
    let executor = QueryExecutor::new(Arc::clone(&storage), historical);

    // Enable vector index
    storage
        .enable_vector_index("embedding", HnswConfig::new(3, DistanceMetric::Cosine))
        .unwrap();

    // Create only 3 nodes total
    let embedding1 = vec![1.0, 0.0, 0.0];
    let embedding2 = vec![0.9, 0.1, 0.0];
    let embedding3 = vec![0.8, 0.2, 0.0];

    let node1 = storage
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &embedding1)
                .build(),
        )
        .unwrap();

    let _node2 = storage
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &embedding2)
                .build(),
        )
        .unwrap();

    let _node3 = storage
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &embedding3)
                .build(),
        )
        .unwrap();

    // Request k=10 similar nodes, but only 2 exist (3 total - 1 source)
    let plan = PhysicalPlan {
        root: PhysicalOp::SimilarToNode {
            source_node: node1,
            property_key: "embedding".to_string(),
            k: 10,
            label_filter: None,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    // Should return only 2 results (3 nodes - source node), not 10
    assert_eq!(
        rows.len(),
        2,
        "Should return only 2 results when database has fewer nodes than k"
    );
}

// ==================== Multi-Property Vector Index Tests ====================

/// Helper to create storage with multiple vector properties
fn create_multi_property_vector_storage() -> (
    Arc<CurrentStorage>,
    Arc<RwLock<HistoricalStorage>>,
    NodeId,
    NodeId,
) {
    let current = Arc::new(CurrentStorage::new());
    let historical = Arc::new(RwLock::new(HistoricalStorage::with_config(
        AnchorConfig::default(),
    )));

    // Enable TWO different vector indexes with different dimensions
    current
        .enable_vector_index(
            "title_embedding",
            HnswConfig::new(4, DistanceMetric::Cosine),
        )
        .expect("Should enable first vector index");
    current
        .enable_vector_index(
            "content_embedding",
            HnswConfig::new(8, DistanceMetric::Cosine),
        )
        .expect("Should enable second vector index");

    // Create test nodes with DIFFERENT embeddings for each property
    // Node 1: title_embedding is similar to [1,0,0,0], content_embedding is different
    let doc1_props = PropertyMapBuilder::new()
        .insert("title", "Rust Programming")
        .insert_vector("title_embedding", &[1.0f32, 0.0, 0.0, 0.0])
        .insert_vector(
            "content_embedding",
            &[0.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0],
        )
        .build();
    let doc1 = current.create_node("Document", doc1_props).unwrap();

    // Node 2: title_embedding is different, content_embedding is similar to [0,0,0,0,1,0,0,0]
    let doc2_props = PropertyMapBuilder::new()
        .insert("title", "Python Basics")
        .insert_vector("title_embedding", &[0.0f32, 1.0, 0.0, 0.0])
        .insert_vector(
            "content_embedding",
            &[0.0f32, 0.0, 0.0, 0.0, 0.9, 0.1, 0.0, 0.0],
        )
        .build();
    let doc2 = current.create_node("Document", doc2_props).unwrap();

    (current, historical, doc1, doc2)
}

/// Test that HnswSearch uses property_key to query the correct index.
///
/// This test verifies that when querying "title_embedding" vs "content_embedding",
/// we get different results because the embeddings are different.
#[test]
fn test_hnsw_search_multi_property() {
    let (current, historical, doc1, _doc2) = create_multi_property_vector_storage();
    let executor = QueryExecutor::new(current, historical);

    // Query title_embedding with vector similar to doc1's title_embedding
    let plan = PhysicalPlan {
        root: PhysicalOp::HnswSearch {
            embedding: vec![1.0f32, 0.0, 0.0, 0.0].into(),
            k: 1,
            label_filter: None,
            property_key: Some("title_embedding".to_string()),
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 1);
    // The top result should be doc1 because its title_embedding is [1,0,0,0]
    match &rows[0].entity {
        EntityResult::NodeId(id) => {
            assert_eq!(*id, doc1, "Should return doc1 for title_embedding query")
        }
        EntityResult::Node(node) => assert_eq!(
            node.id, doc1,
            "Should return doc1 for title_embedding query"
        ),
        _ => panic!("Expected Node or NodeId result"),
    }
}

/// Test HnswSearch with both property_key and label_filter.
/// This covers the code path where both are Some.
#[test]
fn test_hnsw_search_multi_property_with_label() {
    let (current, historical, doc1, _doc2) = create_multi_property_vector_storage();
    let executor = QueryExecutor::new(current, historical);

    // Query title_embedding with vector similar to doc1's title_embedding, filtered by label "Document"
    let plan = PhysicalPlan {
        root: PhysicalOp::HnswSearch {
            embedding: vec![1.0f32, 0.0, 0.0, 0.0].into(),
            k: 1,
            label_filter: Some("Document".to_string()),
            property_key: Some("title_embedding".to_string()),
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 1);
    // The top result should be doc1
    match &rows[0].entity {
        EntityResult::NodeId(id) => {
            assert_eq!(*id, doc1, "Should return doc1 for title_embedding query")
        }
        EntityResult::Node(node) => assert_eq!(
            node.id, doc1,
            "Should return doc1 for title_embedding query"
        ),
        _ => panic!("Expected Node or NodeId result"),
    }

    // Test with a non-matching label
    let plan_no_match = PhysicalPlan {
        root: PhysicalOp::HnswSearch {
            embedding: vec![1.0f32, 0.0, 0.0, 0.0].into(),
            k: 1,
            label_filter: Some("NonExistentLabel".to_string()),
            property_key: Some("title_embedding".to_string()),
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan_no_match).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");
    assert!(rows.is_empty());
}

/// Test that VectorRerank uses property_key to rerank by the correct property.
#[test]
fn test_vector_rerank_multi_property() {
    let (current, historical, doc1, doc2) = create_multi_property_vector_storage();
    let executor = QueryExecutor::new(current, historical);

    // Start with both nodes, rerank by content_embedding similarity
    // Query embedding is similar to doc2's content_embedding
    let plan = PhysicalPlan {
        root: PhysicalOp::VectorRerank {
            input: Box::new(PhysicalOp::NodeLookup {
                node_ids: vec![doc1, doc2],
            }),
            embedding: vec![0.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0].into(),
            k: 2,
            property_key: Some("content_embedding".to_string()),
            metric: crate::core::vector::DistanceMetric::Cosine,
            threshold: None,
            score_alias: None,
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 2);
    // doc1 should be first because its content_embedding [0,0,0,0,1,0,0,0] is most similar
    match &rows[0].entity {
        EntityResult::NodeId(id) => {
            assert_eq!(*id, doc1, "doc1 should rank first by content_embedding")
        }
        EntityResult::Node(node) => {
            assert_eq!(node.id, doc1, "doc1 should rank first by content_embedding")
        }
        _ => panic!("Expected Node or NodeId result"),
    }
}

// ==================== OptionalApply Tests ====================

#[test]
fn test_execute_optional_apply_matched() {
    use crate::query::planner::physical::OptionalPhysicalStep;

    let (current, historical, alice, bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    // Alice -KNOWS-> Bob exists: the optional traversal matches.
    let plan = PhysicalPlan {
        root: PhysicalOp::OptionalApply {
            input: Box::new(PhysicalOp::NodeLookup {
                node_ids: vec![alice],
            }),
            steps: vec![OptionalPhysicalStep::Traverse {
                direction: crate::query::ir::Direction::Outgoing,
                labels: vec!["KNOWS".to_string()],
                min_depth: 1,
                depth: 1,
                temporal_context: None,
            }],
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].entity.node_id(), Some(bob));
}

#[test]
fn test_execute_optional_apply_unmatched_yields_null_row() {
    use crate::query::planner::physical::OptionalPhysicalStep;

    let (current, historical, alice, _bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    // No FOLLOWS edges exist: left-outer semantics require one null row
    // per input row, not zero rows.
    let plan = PhysicalPlan {
        root: PhysicalOp::OptionalApply {
            input: Box::new(PhysicalOp::NodeLookup {
                node_ids: vec![alice],
            }),
            steps: vec![OptionalPhysicalStep::Traverse {
                direction: crate::query::ir::Direction::Outgoing,
                labels: vec!["FOLLOWS".to_string()],
                min_depth: 1,
                depth: 1,
                temporal_context: None,
            }],
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 1);
    assert!(rows[0].entity.is_null());
}

#[test]
fn test_execute_optional_apply_filter_scoped_inside() {
    use crate::query::planner::physical::OptionalPhysicalStep;

    let (current, historical, alice, _bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    // The traversal matches Bob, but the filter inside the optional
    // segment eliminates him: the row survives as null.
    let plan = PhysicalPlan {
        root: PhysicalOp::OptionalApply {
            input: Box::new(PhysicalOp::NodeLookup {
                node_ids: vec![alice],
            }),
            steps: vec![
                OptionalPhysicalStep::Traverse {
                    direction: crate::query::ir::Direction::Outgoing,
                    labels: vec!["KNOWS".to_string()],
                    min_depth: 1,
                    depth: 1,
                    temporal_context: None,
                },
                OptionalPhysicalStep::Filter(crate::query::Predicate::eq("name", "Zed")),
            ],
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 1);
    assert!(rows[0].entity.is_null());
}

#[test]
fn test_execute_optional_apply_standalone_scan() {
    use crate::query::planner::physical::OptionalPhysicalStep;

    let (current, historical) = create_test_storage();
    let executor = QueryExecutor::new(current, historical);

    // Standalone (leading OPTIONAL MATCH) over an empty store: one null row.
    let plan = PhysicalPlan {
        root: PhysicalOp::OptionalApply {
            input: Box::new(PhysicalOp::NodeScan {
                label: Some("Person".to_string()),
                estimated_rows: 1,
            }),
            steps: vec![OptionalPhysicalStep::Scan],
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 1);
    assert!(rows[0].entity.is_null());
}

#[test]
fn test_execute_project() {
    let (current, historical, alice, _bob) = create_test_storage_with_data();
    let executor = QueryExecutor::new(current, historical);

    let plan = PhysicalPlan {
        root: PhysicalOp::Project {
            input: Box::new(PhysicalOp::NodeLookup {
                node_ids: vec![alice],
            }),
            properties: vec!["name".to_string()],
        },
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    };

    let results = executor.execute(plan).expect("Execution failed");
    let rows: Vec<_> = results.collect_all().expect("Collection failed");

    assert_eq!(rows.len(), 1);
    let node = rows[0].entity.as_node().unwrap();
    assert_eq!(
        node.properties.get("name").unwrap().as_str().unwrap(),
        "Alice"
    );
    // Embedding should be filtered out
    assert!(node.properties.get("embedding").is_none());
}

// ---------------------------------------------------------------------------
// Operator dispatch (Issue #3927)
// ---------------------------------------------------------------------------

fn plan_of(root: PhysicalOp) -> PhysicalPlan {
    PhysicalPlan {
        root,
        estimated_cost: Default::default(),
        temporal_context: None,
        parallel: false,
        include_provenance: false,
    }
}

/// A source that fails at build time: no vector index is enabled.
fn failing_source() -> PhysicalOp {
    PhysicalOp::SimilarToNode {
        source_node: NodeId::new(1).unwrap(),
        property_key: "embedding".to_string(),
        k: 1,
        label_filter: None,
    }
}

fn error_message(result: Result<QueryResults>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn unsupported_op_error_names_the_operator() {
    let op = PhysicalOp::Materialize {
        input: Box::new(PhysicalOp::Empty),
    };
    let message = unsupported_op_error(&op).to_string();
    assert!(
        message.contains("Unsupported physical operator"),
        "{message}"
    );
    assert!(message.contains(op.name()), "{message}");
}

#[test]
fn unsupported_op_is_rejected_before_its_input_is_built() {
    let (current, historical) = create_test_storage();
    let executor = QueryExecutor::new(current, historical);
    let plan = plan_of(PhysicalOp::Materialize {
        input: Box::new(failing_source()),
    });
    let message = error_message(executor.execute(plan));
    assert!(
        message.contains("Unsupported physical operator"),
        "{message}"
    );
}

#[test]
fn pipe_op_surfaces_its_input_build_error() {
    let (current, historical) = create_test_storage();
    let executor = QueryExecutor::new(current, historical);
    let plan = plan_of(PhysicalOp::Limit {
        input: Box::new(failing_source()),
        count: 1,
        offset: 0,
    });
    let message = error_message(executor.execute(plan));
    assert!(message.contains("No vector index"), "{message}");
}

#[test]
fn pipe_ops_build_over_empty_input() {
    use crate::query::ir::{Direction, Predicate, PredicateValue};
    // The `build_op` input list and the `build_pipe` arms must match. A
    // mismatch shows only at run time, as "Unsupported physical operator".
    let (current, historical) = create_test_storage();
    let executor = QueryExecutor::new(current, historical);
    let empty = || Box::new(PhysicalOp::Empty);
    let ops = vec![
        PhysicalOp::Distinct { input: empty() },
        PhysicalOp::Count { input: empty() },
        PhysicalOp::Limit {
            input: empty(),
            count: 5,
            offset: 0,
        },
        PhysicalOp::Project {
            input: empty(),
            properties: vec!["name".to_string()],
        },
        PhysicalOp::Sort {
            input: empty(),
            keys: Vec::new(),
        },
        PhysicalOp::Filter {
            input: empty(),
            predicate: Predicate::Eq {
                key: "name".to_string(),
                value: PredicateValue::Int(1),
            },
        },
        PhysicalOp::Aggregate {
            input: empty(),
            group_keys: Vec::new(),
            aggregates: Vec::new(),
        },
        PhysicalOp::OptionalApply {
            input: empty(),
            steps: Vec::new(),
        },
        PhysicalOp::IndexedTraversal {
            input: empty(),
            direction: Direction::Outgoing,
            labels: vec![],
            min_depth: 1,
            depth: 1,
            temporal_context: None,
        },
    ];
    for op in ops {
        let name = op.name();
        let rows = executor
            .execute(plan_of(op))
            .unwrap()
            .collect_all()
            .unwrap();
        assert!(rows.len() <= 1, "{name}");
    }
}

// ---------------------------------------------------------------------------
// `WHERE` fused into the `BETWEEN` range scan
// ---------------------------------------------------------------------------

/// Valid-time day `d` after 2020-01-01T00:00:00Z.
fn range_day(d: i64) -> crate::core::temporal::Timestamp {
    crate::core::temporal::time::from_secs(1_577_836_800 + d * 86_400)
}

/// The physical plan of `aql`, from the database's own planner.
fn plan_aql(db: &crate::AletheiaDB, aql: &str) -> PhysicalPlan {
    crate::query::planner::QueryPlanner::new(Arc::clone(&db.stats), Arc::clone(&db.current))
        .plan(crate::query::parse_query(aql).expect("parse"))
        .expect("plan")
}

fn range_executor(db: &crate::AletheiaDB) -> QueryExecutor {
    QueryExecutor::new(Arc::clone(&db.current), Arc::clone(&db.historical))
}

/// A row as text: node id, version, label, sorted properties, row time and
/// projected columns.
fn range_row_line(row: &QueryRow) -> String {
    let entity = match &row.entity {
        EntityResult::Node(n) => {
            let mut kv: Vec<String> = n
                .properties
                .iter()
                .map(|(k, v)| format!("{k:?}={v:?}"))
                .collect();
            kv.sort_unstable();
            format!(
                "n{} v{} {:?} {}",
                n.id.as_u64(),
                n.current_version.as_u64(),
                n.label,
                kv.join(",")
            )
        }
        other => format!("{other:?}"),
    };
    format!("{entity} {:?} {:?}", row.timestamp, row.columns)
}

/// Rows of the plain (fused) execution and of the profiled execution, which
/// builds `Filter` and `TemporalNodeRangeScan` as separate operators.
fn fused_and_unfused(db: &crate::AletheiaDB, aql: &str) -> (Vec<String>, Vec<String>) {
    let plan = plan_aql(db, aql);
    let executor = range_executor(db);
    let fused = executor
        .execute(plan.clone())
        .and_then(QueryResults::collect_all)
        .expect("execute");
    let (unfused, _) = executor.execute_profiled(&plan).expect("profile");
    let unfused = unfused.collect_all().expect("collect profiled");
    (
        fused.iter().map(range_row_line).collect(),
        unfused.iter().map(range_row_line).collect(),
    )
}

/// alice: age 30 on days 0..3, then 31; renamed on day 2. bob: age 31
/// throughout, no city. carol: age 30, deleted (valid time) on day 4.
fn range_fixture() -> crate::AletheiaDB {
    let db = crate::AletheiaDB::new().expect("db");
    let person = |name: &str, age: i64| {
        PropertyMapBuilder::new()
            .insert("name", name)
            .insert("age", age)
            .build()
    };
    let alice = db
        .create_node_with_valid_time("Person", person("alice", 30), Some(range_day(0)))
        .expect("alice");
    db.create_node_with_valid_time("Person", person("bob", 31), Some(range_day(0)))
        .expect("bob");
    let carol = db
        .create_node_with_valid_time("Person", person("carol", 30), Some(range_day(0)))
        .expect("carol");
    db.update_node_with_valid_time(
        alice,
        PropertyMapBuilder::new().insert("name", "alicia").build(),
        Some(range_day(2)),
    )
    .expect("rename");
    db.update_node_with_valid_time(
        alice,
        PropertyMapBuilder::new().insert("age", 31).build(),
        Some(range_day(3)),
    )
    .expect("birthday");
    db.delete_node_with_valid_time(carol, Some(range_day(4)))
        .expect("delete carol");
    db
}

/// A `WHERE` over a `BETWEEN` label scan is evaluated inside the scan: the
/// scan stores only the rows the filter keeps, not every overlapping version.
#[test]
fn between_where_is_evaluated_inside_the_range_scan() {
    let db = range_fixture();
    let aql = format!(
        "BETWEEN '{}' AND '{}' MATCH (n:Person) WHERE n.age = 30 RETURN n",
        range_day(0).wallclock(),
        range_day(5).wallclock()
    );
    let plan = plan_aql(&db, &aql);
    let PhysicalOp::Filter { input, predicate } = &plan.root else {
        panic!("expected Filter at the root, got {}", plan.explain());
    };
    assert!(matches!(**input, PhysicalOp::TemporalNodeRangeScan { .. }));

    let fused = range_executor(&db)
        .build_filtered_range_scan(input, predicate)
        .expect("a property WHERE over a range scan fuses");
    // The fused scan stores exactly the rows the query returns; the plain
    // scan stores every overlapping version. (carol was deleted, so
    // neither path returns her at any valid time (ADR-0061). The counts come
    // from the unfused execution rather than being written out.)
    let kept = fused.size_hint().0;
    let unfiltered = range_executor(&db)
        .build_temporal_source(input)
        .expect("scan")
        .size_hint()
        .0;
    let (fused_rows, unfused_rows) = fused_and_unfused(&db, &aql);
    let (all_rows, _) = fused_and_unfused(&db, &aql.replace(" WHERE n.age = 30", ""));
    assert_eq!(fused_rows, unfused_rows);
    assert_eq!(kept, unfused_rows.len(), "rows stored by the fused scan");
    assert_eq!(unfiltered, all_rows.len(), "rows stored by the plain scan");
    // alice is 30 in two versions (before and after the rename); bob never.
    assert_eq!(kept, 2);
    assert!(unfiltered > kept, "{all_rows:#?}");
}

/// A provenance leaf reads historical storage, which the scan holds locked,
/// so such a `WHERE` stays a separate `Filter`.
#[test]
fn between_provenance_where_is_not_fused() {
    use crate::query::ir::{Predicate, ProvenancePredicate};
    let db = range_fixture();
    let scan = PhysicalOp::TemporalNodeRangeScan {
        label: Some("Person".into()),
        valid_from: range_day(0),
        valid_to: range_day(5),
        transaction_time: crate::core::temporal::time::now(),
    };
    let predicate = Predicate::Provenance(ProvenancePredicate::IsNull { negated: false });
    assert!(
        range_executor(&db)
            .build_filtered_range_scan(&scan, &predicate)
            .is_none()
    );
    // Only a range scan input fuses.
    let other = PhysicalOp::NodeScan {
        label: Some("Person".into()),
        estimated_rows: 10,
    };
    let eq = Predicate::Eq {
        key: "age".into(),
        value: crate::query::ir::PredicateValue::Int(30),
    };
    assert!(
        range_executor(&db)
            .build_filtered_range_scan(&other, &eq)
            .is_none()
    );
}

/// Null and missing properties, `NOT`, `OR`, `IS NULL`, string and range
/// comparisons, deleted nodes and every window edge: the fused scan returns
/// the rows, in the order, that `Filter` over the scan returns.
#[test]
fn between_fused_where_matches_separate_filter_on_edge_cases() {
    let db = range_fixture();
    let wheres = [
        "n.age = 30",
        "n.age > 30",
        "n.age <> 30",
        "n.name = 'alicia'",
        "n.city IS NULL",
        "n.city IS NOT NULL",
        "n.city = 'x'",
        "NOT n.city = 'x'",
        "n.age = 30 OR n.name = 'bob'",
        "n.age = 30 AND NOT n.name = 'carol'",
    ];
    for (from, to) in [(0, 1), (0, 5), (2, 3), (3, 4), (4, 9), (1, 2)] {
        for w in wheres {
            let aql = format!(
                "BETWEEN '{}' AND '{}' MATCH (n:Person) WHERE {w} RETURN n",
                range_day(from).wallclock(),
                range_day(to).wallclock()
            );
            let (fused, unfused) = fused_and_unfused(&db, &aql);
            assert_eq!(fused, unfused, "{aql}");
        }
    }
}

mod between_fusion_proptest {
    use super::*;
    use proptest::prelude::*;

    /// One write: (node, day, age, rename, delete).
    type Write = (usize, i64, Option<i64>, bool, bool);

    fn wheres() -> impl Strategy<Value = &'static str> {
        prop::sample::select(vec![
            "n.age = 1",
            "n.age > 1",
            "n.age <= 2",
            "n.name = 'r0'",
            "n.name = 'n1'",
            "n.city IS NULL",
            "n.city = 'c'",
            "NOT n.age = 2",
            "n.age = 0 OR n.city = 'c'",
            "n.age >= 1 AND n.name = 'n2'",
        ])
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]
        /// Random many-version histories (updates, renames, nulls, deletes,
        /// two labels): the fused scan equals `Filter` over the scan.
        #[test]
        fn fused_between_where_equals_filter_over_scan(
            nodes in 1_usize..5,
            writes in prop::collection::vec(
                (0_usize..5, 1_i64..8, prop::option::of(0_i64..3), any::<bool>(), prop::bool::weighted(0.1)),
                0..20,
            ),
            from in 0_i64..8,
            width in 1_i64..6,
            label in prop::sample::select(vec!["Person", "Company"]),
            w in wheres(),
        ) {
            let db = crate::AletheiaDB::new().expect("db");
            let mut ids = Vec::new();
            for i in 0..nodes {
                let mut props = PropertyMapBuilder::new()
                    .insert("name", format!("n{i}"))
                    .insert("age", (i % 3) as i64);
                if i % 2 == 0 {
                    props = props.insert("city", "c");
                }
                let label = if i % 3 == 2 { "Company" } else { "Person" };
                ids.push(
                    db.create_node_with_valid_time(label, props.build(), Some(range_day(0)))
                        .expect("create"),
                );
            }
            // Day-ordered writes keep each valid-time chain append-only.
            let mut writes: Vec<Write> = writes;
            writes.sort_by_key(|w| (w.1, w.0));
            let mut deleted = vec![false; nodes];
            let mut last_day = vec![0_i64; nodes];
            for (node, d, age, rename, delete) in writes {
                let node = node % nodes;
                if deleted[node] || d <= last_day[node] {
                    continue;
                }
                last_day[node] = d;
                if delete {
                    db.delete_node_with_valid_time(ids[node], Some(range_day(d)))
                        .expect("delete");
                    deleted[node] = true;
                    continue;
                }
                let mut props = PropertyMapBuilder::new();
                if let Some(age) = age {
                    props = props.insert("age", age);
                }
                if rename {
                    props = props.insert("name", format!("r{node}"));
                }
                db.update_node_with_valid_time(ids[node], props.build(), Some(range_day(d)))
                    .expect("update");
            }
            let aql = format!(
                "BETWEEN '{}' AND '{}' MATCH (n:{label}) WHERE {w} RETURN n",
                range_day(from).wallclock(),
                range_day(from + width).wallclock()
            );
            let (fused, unfused) = fused_and_unfused(&db, &aql);
            prop_assert_eq!(fused, unfused, "{}", aql);
        }
    }
}
