use super::*;
use crate::core::NodeId;

fn test_node_id() -> NodeId {
    NodeId::new(1).unwrap()
}

fn test_embedding() -> [f32; 4] {
    [0.1, 0.2, 0.3, 0.4]
}

#[test]
fn test_simple_node_query() {
    let query = QueryBuilder::new().start(test_node_id()).build();

    assert_eq!(query.operation_count(), 1);
    assert!(!query.is_temporal());
}

#[test]
fn test_traverse_query() {
    let query = QueryBuilder::new()
        .start(test_node_id())
        .traverse("KNOWS")
        .build();

    assert_eq!(query.operation_count(), 2);
}

#[test]
fn test_traverse_and_rank() {
    let embedding = test_embedding();
    let query = QueryBuilder::new()
        .start(test_node_id())
        .traverse("KNOWS")
        .rank_by_similarity(&embedding, 10)
        .build();

    assert_eq!(query.operation_count(), 3);
}

#[test]
fn test_vector_search() {
    let embedding = test_embedding();
    let query = QueryBuilder::new().find_similar(&embedding, 10).build();

    assert_eq!(query.operation_count(), 1);
}

#[test]
fn test_temporal_context() {
    let query = QueryBuilder::new()
        .as_of(1000.into(), 2000.into())
        .start(test_node_id())
        .build();

    assert!(query.is_temporal());
    assert!(
        query
            .temporal_context
            .as_ref()
            .unwrap()
            .as_of_tuple()
            .is_some()
    );
}

#[test]
fn test_temporal_between() {
    let query = QueryBuilder::new()
        .between(1000.into(), 2000.into())
        .start(test_node_id())
        .build();

    assert!(query.is_temporal());
    assert!(
        query
            .temporal_context
            .as_ref()
            .unwrap()
            .valid_time_between
            .is_some()
    );
}

#[test]
fn test_limit_and_skip() {
    let query = QueryBuilder::new()
        .start(test_node_id())
        .skip(10)
        .limit(20)
        .build();

    assert_eq!(query.operation_count(), 3);
}

#[test]
fn test_filter() {
    let query = QueryBuilder::new()
        .start(test_node_id())
        .filter(Predicate::eq("name", "Alice"))
        .build();

    assert_eq!(query.operation_count(), 2);
}

#[test]
fn test_multi_hop_traversal() {
    let query = QueryBuilder::new()
        .start(test_node_id())
        .traverse("KNOWS")
        .traverse("WORKS_AT")
        .build();

    assert_eq!(query.operation_count(), 3);
}

#[test]
fn test_scan_with_label() {
    let query = QueryBuilder::new().scan_label("Person").build();

    assert_eq!(query.operation_count(), 1);
}

#[test]
fn test_full_hybrid_query() {
    let embedding = test_embedding();

    // "Who did Alice know in 2023 that was similar to Bob?"
    let query = QueryBuilder::new()
        .as_of(1000.into(), 2000.into())
        .start(test_node_id())
        .traverse("KNOWS")
        .rank_by_similarity(&embedding, 10)
        .build();

    assert!(query.is_temporal());
    assert_eq!(query.operation_count(), 3);
}

#[test]
fn test_hints() {
    let query = QueryBuilder::new()
        .start(test_node_id())
        .with_hint(IndexHint::UseVectorIndex)
        .parallel()
        .build();

    assert_eq!(query.hints.force_index, Some(IndexHint::UseVectorIndex));
    assert!(query.hints.parallel);
}

#[test]
fn test_chained_filters() {
    let query = QueryBuilder::new()
        .start(test_node_id())
        .traverse("KNOWS")
        .filter(Predicate::eq("status", "active"))
        .with_label("Person")
        .build();

    assert_eq!(query.operation_count(), 4);
}

#[test]
fn test_similar_to_simple() {
    let query = QueryBuilder::new()
        .start(test_node_id())
        .similar_to(test_node_id(), 10)
        .build();

    assert_eq!(query.operation_count(), 2);
    match &query.ops[1] {
        QueryOp::SimilarTo {
            source_node: _,
            k,
            property_key,
            label_filter,
        } => {
            assert_eq!(*k, 10);
            assert!(property_key.is_none(), "Should use default property");
            assert!(label_filter.is_none(), "Should have no label filter");
        }
        _ => panic!("Expected SimilarTo operation"),
    }
}

