use super::*;
use crate::core::NodeId;
use crate::core::temporal::{TimeRange, Timestamp};
use crate::query::builder::QueryBuilder;
use crate::query::ir::{Direction, Predicate, TraversalDepth};
use crate::query::plan::QueryHints;

fn test_planner() -> QueryPlanner {
    use crate::index::vector::DistanceMetric;
    use crate::index::vector::hnsw::HnswConfig;
    use crate::storage::CurrentStorage;

    // Create storage with vector index enabled for most tests
    let storage = Arc::new(CurrentStorage::new());
    let config = HnswConfig::new(4, DistanceMetric::Cosine);
    storage.enable_vector_index("embedding", config).unwrap();

    QueryPlanner::new(Arc::new(Statistics::default()), storage)
}

// ==================== Basic Planner Tests ====================

#[test]
fn test_planner_new() {
    use crate::storage::CurrentStorage;

    let stats = Arc::new(Statistics::default());
    let storage = Arc::new(CurrentStorage::new());
    let planner = QueryPlanner::new(Arc::clone(&stats), storage);
    // Verify the planner was created (no public fields to check)
    let _ = planner;
}

#[test]
fn test_planner_with_cost_model() {
    use crate::storage::CurrentStorage;

    let stats = Arc::new(Statistics::default());
    let storage = Arc::new(CurrentStorage::new());
    let custom_cost = CostModel::default();
    let planner = QueryPlanner::new(stats, storage).with_cost_model(custom_cost);
    let _ = planner;
}

#[test]
fn test_planner_with_rules() {
    use crate::storage::CurrentStorage;

    let stats = Arc::new(Statistics::default());
    let storage = Arc::new(CurrentStorage::new());
    let custom_rules: Vec<Box<dyn OptimizationRule>> = vec![];
    let planner = QueryPlanner::new(stats, storage).with_rules(custom_rules);
    let _ = planner;
}

#[test]
fn test_simple_node_lookup() {
    let planner = test_planner();
    let query = QueryBuilder::new().start(NodeId::new(1).unwrap()).build();

    let plan = planner.plan(query).unwrap();
    assert!(matches!(plan.root, PhysicalOp::NodeLookup { .. }));
}

#[test]
fn test_multiple_node_lookup() {
    let planner = test_planner();
    let ids = vec![
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        NodeId::new(3).unwrap(),
    ];
    let query = QueryBuilder::new().start_from(ids).build();

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::NodeLookup { node_ids } => {
            assert_eq!(node_ids.len(), 3);
        }
        _ => panic!("Expected NodeLookup"),
    }
}

// ==================== Node Scan Tests ====================

#[test]
fn test_node_scan_all() {
    let planner = test_planner();
    let query = QueryBuilder::new().scan(None).build();

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::NodeScan { label, .. } => {
            assert!(label.is_none());
        }
        _ => panic!("Expected NodeScan"),
    }
}

#[test]
fn test_node_scan_with_label() {
    let planner = test_planner();
    let query = QueryBuilder::new().scan_label("Person").build();

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::NodeScan { label, .. } => {
            assert_eq!(label.as_ref().unwrap(), "Person");
        }
        _ => panic!("Expected NodeScan"),
    }
}

// ==================== Traverse Tests ====================

#[test]
fn test_traverse_planning() {
    let planner = test_planner();
    let query = QueryBuilder::new()
        .start(NodeId::new(1).unwrap())
        .traverse("KNOWS")
        .build();

    let plan = planner.plan(query).unwrap();
    assert!(matches!(plan.root, PhysicalOp::IndexedTraversal { .. }));
}

#[test]
fn test_traverse_outgoing() {
    let planner = test_planner();
    // Use traverse() which defaults to outgoing
    let query = QueryBuilder::new()
        .start(NodeId::new(1).unwrap())
        .traverse("KNOWS")
        .build();

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::IndexedTraversal { direction, .. } => {
            assert_eq!(*direction, Direction::Outgoing);
        }
        _ => panic!("Expected IndexedTraversal"),
    }
}

#[test]
fn test_traverse_incoming() {
    let planner = test_planner();
    let query = QueryBuilder::new()
        .start(NodeId::new(1).unwrap())
        .traverse_in("KNOWS")
        .build();

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::IndexedTraversal { direction, .. } => {
            assert_eq!(*direction, Direction::Incoming);
        }
        _ => panic!("Expected IndexedTraversal"),
    }
}

#[test]
fn test_traverse_both() {
    let planner = test_planner();
    let query = QueryBuilder::new()
        .start(NodeId::new(1).unwrap())
        .traverse_both("KNOWS")
        .build();

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::IndexedTraversal { direction, .. } => {
            assert_eq!(*direction, Direction::Both);
        }
        _ => panic!("Expected IndexedTraversal"),
    }
}

#[test]
fn test_traverse_without_source_error() {
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::TraverseOut {
            label: Some("KNOWS".to_string()),
            depth: TraversalDepth::Exact(1),
        }],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    assert!(planner.plan(query).is_err());
}

// ==================== Filter Tests ====================

#[test]
fn test_filter_planning() {
    let planner = test_planner();
    let query = QueryBuilder::new()
        .start(NodeId::new(1).unwrap())
        .filter(Predicate::eq("name", "Alice"))
        .build();

    let plan = planner.plan(query).unwrap();
    assert!(matches!(plan.root, PhysicalOp::Filter { .. }));
}

#[test]
fn test_filter_without_source_error() {
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::Filter(Predicate::True)],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    assert!(planner.plan(query).is_err());
}

#[test]
fn test_filter_label_planning() {
    let planner = test_planner();
    let query = QueryBuilder::new().scan(None).with_label("Person").build();

    let plan = planner.plan(query).unwrap();
    assert!(matches!(
        &plan.root,
        PhysicalOp::Filter { predicate: Predicate::HasLabel(label), .. } if label == "Person"
    ));
}

// ==================== Limit/Skip Tests ====================

#[test]
fn test_limit_planning() {
    let planner = test_planner();
    let query = QueryBuilder::new()
        .start(NodeId::new(1).unwrap())
        .limit(10)
        .build();

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::Limit { count, offset, .. } => {
            assert_eq!(*count, 10);
            assert_eq!(*offset, 0);
        }
        _ => panic!("Expected Limit"),
    }
}

#[test]
fn test_skip_planning() {
    let planner = test_planner();
    let query = QueryBuilder::new().scan(None).skip(5).build();

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::Limit { offset, .. } => {
            assert_eq!(*offset, 5);
        }
        _ => panic!("Expected Limit with offset (Skip)"),
    }
}