#[test]
fn test_similar_to_builder_with_property() {
    let query = QueryBuilder::new()
        .start(test_node_id())
        .similar_to_builder(test_node_id(), 10)
        .property("custom_embedding")
        .finish()
        .build();

    match &query.ops[1] {
        QueryOp::SimilarTo {
            property_key,
            label_filter,
            ..
        } => {
            assert_eq!(property_key.as_deref(), Some("custom_embedding"));
            assert!(label_filter.is_none());
        }
        _ => panic!("Expected SimilarTo operation"),
    }
}

#[test]
fn test_similar_to_builder_with_label() {
    let query = QueryBuilder::new()
        .start(test_node_id())
        .similar_to_builder(test_node_id(), 10)
        .label_filter("Document")
        .finish()
        .build();

    match &query.ops[1] {
        QueryOp::SimilarTo {
            property_key,
            label_filter,
            ..
        } => {
            assert!(property_key.is_none());
            assert_eq!(label_filter.as_deref(), Some("Document"));
        }
        _ => panic!("Expected SimilarTo operation"),
    }
}

#[test]
fn test_similar_to_builder_with_all_options() {
    let query = QueryBuilder::new()
        .start(test_node_id())
        .similar_to_builder(test_node_id(), 10)
        .property("custom_embedding")
        .label_filter("Person")
        .finish()
        .build();

    match &query.ops[1] {
        QueryOp::SimilarTo {
            property_key,
            label_filter,
            ..
        } => {
            assert_eq!(property_key.as_deref(), Some("custom_embedding"));
            assert_eq!(label_filter.as_deref(), Some("Person"));
        }
        _ => panic!("Expected SimilarTo operation"),
    }
}

#[test]
fn test_similar_to_builder_fluent_chaining() {
    // Verify builder can be chained with other query operations
    let query = QueryBuilder::new()
        .start(test_node_id())
        .similar_to_builder(test_node_id(), 10)
        .property("embedding")
        .label_filter("Person")
        .finish()
        .filter(Predicate::gt("score", 0.8))
        .limit(5)
        .build();

    assert_eq!(query.operation_count(), 4); // start + similar_to + filter + limit
}

#[test]
#[should_panic(expected = "k must be greater than 0")]
fn test_similar_to_validates_k() {
    let _ = QueryBuilder::new()
        .start(test_node_id())
        .similar_to(test_node_id(), 0); // Should panic
}

#[test]
#[should_panic(expected = "k must be greater than 0")]
fn test_similar_to_builder_validates_k() {
    let _ = QueryBuilder::new()
        .start(test_node_id())
        .similar_to_builder(test_node_id(), 0); // Should panic
}

// ==================== Provenance Tests ====================

#[test]
fn test_with_provenance() {
    let query = QueryBuilder::new()
        .start(test_node_id())
        .with_provenance()
        .build();

    assert!(query.hints.include_provenance);
}

#[test]
fn test_with_provenance_fluent_chaining() {
    let query = QueryBuilder::new()
        .start(test_node_id())
        .traverse("KNOWS")
        .with_provenance()
        .limit(10)
        .build();

    assert!(query.hints.include_provenance);
    assert_eq!(query.operation_count(), 3); // start + traverse + limit
}

#[test]
fn test_without_provenance_default() {
    let query = QueryBuilder::new().start(test_node_id()).build();

    assert!(!query.hints.include_provenance);
}

// ==================== RankBySimilarity Property Tests (Issue #389) ====================

#[test]
fn test_rank_by_similarity_simple_uses_default_property() {
    let embedding = test_embedding();
    let query = QueryBuilder::new()
        .start(test_node_id())
        .traverse("KNOWS")
        .rank_by_similarity(&embedding, 10)
        .build();

    match &query.ops[2] {
        QueryOp::RankBySimilarity {
            top_k,
            property_key,
            ..
        } => {
            assert_eq!(*top_k, Some(10));
            assert!(property_key.is_none(), "Should use default property");
        }
        _ => panic!("Expected RankBySimilarity operation"),
    }
}

#[test]
fn test_rank_by_similarity_builder_with_property() {
    let embedding = test_embedding();
    let query = QueryBuilder::new()
        .start(test_node_id())
        .traverse("KNOWS")
        .rank_by_similarity_builder(&embedding, 10)
        .property("custom_embedding")
        .finish()
        .build();

    match &query.ops[2] {
        QueryOp::RankBySimilarity { property_key, .. } => {
            assert_eq!(property_key.as_deref(), Some("custom_embedding"));
        }
        _ => panic!("Expected RankBySimilarity operation"),
    }
}

#[test]
fn test_rank_by_similarity_builder_fluent_chaining() {
    let embedding = test_embedding();
    let query = QueryBuilder::new()
        .start(test_node_id())
        .traverse("KNOWS")
        .rank_by_similarity_builder(&embedding, 10)
        .property("title_embedding")
        .finish()
        .filter(Predicate::gt("score", 0.8))
        .limit(5)
        .build();

    assert_eq!(query.operation_count(), 5); // start + traverse + rank + filter + limit
}

// ==================== VectorSearch Property Tests (Issue #389) ====================

#[test]
fn test_find_similar_simple_uses_default() {
    let embedding = test_embedding();
    let query = QueryBuilder::new().find_similar(&embedding, 10).build();

    match &query.ops[0] {
        QueryOp::VectorSearch { property_key, .. } => {
            assert!(property_key.is_none(), "Should use default property");
        }
        _ => panic!("Expected VectorSearch operation"),
    }
}

#[test]
fn test_find_similar_builder_with_property() {
    let embedding = test_embedding();
    let query = QueryBuilder::new()
        .find_similar_builder(&embedding, 10)
        .property("body_embedding")
        .finish()
        .build();

    match &query.ops[0] {
        QueryOp::VectorSearch { property_key, .. } => {
            assert_eq!(property_key.as_deref(), Some("body_embedding"));
        }
        _ => panic!("Expected VectorSearch operation"),
    }
}

#[test]
fn test_find_similar_builder_with_metric() {
    use crate::index::vector::DistanceMetric;

    let embedding = test_embedding();
    let query = QueryBuilder::new()
        .find_similar_builder(&embedding, 10)
        .metric(DistanceMetric::Euclidean)
        .finish()
        .build();

    match &query.ops[0] {
        QueryOp::VectorSearch { metric, .. } => {
            assert_eq!(*metric, Some(DistanceMetric::Euclidean));
        }
        _ => panic!("Expected VectorSearch operation"),
    }
}

// ==================== Phase 7: Independent Dimension Query Methods ====================

#[test]
fn test_as_of_valid_time_only() {
    use crate::core::hlc::HybridTimestamp;

    let ts = HybridTimestamp::new(1000, 0).unwrap();
    let query = QueryBuilder::new()
        .as_of_valid_time(ts)
        .start(test_node_id())
        .build();

    assert!(query.is_temporal());
    let ctx = query.temporal_context.as_ref().unwrap();
    assert_eq!(ctx.valid_time_as_of, Some(ts));
    assert_eq!(ctx.transaction_time_as_of, None); // Not set
}

#[test]
fn test_as_of_transaction_time_only() {
    use crate::core::hlc::HybridTimestamp;

    let ts = HybridTimestamp::new(1000, 0).unwrap();
    let query = QueryBuilder::new()
        .as_of_transaction_time(ts)
        .start(test_node_id())
        .build();

    assert!(query.is_temporal());
    let ctx = query.temporal_context.as_ref().unwrap();
    assert_eq!(ctx.transaction_time_as_of, Some(ts));
    assert_eq!(ctx.valid_time_as_of, None); // Not set
}