#[test]
fn test_limit_without_source_error() {
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::Limit(10)],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    assert!(planner.plan(query).is_err());
}

// ==================== Vector Search Tests ====================

#[test]
fn test_vector_search_planning() {
    let planner = test_planner();
    let embedding = [0.1f32; 4];
    let query = QueryBuilder::new().find_similar(&embedding, 10).build();

    let plan = planner.plan(query).unwrap();
    assert!(matches!(plan.root, PhysicalOp::HnswSearch { .. }));
}

#[test]
fn test_vector_rerank_planning() {
    let planner = test_planner();
    let embedding = [0.1f32; 4];
    let query = QueryBuilder::new()
        .start(NodeId::new(1).unwrap())
        .rank_by_similarity(&embedding, 10)
        .build();

    let plan = planner.plan(query).unwrap();
    assert!(matches!(plan.root, PhysicalOp::VectorRerank { .. }));
}

// ==================== Temporal Tests ====================

#[test]
fn test_temporal_planning() {
    let planner = test_planner();
    let query = QueryBuilder::new()
        .as_of(1000.into(), 2000.into())
        .start(NodeId::new(1).unwrap())
        .build();

    let plan = planner.plan(query).unwrap();
    assert!(matches!(plan.root, PhysicalOp::TemporalNodeLookup { .. }));
    assert!(plan.temporal_context.is_some());
}

#[test]
fn test_temporal_vector_search() {
    let planner = test_planner();
    let embedding = [0.1f32; 4];
    let query = QueryBuilder::new()
        .as_of(1000.into(), 2000.into())
        .find_similar(&embedding, 10)
        .build();

    let plan = planner.plan(query).unwrap();
    assert!(matches!(plan.root, PhysicalOp::TemporalVectorSearch { .. }));
}

// ==================== Aggregation Tests ====================

#[test]
fn test_count_planning() {
    let planner = test_planner();
    // Use raw Query since count() is not on QueryBuilder
    let query = Query {
        ops: vec![QueryOp::ScanNodes { label: None }, QueryOp::Count],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    assert!(matches!(plan.root, PhysicalOp::Count { .. }));
}

#[test]
fn test_count_without_source_error() {
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::Count],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    assert!(planner.plan(query).is_err());
}