#[test]
fn test_valid_time_between_method() {
    use crate::core::hlc::HybridTimestamp;

    let start = HybridTimestamp::new(1000, 0).unwrap();
    let end = HybridTimestamp::new(2000, 0).unwrap();

    let query = QueryBuilder::new()
        .valid_time_between(start, end)
        .start(test_node_id())
        .build();

    assert!(query.is_temporal());
    let ctx = query.temporal_context.as_ref().unwrap();
    assert!(ctx.valid_time_between.is_some());
    assert!(ctx.transaction_time_between.is_none());

    let range = ctx.valid_time_between.as_ref().unwrap();
    assert_eq!(range.start(), start);
    assert_eq!(range.end(), end);
}

#[test]
fn test_transaction_time_between_method() {
    use crate::core::hlc::HybridTimestamp;

    let start = HybridTimestamp::new(1000, 0).unwrap();
    let end = HybridTimestamp::new(2000, 0).unwrap();

    let query = QueryBuilder::new()
        .transaction_time_between(start, end)
        .start(test_node_id())
        .build();

    assert!(query.is_temporal());
    let ctx = query.temporal_context.as_ref().unwrap();
    assert!(ctx.transaction_time_between.is_some());
    assert!(ctx.valid_time_between.is_none());

    let range = ctx.transaction_time_between.as_ref().unwrap();
    assert_eq!(range.start(), start);
    assert_eq!(range.end(), end);
}

#[test]
fn test_combine_both_dimensions_with_as_of() {
    use crate::core::hlc::HybridTimestamp;

    let valid_ts = HybridTimestamp::new(1000, 0).unwrap();
    let tx_ts = HybridTimestamp::new(2000, 0).unwrap();

    // Using the combined as_of method (backward compatibility test)
    let query = QueryBuilder::new()
        .as_of(valid_ts, tx_ts)
        .start(test_node_id())
        .build();

    assert!(query.is_temporal());
    let ctx = query.temporal_context.as_ref().unwrap();
    assert_eq!(ctx.valid_time_as_of, Some(valid_ts));
    assert_eq!(ctx.transaction_time_as_of, Some(tx_ts));
}

#[test]
fn test_combine_both_dimensions_independently() {
    use crate::core::hlc::HybridTimestamp;

    let valid_ts = HybridTimestamp::new(1000, 0).unwrap();
    let tx_ts = HybridTimestamp::new(2000, 0).unwrap();

    // Using separate methods should achieve same result
    let query = QueryBuilder::new()
        .as_of_valid_time(valid_ts)
        .as_of_transaction_time(tx_ts)
        .start(test_node_id())
        .build();

    assert!(query.is_temporal());
    let ctx = query.temporal_context.as_ref().unwrap();
    assert_eq!(ctx.valid_time_as_of, Some(valid_ts));
    assert_eq!(ctx.transaction_time_as_of, Some(tx_ts));
}

#[test]
fn test_temporal_methods_fluent_chaining() {
    use crate::core::hlc::HybridTimestamp;

    let valid_ts = HybridTimestamp::new(1000, 0).unwrap();

    // Should work with all query operations
    let query = QueryBuilder::new()
        .as_of_valid_time(valid_ts)
        .start(test_node_id())
        .traverse("KNOWS")
        .filter(Predicate::eq("status", "active"))
        .limit(10)
        .build();

    assert!(query.is_temporal());
    assert_eq!(query.operation_count(), 4); // start + traverse + filter + limit
}

#[test]
fn test_temporal_method_overwrites_previous() {
    use crate::core::hlc::HybridTimestamp;

    let ts1 = HybridTimestamp::new(1000, 0).unwrap();
    let ts2 = HybridTimestamp::new(2000, 0).unwrap();

    // Later call should overwrite earlier
    let query = QueryBuilder::new()
        .as_of_valid_time(ts1)
        .as_of_valid_time(ts2) // This should overwrite ts1
        .start(test_node_id())
        .build();

    let ctx = query.temporal_context.as_ref().unwrap();
    assert_eq!(ctx.valid_time_as_of, Some(ts2)); // Should be ts2, not ts1
}

#[test]
fn test_mixed_range_and_point_queries() {
    use crate::core::hlc::HybridTimestamp;

    let point_ts = HybridTimestamp::new(1500, 0).unwrap();
    let range_start = HybridTimestamp::new(1000, 0).unwrap();
    let range_end = HybridTimestamp::new(2000, 0).unwrap();

    // Valid time as point, transaction time as range
    let query = QueryBuilder::new()
        .as_of_valid_time(point_ts)
        .transaction_time_between(range_start, range_end)
        .start(test_node_id())
        .build();

    let ctx = query.temporal_context.as_ref().unwrap();
    assert_eq!(ctx.valid_time_as_of, Some(point_ts));
    assert!(ctx.transaction_time_between.is_some());

    let tx_range = ctx.transaction_time_between.as_ref().unwrap();
    assert_eq!(tx_range.start(), range_start);
    assert_eq!(tx_range.end(), range_end);
}

#[test]
fn test_find_by_property_produces_correct_ops() {
    let query = QueryBuilder::new()
        .find_by_property("Person", "name", "Alice")
        .build();

    assert_eq!(query.ops.len(), 2);
    assert!(matches!(
        &query.ops[0],
        QueryOp::ScanNodes { label: Some(l) } if l == "Person"
    ));
    assert!(matches!(
        &query.ops[1],
        QueryOp::Filter(Predicate::Eq { key, .. }) if key == "name"
    ));
}

#[test]
fn test_find_by_property_with_int_value() {
    let query = QueryBuilder::new()
        .find_by_property("Person", "age", 30i64)
        .build();

    assert_eq!(query.ops.len(), 2);
    assert!(matches!(
        &query.ops[0],
        QueryOp::ScanNodes { label: Some(l) } if l == "Person"
    ));
    assert!(matches!(
        &query.ops[1],
        QueryOp::Filter(Predicate::Eq { key, value })
            if key == "age" && matches!(value, super::super::ir::PredicateValue::Int(30))
    ));
}

// ==================== Invalid time ranges (Issue #3961) ====================

mod invalid_time_range {
    use super::*;
    use crate::core::error::{Error, TemporalError};
    use crate::core::error_code::ErrorCode;
    use crate::core::hlc::HybridTimestamp;
    use crate::query::planner::{QueryPlanner, Statistics};
    use crate::storage::CurrentStorage;
    use proptest::prelude::*;

    fn ts(wallclock: i64) -> Timestamp {
        HybridTimestamp::new(wallclock, 0).unwrap()
    }

    /// A timestamp above `MAX_VALID_TIMESTAMP` that is not `TIMESTAMP_MAX`.
    fn over_max() -> Timestamp {
        HybridTimestamp::new_unchecked(i64::MAX - 1, 0)
    }

    fn plan(query: Query) -> crate::core::error::Result<crate::query::PhysicalPlan> {
        let planner = QueryPlanner::new(
            Arc::new(Statistics::default()),
            Arc::new(CurrentStorage::new()),
        );
        planner.plan(query)
    }

    fn assert_inverted(err: &Error, start: Timestamp, end: Timestamp) {
        assert!(
            matches!(
                err,
                Error::Temporal(TemporalError::InvalidTimeRange { start: s, end: e })
                    if *s == start && *e == end
            ),
            "expected InvalidTimeRange {{ {start}, {end} }}, got {err:?}"
        );
    }

    #[test]
    fn test_inverted_valid_time_range_is_a_plan_error() {
        let query = QueryBuilder::new()
            .valid_time_between(ts(2000), ts(1000))
            .start(test_node_id())
            .build();

        let err = plan(query).unwrap_err();
        assert_inverted(&err, ts(2000), ts(1000));
    }

    #[test]
    fn test_inverted_transaction_time_range_is_a_plan_error() {
        let query = QueryBuilder::new()
            .transaction_time_between(ts(2000), ts(1000))
            .start(test_node_id())
            .build();

        let err = plan(query).unwrap_err();
        assert_inverted(&err, ts(2000), ts(1000));
    }

    #[test]
    fn test_between_alias_with_inverted_range_is_a_plan_error() {
        let query = QueryBuilder::new()
            .start(test_node_id())
            .between(ts(5), ts(4))
            .build();

        let err = plan(query).unwrap_err();
        assert_inverted(&err, ts(5), ts(4));
    }