#[test]
fn test_distinct_planning() {
    let planner = test_planner();
    // Use raw Query since distinct() is not on QueryBuilder
    let query = Query {
        ops: vec![QueryOp::ScanNodes { label: None }, QueryOp::Distinct],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    assert!(matches!(plan.root, PhysicalOp::Distinct { .. }));
}

#[test]
fn test_project_planning() {
    let planner = test_planner();
    // Use raw Query since project() is not on QueryBuilder
    let query = Query {
        ops: vec![
            QueryOp::StartNode(NodeId::new(1).unwrap()),
            QueryOp::Project(vec!["name".to_string(), "age".to_string()]),
        ],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::Project { properties, .. } => {
            assert_eq!(properties.len(), 2);
            assert!(properties.contains(&"name".to_string()));
            assert!(properties.contains(&"age".to_string()));
        }
        _ => panic!("Expected Project"),
    }
}

// ==================== Hybrid Query Tests ====================

#[test]
fn test_hybrid_planning() {
    let planner = test_planner();
    let embedding = [0.1f32; 4];
    let query = QueryBuilder::new()
        .start(NodeId::new(1).unwrap())
        .traverse("KNOWS")
        .rank_by_similarity(&embedding, 10)
        .build();

    let plan = planner.plan(query).unwrap();
    // Should be VectorRerank(IndexedTraversal(NodeLookup))
    assert!(matches!(plan.root, PhysicalOp::VectorRerank { .. }));
}

#[test]
fn test_complex_query_chain() {
    let planner = test_planner();
    let query = QueryBuilder::new()
        .scan_label("Person")
        .filter(Predicate::gt("age", 21i64))
        .limit(100)
        .build();

    let plan = planner.plan(query).unwrap();
    // Should be Limit(Filter(NodeScan))
    assert!(matches!(plan.root, PhysicalOp::Limit { .. }));
}

// ==================== Error Cases ====================

#[test]
fn test_empty_query_error() {
    let planner = test_planner();
    let query = Query {
        ops: vec![],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    assert!(planner.plan(query).is_err());
}

#[test]
fn test_rank_without_source_error() {
    let planner = test_planner();
    let embedding = [0.1f32; 4];
    let query = Query {
        ops: vec![QueryOp::RankBySimilarity {
            embedding: Arc::from(embedding.as_slice()),
            top_k: Some(10),
            property_key: None,
            metric: Some(crate::core::vector::DistanceMetric::Cosine),
            threshold: None,
            score_alias: None,
        }],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    assert!(planner.plan(query).is_err());
}

#[test]
fn test_distinct_without_source_error() {
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::Distinct],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    assert!(planner.plan(query).is_err());
}

#[test]
fn test_project_without_source_error() {
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::Project(vec!["name".to_string()])],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    assert!(planner.plan(query).is_err());
}

// ==================== Plan Properties Tests ====================

#[test]
fn test_plan_has_estimated_cost() {
    let planner = test_planner();
    let query = QueryBuilder::new().start(NodeId::new(1).unwrap()).build();

    let plan = planner.plan(query).unwrap();
    // Cost should be non-zero
    assert!(
        plan.estimated_cost.cpu > 0.0
            || plan.estimated_cost.io > 0.0
            || plan.estimated_cost.memory > 0
    );
}

#[test]
fn test_plan_parallel_hint() {
    let planner = test_planner();
    let query = QueryBuilder::new()
        .start(NodeId::new(1).unwrap())
        .parallel()
        .build();

    let plan = planner.plan(query).unwrap();
    assert!(plan.parallel);
}

#[test]
fn test_plan_default_not_parallel() {
    let planner = test_planner();
    let query = QueryBuilder::new().start(NodeId::new(1).unwrap()).build();

    let plan = planner.plan(query).unwrap();
    assert!(!plan.parallel);
}

// ==================== Additional Operation Tests ====================

#[test]
fn test_traverse_in_direction() {
    let planner = test_planner();
    let query = QueryBuilder::new()
        .start(NodeId::new(1).unwrap())
        .traverse_in("KNOWS")
        .build();

    let plan = planner.plan(query).unwrap();
    // Should be IndexedTraversal with Incoming direction
    if let PhysicalOp::IndexedTraversal { direction, .. } = plan.root {
        assert_eq!(direction, crate::query::ir::Direction::Incoming);
    } else {
        panic!("Expected IndexedTraversal");
    }
}

#[test]
fn test_traverse_both_directions() {
    let planner = test_planner();
    let query = QueryBuilder::new()
        .start(NodeId::new(1).unwrap())
        .traverse_both("KNOWS")
        .build();

    let plan = planner.plan(query).unwrap();
    // Should be IndexedTraversal with Both direction
    if let PhysicalOp::IndexedTraversal { direction, .. } = plan.root {
        assert_eq!(direction, crate::query::ir::Direction::Both);
    } else {
        panic!("Expected IndexedTraversal");
    }
}

#[test]
fn test_filter_label_operation() {
    let planner = test_planner();
    let query = Query {
        ops: vec![
            QueryOp::ScanNodes {
                label: Some("Person".to_string()),
            },
            QueryOp::FilterLabel("Admin".to_string()),
        ],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    // Should be Filter(NodeScan)
    assert!(matches!(plan.root, PhysicalOp::Filter { .. }));
}

#[test]
fn test_skip_operation() {
    let planner = test_planner();
    let query = QueryBuilder::new()
        .start(NodeId::new(1).unwrap())
        .skip(10)
        .build();

    let plan = planner.plan(query).unwrap();
    // Skip is converted to Limit with offset
    if let PhysicalOp::Limit { offset, .. } = plan.root {
        assert_eq!(offset, 10);
    } else {
        panic!("Expected Limit with offset");
    }
}

#[test]
fn test_count_operation() {
    let planner = test_planner();
    let query = Query {
        ops: vec![
            QueryOp::ScanNodes {
                label: Some("Person".to_string()),
            },
            QueryOp::Count,
        ],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    // Should be Count(NodeScan)
    assert!(matches!(plan.root, PhysicalOp::Count { .. }));
}

#[test]
fn test_get_edges_requires_source() {
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::GetEdges {
            direction: crate::query::ir::Direction::Outgoing,
        }],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let result = planner.plan(query);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("requires a source"));
}

#[test]
fn test_temporal_as_of_without_source() {
    let planner = test_planner();
    let now = crate::core::temporal::time::now();
    let query = Query {
        ops: vec![QueryOp::AsOf {
            valid_time: now,
            transaction_time: now,
        }],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let result = planner.plan(query);
    assert!(result.is_err());
}

#[test]
fn test_temporal_between_without_source() {
    let planner = test_planner();
    let now = crate::core::temporal::time::now();
    let query = Query {
        ops: vec![QueryOp::Between {
            time_range: crate::core::temporal::TimeRange::new(now, now).unwrap(),
        }],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let result = planner.plan(query);
    assert!(result.is_err());
}

#[test]
fn test_track_changes_without_source() {
    let planner = test_planner();
    let now = crate::core::temporal::time::now();
    let query = Query {
        ops: vec![QueryOp::TrackChanges {
            time_range: crate::core::temporal::TimeRange::new(now, now).unwrap(),
        }],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let result = planner.plan(query);
    assert!(result.is_err());
}

#[test]
fn test_temporal_node_lookup_with_context() {
    let planner = test_planner();
    let now = crate::core::temporal::time::now();
    let mut query = QueryBuilder::new().start(NodeId::new(1).unwrap()).build();

    // Add temporal context
    query.temporal_context = Some(TemporalContext::as_of(now, now));

    let plan = planner.plan(query).unwrap();
    // Should be TemporalNodeLookup instead of NodeLookup
    assert!(matches!(plan.root, PhysicalOp::TemporalNodeLookup { .. }));
}

#[test]
fn test_temporal_node_scan_with_context() {
    // Companion to `test_temporal_node_lookup_with_context`: a *label scan*
    // carrying a point-in-time context must lower to `TemporalNodeScan`, not
    // the current-state `NodeScan` (Issues #550/#551) -- otherwise
    // `MATCH (n:Label) AS OF T RETURN n` silently returns present-day data.
    let planner = test_planner();
    let now = crate::core::temporal::time::now();
    let query = Query {
        ops: vec![QueryOp::ScanNodes {
            label: Some("Person".to_string()),
        }],
        temporal_context: Some(TemporalContext::as_of(now, now)),
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    assert!(
        matches!(plan.root, PhysicalOp::TemporalNodeScan { .. }),
        "AS OF label scan must lower to TemporalNodeScan, got {:?}",
        plan.root.name()
    );
}

#[test]
fn test_temporal_node_scan_single_dimension_context() {
    // A single-dimension `AS OF SYSTEM_TIME` (only transaction time set)
    // must still lower to the temporal scan; the missing dimension resolves
    // to "now" (Issue #551).
    let planner = test_planner();
    let now = crate::core::temporal::time::now();
    let query = Query {
        ops: vec![QueryOp::ScanNodes {
            label: Some("Person".to_string()),
        }],
        temporal_context: Some(TemporalContext::as_of_transaction_time(now)),
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    assert!(matches!(plan.root, PhysicalOp::TemporalNodeScan { .. }));
}

/// Every operator of one plan reads the same instant under a one-dimension
/// `AS OF`: the given time, and one "now" for the other dimension (#4003).
#[test]
fn test_single_dimension_context_pins_one_now_for_all_operators() {
    let planner = test_planner();
    for (context, valid_given) in [
        (TemporalContext::as_of_valid_time(1000.into()), true),
        (TemporalContext::as_of_transaction_time(1000.into()), false),
    ] {
        let traverse = QueryOp::TraverseOut {
            label: None,
            depth: TraversalDepth::Exact(1),
        };
        let query = Query {
            ops: vec![
                QueryOp::ScanNodes { label: None },
                traverse.clone(),
                QueryOp::Optional {
                    ops: vec![traverse],
                },
            ],
            temporal_context: Some(context),
            hints: QueryHints::default(),
            scope: None,
            limits: None,
            time_range_error: None,
        };

        let before = crate::core::temporal::time::now();
        let plan = planner.plan(query).unwrap();

        let PhysicalOp::OptionalApply { input, steps } = &plan.root else {
            panic!("expected OptionalApply root, got {:?}", plan.root);
        };
        let physical::OptionalPhysicalStep::Traverse {
            temporal_context: optional,
            ..
        } = &steps[0]
        else {
            panic!("expected Traverse step, got {:?}", steps[0]);
        };
        let PhysicalOp::IndexedTraversal {
            input,
            temporal_context: traversal,
            ..
        } = input.as_ref()
        else {
            panic!("expected IndexedTraversal, got {input:?}");
        };
        let PhysicalOp::TemporalNodeScan {
            valid_time,
            transaction_time,
            ..
        } = input.as_ref()
        else {
            panic!("expected TemporalNodeScan, got {input:?}");
        };

        let scan = Some(ReadTime::At {
            valid_time: *valid_time,
            transaction_time: *transaction_time,
        });
        assert_eq!(*traversal, scan);
        assert_eq!(*optional, scan);
        let (given, now) = if valid_given {
            (*valid_time, *transaction_time)
        } else {
            (*transaction_time, *valid_time)
        };
        assert_eq!(given, 1000.into());
        assert!(now >= before);
        assert!(plan.explain().contains("Temporal Context: as_of("));
    }
}

/// A one-dimension `AS OF` reaches the node-lookup and vector-search sources,
/// like a two-dimension one (#4003).
#[test]
fn test_single_dimension_context_reaches_lookup_and_vector_sources() {
    let planner = test_planner();
    let contexts = [
        TemporalContext::as_of_valid_time(1000.into()),
        TemporalContext::as_of_transaction_time(1000.into()),
    ];
    for context in contexts {
        let mut lookup = QueryBuilder::new().start(NodeId::new(1).unwrap()).build();
        lookup.temporal_context = Some(context.clone());
        let plan = planner.plan(lookup).unwrap();
        assert!(matches!(plan.root, PhysicalOp::TemporalNodeLookup { .. }));

        let mut search = QueryBuilder::new().find_similar(&[0.1f32; 4], 10).build();
        search.temporal_context = Some(context);
        let plan = planner.plan(search).unwrap();
        assert!(matches!(plan.root, PhysicalOp::TemporalVectorSearch { .. }));
    }
}

#[test]
fn test_temporal_node_range_scan_with_between_context() {
    // A `BETWEEN` valid-time range on a label scan must lower to
    // `TemporalNodeRangeScan` (Issue #552).
    let planner = test_planner();
    let range = crate::core::temporal::TimeRange::new(1_000.into(), 2_000.into()).unwrap();
    let query = Query {
        ops: vec![QueryOp::ScanNodes {
            label: Some("Person".to_string()),
        }],
        temporal_context: Some(TemporalContext::valid_time_between(range)),
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    assert!(
        matches!(plan.root, PhysicalOp::TemporalNodeRangeScan { .. }),
        "BETWEEN label scan must lower to TemporalNodeRangeScan, got {:?}",
        plan.root.name()
    );
}

/// Issue #4149: under a valid-time range, every operator reads the range at one
/// transaction time.
#[test]
fn test_valid_time_range_reaches_every_operator() {
    let planner = test_planner();
    let range = crate::core::TimeRange::new(1000.into(), 2000.into()).unwrap();
    let traverse = QueryOp::TraverseOut {
        label: None,
        depth: TraversalDepth::Exact(1),
    };
    let start = crate::core::NodeId::new(1).unwrap();
    let mut query = crate::query::QueryBuilder::new().start(start).build();
    query.ops.push(traverse.clone());
    query.ops.push(QueryOp::Optional {
        ops: vec![traverse],
    });

    for given in [None, Some(500.into())] {
        let mut context = TemporalContext::valid_time_between(range);
        context.transaction_time_as_of = given;
        query.temporal_context = Some(context);
        let plan = planner.plan(query.clone()).unwrap();

        let PhysicalOp::OptionalApply { input, steps } = &plan.root else {
            panic!("expected OptionalApply root, got {:?}", plan.root);
        };
        let physical::OptionalPhysicalStep::Traverse {
            temporal_context: optional,
            ..
        } = &steps[0]
        else {
            panic!("expected Traverse step, got {:?}", steps[0]);
        };
        let PhysicalOp::IndexedTraversal {
            input,
            temporal_context: traversal,
            ..
        } = input.as_ref()
        else {
            panic!("expected IndexedTraversal, got {input:?}");
        };
        let PhysicalOp::TemporalNodeRangeLookup {
            node_ids,
            valid_range,
            transaction_time,
        } = input.as_ref()
        else {
            panic!("expected TemporalNodeRangeLookup, got {input:?}");
        };

        assert_eq!((node_ids.as_slice(), *valid_range), (&[start][..], range));
        assert!(given.is_none_or(|given| given == *transaction_time));
        let read = Some(ReadTime::During {
            valid_range: range,
            transaction_time: *transaction_time,
        });
        assert_eq!((*traversal, *optional), (read, read));
    }
}

#[test]
fn test_node_scan_without_temporal_context_unchanged() {
    // Regression: with no temporal context the fast current-state path is
    // untouched -- still a plain `NodeScan`.
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::ScanNodes {
            label: Some("Person".to_string()),
        }],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    assert!(matches!(plan.root, PhysicalOp::NodeScan { .. }));
}

#[test]
fn test_transaction_time_between_label_scan_rejected() {
    // A transaction-time RANGE context on a label scan has no lowering yet;
    // it must be REJECTED with a structured error, never fall through to a
    // current-state NodeScan (which would silently return present-day data).
    let planner = test_planner();
    let range = crate::core::temporal::TimeRange::new(1_000.into(), 2_000.into()).unwrap();
    let query = Query {
        ops: vec![QueryOp::ScanNodes {
            label: Some("Person".to_string()),
        }],
        temporal_context: Some(TemporalContext::transaction_time_between(range)),
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let err = planner.plan(query).unwrap_err();
    assert!(
        matches!(err, Error::Query(QueryError::UnsupportedFeature { .. })),
        "transaction_time_between must be an UnsupportedFeature error, got {err:?}"
    );
}

/// A vector search right after a label scan searches that label (Issue #4168).
#[test]
fn a_vector_search_after_a_label_scan_keeps_the_label() {
    let plan = |label: Option<&str>, temporal_context| {
        let query = Query {
            ops: vec![
                QueryOp::ScanNodes {
                    label: label.map(str::to_string),
                },
                QueryOp::VectorSearch {
                    embedding: Arc::from([0.1f32; 4].as_slice()),
                    k: 10,
                    metric: None,
                    property_key: None,
                },
            ],
            temporal_context,
            hints: QueryHints::default(),
            scope: None,
            limits: None,
            time_range_error: None,
        };
        test_planner().plan(query).unwrap().root
    };
    let now = crate::core::temporal::time::now();
    let then = || Some(TemporalContext::as_of(now, now));

    for label in [Some("Person"), None] {
        let root = plan(label, None);
        let PhysicalOp::HnswSearch { label_filter, .. } = &root else {
            panic!("expected an index search, got {root:?}");
        };
        assert_eq!(label_filter.as_deref(), label);
    }
    // The temporal vector index does not know labels.
    let root = plan(Some("Person"), then());
    let PhysicalOp::ExactVectorSearch { input, .. } = &root else {
        panic!("expected an exact search, got {root:?}");
    };
    assert!(
        matches!(&**input, PhysicalOp::TemporalNodeScan { label: Some(l), .. } if l == "Person"),
        "{input:?}"
    );
    assert!(matches!(
        plan(None, then()),
        PhysicalOp::TemporalVectorSearch { .. }
    ));
}

/// Only an index can compute some metrics, so such a search within a label at
/// a past time is refused. It would return too few rows.
#[test]
fn an_as_of_label_search_is_refused_for_an_index_only_metric() {
    use crate::index::vector::{DistanceMetric, HnswConfig};

    let storage = Arc::new(crate::storage::CurrentStorage::new());
    storage
        .enable_vector_index("embedding", HnswConfig::new(2, DistanceMetric::Haversine))
        .unwrap();
    let now = crate::core::temporal::time::now();
    let query = Query {
        ops: vec![
            QueryOp::ScanNodes {
                label: Some("Person".to_string()),
            },
            QueryOp::VectorSearch {
                embedding: Arc::from([0.1f32, 0.2].as_slice()),
                k: 1,
                metric: None,
                property_key: None,
            },
        ],
        temporal_context: Some(TemporalContext::as_of(now, now)),
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };
    let err = QueryPlanner::new(Arc::new(Statistics::default()), storage)
        .plan(query)
        .unwrap_err();
    assert!(
        matches!(&err, Error::Query(QueryError::UnsupportedFeature { feature })
            if feature.contains("Haversine")),
        "{err:?}"
    );
}

#[test]
fn test_temporal_vector_search_with_context() {
    let planner = test_planner();
    let embedding = [0.1f32; 4];
    let now = crate::core::temporal::time::now();

    let mut query = Query {
        ops: vec![QueryOp::VectorSearch {
            embedding: Arc::from(embedding.as_slice()),
            k: 10,
            metric: Some(crate::index::vector::DistanceMetric::Cosine),
            property_key: None,
        }],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    // Add temporal context
    query.temporal_context = Some(TemporalContext::as_of(now, now));

    let plan = planner.plan(query).unwrap();
    // Should be TemporalVectorSearch instead of HnswSearch
    assert!(matches!(plan.root, PhysicalOp::TemporalVectorSearch { .. }));
}

#[test]
fn test_filter_label_without_source_error() {
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::FilterLabel("Person".to_string())],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let result = planner.plan(query);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("requires a source"));
}

#[test]
fn test_skip_without_source_error() {
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::Skip(10)],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let result = planner.plan(query);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("requires a source"));
}

// ==================== SimilarTo Tests ====================

#[test]
fn test_similar_to_planning() {
    let planner = test_planner();
    let source_node = NodeId::new(1).unwrap();
    let query = QueryBuilder::new()
        .start(source_node)
        .similar_to(source_node, 10)
        .build();

    let plan = planner.plan(query).unwrap();
    assert!(matches!(plan.root, PhysicalOp::SimilarToNode { .. }));
}

#[test]
fn test_similar_to_node_parameters() {
    let planner = test_planner();
    let source_node = NodeId::new(42).unwrap();
    let k = 15;
    let query = Query {
        ops: vec![QueryOp::SimilarTo {
            source_node,
            k,
            property_key: None,
            label_filter: None,
        }],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::SimilarToNode {
            source_node: sn,
            k: result_k,
            ..
        } => {
            assert_eq!(*sn, source_node);
            assert_eq!(*result_k, k);
        }
        _ => panic!("Expected SimilarToNode, got {:?}", plan.root.name()),
    }
}

#[test]
fn test_similar_to_with_property_key() {
    let planner = test_planner();
    let source_node = NodeId::new(1).unwrap();
    let query = Query {
        ops: vec![QueryOp::SimilarTo {
            source_node,
            k: 10,
            property_key: None,
            label_filter: None,
        }],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::SimilarToNode { property_key, .. } => {
            // Default property key should be "embedding"
            assert_eq!(property_key, "embedding");
        }
        _ => panic!("Expected SimilarToNode"),
    }
}

// ==================== Index Validation Tests (Issue #309) ====================

#[test]
fn test_vector_search_without_index_error() {
    use crate::storage::CurrentStorage;

    // Create planner with storage (no vector index enabled)
    let storage = Arc::new(CurrentStorage::new());
    let planner = QueryPlanner::new(Arc::new(Statistics::default()), storage);

    let embedding = [0.1f32; 4];
    let query = QueryBuilder::new().find_similar(&embedding, 10).build();

    // Should fail during planning with IndexNotFound error
    let result = planner.plan(query);
    assert!(result.is_err());

    let err = result.unwrap_err();
    let err_msg = format!("{err}");
    assert!(err_msg.contains("index"));
    assert!(err_msg.contains("embedding"));
    assert!(
        err_msg.contains("vector_index(\"embedding\").hnsw"),
        "Error message should provide hint to enable index: {err_msg}"
    );
}

#[test]
fn test_vector_rerank_without_index_error() {
    use crate::storage::CurrentStorage;

    let storage = Arc::new(CurrentStorage::new());
    let planner = QueryPlanner::new(Arc::new(Statistics::default()), storage);

    let embedding = [0.1f32; 4];
    let query = QueryBuilder::new()
        .start(NodeId::new(1).unwrap())
        .rank_by_similarity(&embedding, 10)
        .build();

    let result = planner.plan(query);
    assert!(result.is_err());

    let err = result.unwrap_err();
    let err_msg = format!("{err}").to_lowercase();
    assert!(err_msg.contains("vector"));
    assert!(err_msg.contains("index"));
    assert!(err_msg.contains("embedding"));
}

#[test]
fn test_similar_to_without_index_error() {
    use crate::storage::CurrentStorage;

    let storage = Arc::new(CurrentStorage::new());
    let planner = QueryPlanner::new(Arc::new(Statistics::default()), storage);

    let source_node = NodeId::new(1).unwrap();
    let query = QueryBuilder::new()
        .start(source_node)
        .similar_to(source_node, 10)
        .build();

    let result = planner.plan(query);
    assert!(result.is_err());

    let err = result.unwrap_err();
    let err_msg = format!("{err}");
    assert!(err_msg.contains("index"));
}

#[test]
fn test_temporal_vector_search_without_index_error() {
    use crate::storage::CurrentStorage;

    let storage = Arc::new(CurrentStorage::new());
    let planner = QueryPlanner::new(Arc::new(Statistics::default()), storage);

    let embedding = [0.1f32; 4];
    let query = QueryBuilder::new()
        .as_of(1000.into(), 2000.into())
        .find_similar(&embedding, 10)
        .build();

    let result = planner.plan(query);
    assert!(result.is_err());

    let err = result.unwrap_err();
    assert!(matches!(err, crate::core::error::Error::Query(_)));
}

// ==================== Multi-Property Temporal Vector Search Tests (Issue #411) ====================

#[test]
fn test_scan_op_temporal_vector_search_with_property_key() {
    use crate::index::vector::DistanceMetric;
    use crate::index::vector::hnsw::HnswConfig;
    use crate::storage::CurrentStorage;

    // Create planner with multi-property vector index
    let storage = Arc::new(CurrentStorage::new());
    let config = HnswConfig::new(4, DistanceMetric::Cosine);
    storage
        .enable_vector_index("embedding", config.clone())
        .unwrap();
    storage
        .enable_vector_index("title_embedding", config)
        .unwrap();
    let planner = QueryPlanner::new(Arc::new(Statistics::default()), storage);

    // Create a logical plan with ScanOp::TemporalVectorSearch directly
    let embedding: Arc<[f32]> = Arc::from([0.1f32; 4].as_slice());
    let logical_plan = LogicalPlan::new(LogicalOp::Scan(ScanOp::TemporalVectorSearch {
        embedding,
        k: 10,
        timestamp: 1000.into(),
        property_key: Some("title_embedding".to_string()),
    }));

    let physical_plan = planner.to_physical_plan(&logical_plan).unwrap();
    match &physical_plan.root {
        PhysicalOp::TemporalVectorSearch { property_key, .. } => {
            assert_eq!(
                property_key.as_deref(),
                Some("title_embedding"),
                "property_key should be extracted from ScanOp::TemporalVectorSearch"
            );
        }
        _ => panic!(
            "Expected TemporalVectorSearch, got {:?}",
            physical_plan.root.name()
        ),
    }
}

#[test]
fn test_vector_search_with_temporal_context_preserves_property_key() {
    use crate::index::vector::DistanceMetric;
    use crate::index::vector::hnsw::HnswConfig;
    use crate::storage::CurrentStorage;

    // This tests the existing path: VectorSearch + temporal_context -> TemporalVectorSearch
    let storage = Arc::new(CurrentStorage::new());
    let config = HnswConfig::new(4, DistanceMetric::Cosine);
    storage
        .enable_vector_index("embedding", config.clone())
        .unwrap();
    storage
        .enable_vector_index("title_embedding", config)
        .unwrap();
    let planner = QueryPlanner::new(Arc::new(Statistics::default()), storage);

    let embedding = [0.1f32; 4];
    let query = QueryBuilder::new()
        .as_of(1000.into(), 2000.into())
        .find_similar_builder(&embedding, 10)
        .property("title_embedding")
        .finish()
        .build();

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::TemporalVectorSearch { property_key, .. } => {
            assert_eq!(
                property_key.as_deref(),
                Some("title_embedding"),
                "property_key should be preserved through VectorSearch->TemporalVectorSearch conversion"
            );
        }
        _ => panic!("Expected TemporalVectorSearch, got {:?}", plan.root.name()),
    }
}

#[test]
fn test_temporal_vector_search_default_property() {
    let planner = test_planner();
    let embedding = [0.1f32; 4];
    let query = QueryBuilder::new()
        .as_of(1000.into(), 2000.into())
        .find_similar(&embedding, 10)
        .build();

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::TemporalVectorSearch { property_key, .. } => {
            assert_eq!(
                property_key, &None,
                "property_key should be None when using default property"
            );
        }
        _ => panic!("Expected TemporalVectorSearch, got {:?}", plan.root.name()),
    }
}

#[test]
fn test_temporal_vector_search_invalid_property_error() {
    use crate::index::vector::DistanceMetric;
    use crate::index::vector::hnsw::HnswConfig;
    use crate::storage::CurrentStorage;

    // Create planner with only "embedding" property enabled
    let storage = Arc::new(CurrentStorage::new());
    let config = HnswConfig::new(4, DistanceMetric::Cosine);
    storage.enable_vector_index("embedding", config).unwrap();
    let planner = QueryPlanner::new(Arc::new(Statistics::default()), storage);

    // Try to use a non-existent property in temporal search
    let embedding: Arc<[f32]> = Arc::from([0.1f32; 4].as_slice());
    let logical_plan = LogicalPlan::new(LogicalOp::Scan(ScanOp::TemporalVectorSearch {
        embedding,
        k: 10,
        timestamp: 1000.into(),
        property_key: Some("nonexistent_property".to_string()),
    }));

    let result = planner.to_physical_plan(&logical_plan);
    assert!(result.is_err(), "Should reject invalid property name");

    let err = result.unwrap_err();
    match err {
        Error::Query(QueryError::IndexNotFound {
            index_type,
            property_name,
            ..
        }) => {
            assert_eq!(index_type, "vector");
            assert_eq!(property_name, "nonexistent_property");
        }
        _ => panic!("Expected IndexNotFound error, got {err:?}"),
    }
}

#[test]
fn test_plan_edge_scan() {
    let planner = test_planner();

    let query = Query {
        ops: vec![
            QueryOp::ScanEdges {
                edge_type: Some("KNOWS".to_string()),
            },
            QueryOp::Limit(10),
        ],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    let explain = plan.explain();
    assert!(
        explain.contains("EdgeScan") || explain.contains("Limit"),
        "Plan should contain EdgeScan: {explain}"
    );
}

#[test]
fn test_plan_edge_scan_no_type() {
    let planner = test_planner();

    let query = Query {
        ops: vec![QueryOp::ScanEdges { edge_type: None }, QueryOp::Limit(5)],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    let explain = plan.explain();
    assert!(
        explain.contains("EdgeScan"),
        "Plan should contain EdgeScan: {explain}"
    );
}

/// Issue #4261: an edge scan with a time clause reads history, and a
/// transaction-time range is refused.
#[test]
fn an_edge_scan_under_a_temporal_context_reads_history() {
    let planner = test_planner();
    let plan = |temporal_context| {
        planner.plan(Query {
            ops: vec![QueryOp::ScanEdges {
                edge_type: Some("KNOWS".to_string()),
            }],
            temporal_context: Some(temporal_context),
            hints: QueryHints::default(),
            scope: None,
            limits: None,
            time_range_error: None,
        })
    };
    let (t1, t2) = (Timestamp::from(1_000), Timestamp::from(2_000));
    let range = TimeRange::new(t1, t2).unwrap();

    let point = plan(TemporalContext::as_of(t1, t2)).unwrap().root;
    assert!(
        matches!(
            &point,
            PhysicalOp::TemporalEdgeScan { edge_type: Some(t), read_time: ReadTime::At { valid_time, transaction_time } }
                if t == "KNOWS" && *valid_time == t1 && *transaction_time == t2
        ),
        "{point:?}"
    );

    let during = plan(TemporalContext {
        valid_time_between: Some(range),
        transaction_time_as_of: Some(t2),
        ..TemporalContext::default()
    });
    let during = during.unwrap().root;
    assert!(
        matches!(
            &during,
            PhysicalOp::TemporalEdgeScan { read_time: ReadTime::During { valid_range, .. }, .. }
                if *valid_range == range
        ),
        "{during:?}"
    );

    let refused = plan(TemporalContext {
        transaction_time_between: Some(range),
        ..TemporalContext::default()
    });
    assert!(refused.is_err());
}

// ==================== OPTIONAL MATCH (OptionalApply) Tests ====================

/// A non-leading `QueryOp::Optional` plans to a `PhysicalOp::OptionalApply`
/// whose steps mirror the traverse + filter sub-ops (per-row apply form).
#[test]
fn test_optional_apply_planning_after_scan() {
    let planner = test_planner();
    let query = Query {
        ops: vec![
            QueryOp::ScanNodes {
                label: Some("Person".to_string()),
            },
            QueryOp::Optional {
                ops: vec![
                    QueryOp::TraverseOut {
                        label: Some("KNOWS".to_string()),
                        depth: TraversalDepth::Exact(1),
                    },
                    QueryOp::Filter(Predicate::eq("name", "Alice")),
                ],
            },
        ],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::OptionalApply { input, steps } => {
            assert!(matches!(**input, PhysicalOp::NodeScan { .. }));
            assert_eq!(steps.len(), 2);
            match &steps[0] {
                physical::OptionalPhysicalStep::Traverse {
                    direction,
                    labels,
                    min_depth,
                    depth,
                    temporal_context,
                } => {
                    assert_eq!(*direction, Direction::Outgoing);
                    assert_eq!(labels, &["KNOWS"]);
                    assert_eq!(*min_depth, 1);
                    assert_eq!(*depth, 1);
                    assert!(temporal_context.is_none());
                }
                other => panic!("expected Traverse step, got {other:?}"),
            }
            assert!(matches!(
                steps[1],
                physical::OptionalPhysicalStep::Filter(_)
            ));
        }
        other => panic!("expected OptionalApply root, got {other:?}"),
    }
}

/// TraverseIn / TraverseBoth inside an optional map to Incoming / Both,
/// and unbounded `Variable` depth falls back to the planner default.
#[test]
fn test_optional_apply_traverse_directions_and_default_depth() {
    let planner = test_planner();
    let query = Query {
        ops: vec![
            QueryOp::ScanNodes { label: None },
            QueryOp::Optional {
                ops: vec![
                    QueryOp::TraverseIn {
                        label: None,
                        depth: TraversalDepth::Exact(2),
                    },
                    QueryOp::TraverseBoth {
                        label: None,
                        depth: TraversalDepth::Variable,
                    },
                ],
            },
        ],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::OptionalApply { steps, .. } => {
            match &steps[0] {
                physical::OptionalPhysicalStep::Traverse {
                    direction, depth, ..
                } => {
                    assert_eq!(*direction, Direction::Incoming);
                    assert_eq!(*depth, 2);
                }
                other => panic!("expected Traverse step, got {other:?}"),
            }
            match &steps[1] {
                physical::OptionalPhysicalStep::Traverse {
                    direction, depth, ..
                } => {
                    assert_eq!(*direction, Direction::Both);
                    assert_eq!(*depth, DEFAULT_MAX_TRAVERSAL_DEPTH);
                }
                other => panic!("expected Traverse step, got {other:?}"),
            }
        }
        other => panic!("expected OptionalApply root, got {other:?}"),
    }
}

/// A leading `Optional` (source position) plans to OptionalApply over its own
/// node scan, with a Scan first step (standalone form).
#[test]
fn test_leading_optional_match_planning() {
    let input = plan_leading_optional(None).unwrap();
    let PhysicalOp::NodeScan { label, .. } = &input else {
        panic!("expected NodeScan input, got {input:?}");
    };
    assert_eq!(label.as_deref(), Some("Person"));
}

/// The scan of a leading `Optional` honors the temporal context, like the scan
/// of a `MATCH` (Issue #4148).
#[test]
fn test_leading_optional_scan_inherits_temporal_context() {
    let input = plan_leading_optional(Some(TemporalContext::as_of(1000.into(), 2000.into())));
    assert!(matches!(
        input.unwrap(),
        PhysicalOp::TemporalNodeScan { label: Some(l), valid_time, transaction_time }
            if l == "Person" && valid_time == 1000.into() && transaction_time == 2000.into()
    ));

    let range = crate::core::temporal::TimeRange::new(1000.into(), 2000.into()).unwrap();
    let input = plan_leading_optional(Some(TemporalContext::valid_time_between(range)));
    assert!(matches!(
        input.unwrap(),
        PhysicalOp::TemporalNodeRangeScan { label: Some(l), valid_from, valid_to, .. }
            if l == "Person" && valid_from == 1000.into() && valid_to == 2000.into()
    ));

    // No label scan supports a transaction-time range: an error, not current rows.
    plan_leading_optional(Some(TemporalContext::transaction_time_between(range))).unwrap_err();
}

/// Plan a leading `OPTIONAL MATCH (:Person)-[:KNOWS]->()` and return the input
/// of its `OptionalApply`.
fn plan_leading_optional(temporal_context: Option<TemporalContext>) -> Result<PhysicalOp> {
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::Optional {
            ops: vec![
                QueryOp::ScanNodes {
                    label: Some("Person".to_string()),
                },
                QueryOp::TraverseOut {
                    label: Some("KNOWS".to_string()),
                    depth: TraversalDepth::Exact(1),
                },
            ],
        }],
        temporal_context,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query)?;
    match plan.root {
        PhysicalOp::OptionalApply { input, steps } => {
            assert_eq!(steps.len(), 2);
            assert!(matches!(steps[0], physical::OptionalPhysicalStep::Scan));
            Ok(*input)
        }
        other => panic!("expected OptionalApply root, got {other:?}"),
    }
}

/// Sub-ops other than scan/traverse/filter are rejected inside an
/// optional pattern.
#[test]
fn test_optional_unsupported_op_rejected() {
    let planner = test_planner();
    let query = Query {
        ops: vec![
            QueryOp::ScanNodes { label: None },
            QueryOp::Optional {
                ops: vec![QueryOp::Limit(10)],
            },
        ],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let err = planner.plan(query).unwrap_err();
    assert!(
        err.to_string()
            .contains("unsupported operation inside OPTIONAL MATCH"),
        "unexpected error: {err}"
    );
}

/// A leading OPTIONAL MATCH whose first sub-op is not a node scan is
/// rejected.
#[test]
fn test_leading_optional_without_scan_rejected() {
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::Optional {
            ops: vec![QueryOp::TraverseOut {
                label: None,
                depth: TraversalDepth::Exact(1),
            }],
        }],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let err = planner.plan(query).unwrap_err();
    assert!(
        err.to_string().contains("must begin with a node scan"),
        "unexpected error: {err}"
    );
}

/// A scan is only allowed as the *first* step of a *leading* optional:
/// in apply position (after a source), it is rejected.
#[test]
fn test_optional_scan_rejected_in_apply_position() {
    let planner = test_planner();
    let query = Query {
        ops: vec![
            QueryOp::ScanNodes { label: None },
            QueryOp::Optional {
                ops: vec![QueryOp::ScanNodes {
                    label: Some("Person".to_string()),
                }],
            },
        ],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let err = planner.plan(query).unwrap_err();
    assert!(
        err.to_string()
            .contains("unsupported operation inside OPTIONAL MATCH"),
        "unexpected error: {err}"
    );
}

/// Even in a leading optional, a scan after the first step is rejected
/// (the `i == 0` guard).
#[test]
fn test_leading_optional_second_scan_rejected() {
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::Optional {
            ops: vec![
                QueryOp::ScanNodes {
                    label: Some("Person".to_string()),
                },
                QueryOp::ScanNodes {
                    label: Some("Place".to_string()),
                },
            ],
        }],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let err = planner.plan(query).unwrap_err();
    assert!(
        err.to_string()
            .contains("unsupported operation inside OPTIONAL MATCH"),
        "unexpected error: {err}"
    );
}

/// The query's AS OF temporal context propagates into optional traverse
/// steps, mirroring `UnaryOp::Traverse`.
#[test]
fn test_optional_traverse_inherits_temporal_context() {
    let planner = test_planner();
    let query = Query {
        ops: vec![
            QueryOp::ScanNodes { label: None },
            QueryOp::Optional {
                ops: vec![QueryOp::TraverseOut {
                    label: None,
                    depth: TraversalDepth::Exact(1),
                }],
            },
        ],
        temporal_context: Some(TemporalContext::as_of(1000.into(), 2000.into())),
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let plan = planner.plan(query).unwrap();
    match &plan.root {
        PhysicalOp::OptionalApply { steps, .. } => match &steps[0] {
            physical::OptionalPhysicalStep::Traverse {
                temporal_context, ..
            } => {
                assert_eq!(
                    *temporal_context,
                    Some(ReadTime::At {
                        valid_time: 1000.into(),
                        transaction_time: 2000.into(),
                    })
                );
            }
            other => panic!("expected Traverse step, got {other:?}"),
        },
        other => panic!("expected OptionalApply root, got {other:?}"),
    }
}

// ==================== Index-aware fused equality (Ledger) ====================

/// A planner over storage holding `Person` nodes with unique `email`, a
/// two-valued `status` and a ten-valued `city`, and an equality index on each
/// pair in `indexed`.
fn indexed_person_planner(indexed: &[&str]) -> QueryPlanner {
    use crate::core::property::PropertyMapBuilder;
    use crate::storage::CurrentStorage;

    let storage = Arc::new(CurrentStorage::new());
    for key in indexed {
        storage.enable_property_index("Person", key).unwrap();
    }
    for i in 0..40 {
        let props = PropertyMapBuilder::new()
            .insert("email", format!("u{i}@ex.org"))
            .insert("status", if i % 2 == 0 { "active" } else { "pending" })
            .insert("city", format!("c{}", i % 10))
            .build();
        storage.create_node("Person", props).unwrap();
    }
    QueryPlanner::new(Arc::new(Statistics::default()), storage)
}

fn plan_text(planner: &QueryPlanner, aql: &str) -> String {
    planner
        .plan(crate::query::parse_query(aql).unwrap())
        .unwrap()
        .explain()
}

#[test]
fn property_scan_answers_the_indexed_equality_when_the_first_is_unindexed() {
    let planner = indexed_person_planner(&["email"]);
    let text = plan_text(
        &planner,
        "MATCH (n:Person) WHERE n.status = 'active' AND n.email = 'u4@ex.org' RETURN n",
    );
    assert!(text.contains("PropertyScan"), "{text}");
    assert!(text.contains("key=email"), "{text}");
    assert!(text.contains(r#"Eq { key: "status""#), "{text}");
}

#[test]
fn property_scan_answers_the_equality_with_the_smaller_index_bucket() {
    let planner = indexed_person_planner(&["email", "city"]);
    let text = plan_text(
        &planner,
        "MATCH (n:Person) WHERE n.city = 'c4' AND n.age > 3 AND n.email = 'u4@ex.org' RETURN n",
    );
    assert!(text.contains("key=email"), "{text}");
    assert!(
        text.contains(
            r#"And([Gt { key: "age", value: Int(3) }, Eq { key: "city", value: String("c4") }])"#
        ),
        "{text}"
    );
}

#[test]
fn property_scan_keeps_the_first_equality_without_a_better_index() {
    // Nothing indexed: the first equality stays the scan.
    let planner = indexed_person_planner(&[]);
    let text = plan_text(
        &planner,
        "MATCH (n:Person) WHERE n.status = 'active' AND n.email = 'u4@ex.org' RETURN n",
    );
    assert!(text.contains("key=status"), "{text}");

    // The first equality is already the smallest bucket.
    let planner = indexed_person_planner(&["email", "city"]);
    let text = plan_text(
        &planner,
        "MATCH (n:Person) WHERE n.email = 'u4@ex.org' AND n.city = 'c4' RETURN n",
    );
    assert!(text.contains("key=email"), "{text}");

    // The index holds floats, so an indexed Float literal takes the scan.
    let text = plan_text(
        &planner,
        "MATCH (n:Person) WHERE n.status = 'active' AND n.city = 1.5 RETURN n",
    );
    assert!(text.contains("key=city"), "{text}");
}

#[test]
fn test_variables_requires_source() {
    let planner = test_planner();
    let query = Query {
        ops: vec![QueryOp::Variables(crate::query::ir::VariableOp::Save(
            "a".to_string(),
        ))],
        temporal_context: None,
        hints: QueryHints::default(),
        scope: None,
        limits: None,
        time_range_error: None,
    };

    let result = planner.plan(query);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("Variables requires a source"));
}