    #[test]
    fn test_over_max_end_is_a_plan_error() {
        let query = QueryBuilder::new()
            .valid_time_between(ts(1000), over_max())
            .start(test_node_id())
            .build();

        let err = plan(query).unwrap_err();
        assert!(
            matches!(
                err,
                Error::Temporal(TemporalError::InvalidTimestamp { timestamp, .. })
                    if timestamp == over_max()
            ),
            "expected InvalidTimestamp, got {err:?}"
        );
    }

    #[test]
    fn test_over_max_start_is_a_plan_error() {
        let query = QueryBuilder::new()
            .start(test_node_id())
            .transaction_time_between(over_max(), crate::core::temporal::TIMESTAMP_MAX)
            .build();

        let err = plan(query).unwrap_err();
        assert!(
            matches!(
                err,
                Error::Temporal(TemporalError::InvalidTimestamp { timestamp, .. })
                    if timestamp == over_max()
            ),
            "expected InvalidTimestamp, got {err:?}"
        );
    }

    #[test]
    fn test_zero_width_range_is_valid() {
        let query = QueryBuilder::new()
            .valid_time_between(ts(1000), ts(1000))
            .start(test_node_id())
            .build();

        assert!(plan(query).is_ok());
    }

    #[test]
    fn test_first_error_is_kept() {
        // A later valid range does not hide the first error.
        let query = QueryBuilder::new()
            .valid_time_between(ts(9), ts(1))
            .transaction_time_between(ts(8), ts(2))
            .valid_time_between(ts(1), ts(9))
            .start(test_node_id())
            .build();

        let err = plan(query).unwrap_err();
        assert_inverted(&err, ts(9), ts(1));
    }

    #[test]
    fn test_as_of_does_not_clear_the_error() {
        let query = QueryBuilder::new()
            .valid_time_between(ts(9), ts(1))
            .as_of(ts(1), ts(1))
            .start(test_node_id())
            .build();

        let err = plan(query).unwrap_err();
        assert_inverted(&err, ts(9), ts(1));
    }

    #[test]
    fn test_execute_returns_invalid_argument() {
        let db = crate::AletheiaDB::new().unwrap();
        let err = db
            .query()
            .valid_time_between(ts(2000), ts(1000))
            .start(test_node_id())
            .execute(&db)
            .err()
            .expect("an inverted range must fail");

        assert_inverted(&err, ts(2000), ts(1000));
        assert_eq!(err.classify(), (ErrorCode::InvalidArgument, false));
    }

    #[test]
    fn test_execute_query_returns_the_error() {
        let db = crate::AletheiaDB::new().unwrap();
        let query = QueryBuilder::new()
            .start(test_node_id())
            .transaction_time_between(ts(2000), ts(1000))
            .build();

        let err = db
            .execute_query(query)
            .err()
            .expect("an inverted range must fail");
        assert_inverted(&err, ts(2000), ts(1000));
    }

    proptest! {
        /// The builder never panics. A wrong range makes the plan fail with the
        /// same error as `TimeRange::between`, on both time dimensions.
        #[test]
        fn test_range_error_matches_time_range(
            a in any::<i64>(),
            b in any::<i64>(),
            valid_time in any::<bool>(),
        ) {
            let start = HybridTimestamp::new_unchecked(a, 0);
            let end = HybridTimestamp::new_unchecked(b, 0);
            let builder = QueryBuilder::new().start(test_node_id());
            let query = if valid_time {
                builder.valid_time_between(start, end)
            } else {
                builder.transaction_time_between(start, end)
            }
            .build();

            match (TimeRange::between(start, end), plan(query)) {
                (Ok(_), Ok(_)) if valid_time => {}
                // No operator reads a transaction-time range, so a correct
                // one is refused (Issue #4149).
                (Ok(_), Err(Error::Query(crate::QueryError::UnsupportedFeature { .. })))
                    if !valid_time => {}
                (Err(expected), Err(Error::Temporal(actual))) => {
                    prop_assert_eq!(actual, expected);
                }
                (expected, actual) => prop_assert!(
                    false,
                    "TimeRange::between gave {:?}, plan gave {:?}",
                    expected,
                    actual.map(|_| ())
                ),
            }
        }
    }
}
