use super::*;
use crate::query::parser::Parser;

// ========================================================================
// RED PHASE: Failing tests for basic conversion
// ========================================================================

#[test]
fn test_convert_simple_match() {
    // MATCH (n:Person) RETURN n
    let ast = Parser::parse("MATCH (n:Person) RETURN n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    // Should have ScanNodes with label "Person"
    assert!(!query.ops.is_empty());
    assert!(matches!(
        &query.ops[0],
        QueryOp::ScanNodes {
            label: Some(l)
        } if l == "Person"
    ));
}

fn filter_predicate(aql: &str) -> Predicate {
    let ast = Parser::parse(aql).unwrap();
    let query = AstConverter::new().convert(&ast).unwrap();
    query
        .ops
        .into_iter()
        .find_map(|op| match op {
            QueryOp::Filter(p) => Some(p),
            _ => None,
        })
        .expect("a Filter op")
}

#[test]
fn test_convert_provenance_source_eq_folds_to_filter() {
    // `source(x) = 'S'` reuses the core ProvenanceFilter (foldable shape).
    let pred = filter_predicate("MATCH (n:Person) WHERE source(n) = 'hr' RETURN n");
    assert!(
        matches!(pred, Predicate::Provenance(ProvenancePredicate::Filter(_))),
        "expected folded Filter, got {pred:?}"
    );
}

#[test]
fn test_convert_provenance_confidence_ge_folds_to_filter() {
    let pred = filter_predicate("MATCH (n:Person) WHERE confidence(n) >= 0.9 RETURN n");
    assert!(
        matches!(pred, Predicate::Provenance(ProvenancePredicate::Filter(_))),
        "expected folded Filter, got {pred:?}"
    );
}

#[test]
fn test_convert_provenance_confidence_lt_uses_accessor() {
    // `<` is not expressible as a ProvenanceFilter -> general accessor path.
    let pred = filter_predicate("MATCH (n:Person) WHERE confidence(n) < 0.5 RETURN n");
    match pred {
        Predicate::Provenance(ProvenancePredicate::Accessor { field, op, operand }) => {
            assert_eq!(field, ProvenanceField::Confidence);
            assert_eq!(op, ProvenanceCmp::Lt);
            assert_eq!(operand, ProvenanceOperand::Num(0.5));
        }
        other => panic!("expected Accessor, got {other:?}"),
    }
}

#[test]
fn test_convert_provenance_accessor_on_right_flips() {
    // `0.9 <= confidence(n)` lowers identically to `confidence(n) >= 0.9`
    // (folded Filter).
    let pred = filter_predicate("MATCH (n:Person) WHERE 0.9 <= confidence(n) RETURN n");
    assert!(
        matches!(pred, Predicate::Provenance(ProvenancePredicate::Filter(_))),
        "expected folded Filter after flip, got {pred:?}"
    );
}

#[test]
fn test_convert_provenance_is_null() {
    let pred = filter_predicate("MATCH (n:Person) WHERE provenance(n) IS NULL RETURN n");
    assert!(matches!(
        pred,
        Predicate::Provenance(ProvenancePredicate::IsNull { negated: false })
    ));
}

#[test]
fn test_convert_provenance_confidence_out_of_range_rejected() {
    let ast = Parser::parse("MATCH (n:Person) WHERE confidence(n) >= 1.5 RETURN n").unwrap();
    let err = AstConverter::new().convert(&ast).unwrap_err();
    assert!(
        matches!(
            &err,
            Error::Query(QueryError::InvalidParameter { parameter, .. })
                if parameter == "min_confidence"
        ),
        "expected InvalidParameter(min_confidence), got {err:?}"
    );
}

#[test]
fn test_convert_provenance_type_mismatch_rejected() {
    let ast = Parser::parse("MATCH (n:Person) WHERE confidence(n) = 'high' RETURN n").unwrap();
    let err = AstConverter::new().convert(&ast).unwrap_err();
    assert!(
        matches!(&err, Error::Query(QueryError::TypeMismatch { .. })),
        "expected TypeMismatch, got {err:?}"
    );
}

#[test]
fn test_convert_property_named_source_is_not_accessor() {
    // `n.source` must remain an ordinary property predicate.
    let pred = filter_predicate("MATCH (n:Person) WHERE n.source = 'manual' RETURN n");
    assert!(
        matches!(pred, Predicate::Eq { ref key, .. } if key == "source"),
        "expected property Eq, got {pred:?}"
    );
}

#[test]
fn test_convert_match_with_traversal() {
    // MATCH (n:Person)-[:KNOWS]->(m) RETURN m
    let ast = Parser::parse("MATCH (n:Person)-[:KNOWS]->(m) RETURN m").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    // Should have ScanNodes + TraverseOut
    assert!(query.ops.len() >= 2);
    assert!(matches!(
        &query.ops[0],
        QueryOp::ScanNodes { label: Some(l) } if l == "Person"
    ));
    assert!(matches!(
        &query.ops[1],
        QueryOp::TraverseOut {
            label: Some(l),
            depth: TraversalDepth::Exact(1)
        } if l == "KNOWS"
    ));
}

#[test]
fn test_convert_match_with_where() {
    // MATCH (n:Person) WHERE n.age > 25 RETURN n
    let ast = Parser::parse("MATCH (n:Person) WHERE n.age > 25 RETURN n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    // Should have ScanNodes + Filter
    assert!(query.ops.len() >= 2);
    let filter_op = query.ops.iter().find(|op| matches!(op, QueryOp::Filter(_)));
    assert!(filter_op.is_some());
    if let Some(QueryOp::Filter(pred)) = filter_op {
        assert!(matches!(pred, Predicate::Gt { key, .. } if key == "age"));
    }
}

#[test]
fn test_convert_match_with_limit() {
    // MATCH (n:Person) RETURN n LIMIT 10
    let ast = Parser::parse("MATCH (n:Person) RETURN n LIMIT 10").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    // Should have Limit operation
    let limit_op = query.ops.iter().find(|op| matches!(op, QueryOp::Limit(_)));
    assert!(limit_op.is_some());
    if let Some(QueryOp::Limit(n)) = limit_op {
        assert_eq!(*n, 10);
    }
}

#[test]
fn test_convert_match_with_skip() {
    // MATCH (n:Person) RETURN n SKIP 5 LIMIT 10
    let ast = Parser::parse("MATCH (n:Person) RETURN n SKIP 5 LIMIT 10").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    // Should have Skip operation
    let skip_op = query.ops.iter().find(|op| matches!(op, QueryOp::Skip(_)));
    assert!(skip_op.is_some());
    if let Some(QueryOp::Skip(n)) = skip_op {
        assert_eq!(*n, 5);
    }
}

#[test]
fn test_convert_vector_search() {
    // SIMILAR TO [0.1, 0.2, 0.3] LIMIT 10
    let ast = Parser::parse("SIMILAR TO [0.1, 0.2, 0.3] LIMIT 10").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    // Should have VectorSearch operation
    assert!(matches!(&query.ops[0], QueryOp::VectorSearch { k: 10, .. }));
}

#[test]
fn test_convert_find_similar_with_parameter() {
    // FIND SIMILAR TO ($node_id) LIMIT 5
    let ast = Parser::parse("FIND SIMILAR TO ($node_id) LIMIT 5").unwrap();
    let mut converter = AstConverter::new();
    converter.bind("node_id", ParameterValue::NodeId(NodeId::new(42).unwrap()));
    let query = converter.convert(&ast).unwrap();

    // Should have SimilarTo operation
    assert!(matches!(
        &query.ops[0],
        QueryOp::SimilarTo {
            source_node,
            k: 5,
            ..
        } if source_node.as_u64() == 42
    ));
}

#[test]
fn test_convert_temporal_as_of() {
    // AS OF 1000 MATCH (n:Person) RETURN n
    let ast = Parser::parse("AS OF 1000 MATCH (n:Person) RETURN n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    // Should have temporal context
    assert!(query.temporal_context.is_some());
    let ctx = query.temporal_context.unwrap();
    let as_of_tuple = ctx.as_of_tuple();
    assert!(as_of_tuple.is_some());
    let (vt, _tt) = as_of_tuple.unwrap();
    // Timestamp is stored as microseconds, so 1000 is 1000 microseconds
    assert_eq!(vt.wallclock(), 1000);
}

#[test]
fn test_convert_temporal_between() {
    // BETWEEN 1000 AND 2000 MATCH (n:Person) RETURN n
    let ast = Parser::parse("BETWEEN 1000 AND 2000 MATCH (n:Person) RETURN n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    // Should have temporal context with between
    assert!(query.temporal_context.is_some());
    let ctx = query.temporal_context.unwrap();
    assert!(ctx.valid_time_between.is_some());
}

#[test]
fn test_convert_predicate_and() {
    // MATCH (n) WHERE n.a = 1 AND n.b = 2 RETURN n
    let ast = Parser::parse("MATCH (n) WHERE n.a = 1 AND n.b = 2 RETURN n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let filter_op = query.ops.iter().find(|op| matches!(op, QueryOp::Filter(_)));
    assert!(filter_op.is_some());
    if let Some(QueryOp::Filter(pred)) = filter_op {
        assert!(matches!(pred, Predicate::And(_)));
    }
}

#[test]
fn test_convert_predicate_or() {
    // MATCH (n) WHERE n.a = 1 OR n.b = 2 RETURN n
    let ast = Parser::parse("MATCH (n) WHERE n.a = 1 OR n.b = 2 RETURN n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let filter_op = query.ops.iter().find(|op| matches!(op, QueryOp::Filter(_)));
    assert!(filter_op.is_some());
    if let Some(QueryOp::Filter(pred)) = filter_op {
        assert!(matches!(pred, Predicate::Or(_)));
    }
}

#[test]
fn test_convert_predicate_not() {
    // MATCH (n) WHERE NOT n.active = true RETURN n
    let ast = Parser::parse("MATCH (n) WHERE NOT n.active = true RETURN n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let filter_op = query.ops.iter().find(|op| matches!(op, QueryOp::Filter(_)));
    assert!(filter_op.is_some());
    if let Some(QueryOp::Filter(pred)) = filter_op {
        assert!(matches!(pred, Predicate::Not(_)));
    }
}

#[test]
fn test_convert_predicate_contains() {
    // MATCH (n) WHERE n.name CONTAINS 'test' RETURN n
    let ast = Parser::parse("MATCH (n) WHERE n.name CONTAINS 'test' RETURN n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let filter_op = query.ops.iter().find(|op| matches!(op, QueryOp::Filter(_)));
    assert!(filter_op.is_some());
    if let Some(QueryOp::Filter(pred)) = filter_op {
        assert!(matches!(
            pred,
            Predicate::Contains { key, substring } if key == "name" && substring == "test"
        ));
    }
}

#[test]
fn test_convert_predicate_starts_with() {
    // MATCH (n) WHERE n.name STARTS WITH 'Al' RETURN n
    let ast = Parser::parse("MATCH (n) WHERE n.name STARTS WITH 'Al' RETURN n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let filter_op = query.ops.iter().find(|op| matches!(op, QueryOp::Filter(_)));
    assert!(filter_op.is_some());
    if let Some(QueryOp::Filter(pred)) = filter_op {
        assert!(matches!(
            pred,
            Predicate::StartsWith { key, prefix } if key == "name" && prefix == "Al"
        ));
    }
}

#[test]
fn test_convert_predicate_in() {
    // MATCH (n) WHERE n.status IN ['active', 'pending'] RETURN n
    let ast = Parser::parse("MATCH (n) WHERE n.status IN ['active', 'pending'] RETURN n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let filter_op = query.ops.iter().find(|op| matches!(op, QueryOp::Filter(_)));
    assert!(filter_op.is_some());
    if let Some(QueryOp::Filter(pred)) = filter_op {
        assert!(
            matches!(pred, Predicate::In { key, values } if key == "status" && values.len() == 2)
        );
    }
}

#[test]
fn test_convert_variable_length_traversal() {
    // MATCH (n)-[:KNOWS*1..3]->(m) RETURN m
    let ast = Parser::parse("MATCH (n)-[:KNOWS*1..3]->(m) RETURN m").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let traverse_op = query
        .ops
        .iter()
        .find(|op| matches!(op, QueryOp::TraverseOut { .. }));
    assert!(traverse_op.is_some());
    if let Some(QueryOp::TraverseOut { depth, .. }) = traverse_op {
        assert!(matches!(depth, TraversalDepth::Range { min: 1, max: 3 }));
    }
}

#[test]
fn test_convert_incoming_traversal() {
    // MATCH (n)<-[:KNOWS]-(m) RETURN m
    let ast = Parser::parse("MATCH (n)<-[:KNOWS]-(m) RETURN m").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let traverse_op = query
        .ops
        .iter()
        .find(|op| matches!(op, QueryOp::TraverseIn { .. }));
    assert!(traverse_op.is_some());
}

#[test]
fn test_convert_bidirectional_traversal() {
    // MATCH (n)-[:KNOWS]-(m) RETURN m
    let ast = Parser::parse("MATCH (n)-[:KNOWS]-(m) RETURN m").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let traverse_op = query
        .ops
        .iter()
        .find(|op| matches!(op, QueryOp::TraverseBoth { .. }));
    assert!(traverse_op.is_some());
}

#[test]
fn test_convert_rank_by_similarity() {
    // MATCH (n:Document) RANK BY SIMILARITY TO [0.1, 0.2] TOP 5 RETURN n
    let ast = Parser::parse("MATCH (n:Document) RANK BY SIMILARITY TO [0.1, 0.2] TOP 5 RETURN n")
        .unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let rank_op = query
        .ops
        .iter()
        .find(|op| matches!(op, QueryOp::RankBySimilarity { .. }));
    assert!(rank_op.is_some());
    if let Some(QueryOp::RankBySimilarity { top_k, .. }) = rank_op {
        assert_eq!(*top_k, Some(5));
    }
}

#[test]
fn test_convert_distinct() {
    // MATCH (n) RETURN DISTINCT n
    let ast = Parser::parse("MATCH (n) RETURN DISTINCT n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let distinct_op = query.ops.iter().find(|op| matches!(op, QueryOp::Distinct));
    assert!(distinct_op.is_some());
}

#[test]
fn test_convert_with_embedding_parameter() {
    // SIMILAR TO $embedding LIMIT 10
    let ast = Parser::parse("SIMILAR TO $embedding LIMIT 10").unwrap();
    let mut converter = AstConverter::new();
    converter.bind(
        "embedding",
        ParameterValue::Embedding(Arc::from([0.1f32, 0.2, 0.3].as_slice())),
    );
    let query = converter.convert(&ast).unwrap();

    assert!(matches!(&query.ops[0], QueryOp::VectorSearch { k: 10, .. }));
}

#[test]
fn test_convert_error_missing_parameter() {
    // SIMILAR TO $embedding LIMIT 10 (without binding)
    let ast = Parser::parse("SIMILAR TO $embedding LIMIT 10").unwrap();
    let converter = AstConverter::new();
    let result = converter.convert(&ast);

    assert!(result.is_err());
}

// ========================================================================
// Convenience function tests
// ========================================================================

#[test]
fn test_parse_query() {
    let query = super::parse_query("MATCH (n:Person) RETURN n").unwrap();
    assert!(!query.ops.is_empty());
}

// ========================================================================
// Namespace scope lowering (Issue #3349, PR2b): AQL clause -> Query.scope
// ========================================================================

#[test]
fn convert_namespace_single_sets_single_scope() {
    use crate::core::namespace::{Namespace, NamespaceScope};
    let query = super::parse_query("USE NAMESPACE 'agent:a' MATCH (n:Person) RETURN n").unwrap();
    assert_eq!(
        query.scope,
        Some(NamespaceScope::Single(Namespace::new("agent:a").unwrap()))
    );
}

#[test]
fn convert_namespace_union_sets_list_scope() {
    use crate::core::namespace::{Namespace, NamespaceScope};
    let query =
        super::parse_query("USE NAMESPACE 'agent:a', 'shared' MATCH (n:Person) RETURN n").unwrap();
    assert_eq!(
        query.scope,
        Some(NamespaceScope::List(vec![
            Namespace::new("agent:a").unwrap(),
            Namespace::new("shared").unwrap(),
        ]))
    );
}

#[test]
fn convert_all_namespaces_sets_all_scope() {
    use crate::core::namespace::NamespaceScope;
    let query = super::parse_query("USE ALL NAMESPACES MATCH (n:Person) RETURN n").unwrap();
    assert_eq!(query.scope, Some(NamespaceScope::All));
}

#[test]
fn convert_bare_all_name_sets_all_scope() {
    use crate::core::namespace::NamespaceScope;
    // A lone `all` name is the no-filter selector (mirrors MCP `"all"`).
    let query = super::parse_query("USE NAMESPACE all MATCH (n:Person) RETURN n").unwrap();
    assert_eq!(query.scope, Some(NamespaceScope::All));
}

#[test]
fn convert_no_namespace_clause_leaves_scope_none() {
    let query = super::parse_query("MATCH (n:Person) RETURN n").unwrap();
    assert_eq!(query.scope, None);
}

#[test]
fn convert_malformed_namespace_name_is_error() {
    // A name outside the `[A-Za-z0-9._:/-]` charset is rejected at conversion
    // (structured INVALID_ARGUMENT), never silently accepted.
    let result = super::parse_query("USE NAMESPACE 'has space' MATCH (n:Person) RETURN n");
    assert!(matches!(
        result,
        Err(crate::core::error::Error::Namespace(
            crate::core::namespace::NamespaceError::InvalidName { .. }
        ))
    ));
}

#[test]
fn convert_namespace_scope_carried_on_vector_source() {
    // Regression pin (Issue #3349, PR2b): a non-MATCH source (vector
    // SIMILAR search) must still lower the `USE NAMESPACE` prefix onto
    // `Query.scope`. Flipping the general-path `Ok(Query { .., scope })`
    // site to `scope: None` would silently drop the namespace filter on
    // every vector query -- the lane's worst outcome -- and fail here.
    use crate::core::namespace::{Namespace, NamespaceScope};
    let query =
        super::parse_query("USE NAMESPACE 'agent:a' SIMILAR TO [0.1, 0.2, 0.3] LIMIT 10").unwrap();
    // Sanity: this really is the vector-source path, not a MATCH.
    assert!(matches!(&query.ops[0], QueryOp::VectorSearch { k: 10, .. }));
    assert_eq!(
        query.scope,
        Some(NamespaceScope::Single(Namespace::new("agent:a").unwrap()))
    );
}

#[test]
fn window_accumulator_grid_is_capped_over_aggregates() {
    // Warden: the executor allocates one accumulator per (window x aggregate)
    // before reading any data, so the aggregate count is a memory dimension
    // just like the window count. A short query naming many aggregates over a
    // wide, fine-grained range must be refused at convert time, allocating
    // nothing. 99_999 one-minute windows x 2 aggregates > MAX_WINDOWS.
    let aggs = ["COUNT(*)", "COUNT(*)"].join(", ");
    let aql = format!(
        "MATCH (v:N) WINDOW 1 minute OVER VALID_TIME FROM 0 TO 5999940000000 RETURN {aggs}"
    );
    let ast = Parser::parse(&aql).unwrap();
    let err = AstConverter::new().convert(&ast).unwrap_err().to_string();
    assert!(err.contains("window accumulators"), "{err}");

    // A single aggregate over the same range stays within the cap.
    let ok = format!(
        "MATCH (v:N) WINDOW 1 minute OVER VALID_TIME FROM 0 TO 5999940000000 RETURN COUNT(*)"
    );
    let ast = Parser::parse(&ok).unwrap();
    assert!(AstConverter::new().convert(&ast).is_ok());
}

#[test]
fn convert_namespace_scope_carried_on_window() {
    // Regression pin (Issue #3349, PR2b): the self-contained WINDOW
    // terminal op has its own early `return Ok(Query { .., scope })`;
    // flipping it to `scope: None` would silently drop the namespace
    // filter on temporal-window aggregates and fail here.
    use crate::core::namespace::{Namespace, NamespaceScope};
    let query = super::parse_query(
        "USE NAMESPACE 'agent:a' MATCH (p:Product) \
             WINDOW 1 month OVER VALID_TIME \
             FROM '2024-01-01T00:00:00Z' TO '2024-03-01T00:00:00Z' \
             RETURN AVG(p.price) AS avg_price",
    )
    .unwrap();
    assert!(matches!(
        &query.ops[..],
        [.., QueryOp::TemporalWindowAggregate(_)]
    ));
    assert_eq!(
        query.scope,
        Some(NamespaceScope::Single(Namespace::new("agent:a").unwrap()))
    );
}

#[test]
fn convert_namespace_scope_carried_on_align() {
    // Regression pin (Issue #3349, PR2b): the self-contained ALIGN
    // terminal op has its own early `return Ok(Query { .., scope })`;
    // flipping it to `scope: None` would silently drop the namespace
    // filter on temporal-align queries and fail here.
    use crate::core::namespace::{Namespace, NamespaceScope};
    let query = super::parse_query(
        "USE NAMESPACE 'agent:a' MATCH (p:Product) ALIGN OVERLAP \
             OVER VALID_TIME FROM '2024-01-01T00:00:00Z' TO '2024-02-01T00:00:00Z' \
             RETURN p.price",
    )
    .unwrap();
    assert!(matches!(&query.ops[..], [.., QueryOp::TemporalAlign(_)]));
    assert_eq!(
        query.scope,
        Some(NamespaceScope::Single(Namespace::new("agent:a").unwrap()))
    );
}

#[test]
fn convert_namespace_and_temporal_both_lower_onto_one_query() {
    // NIT (Issue #3349, PR2b): a namespace clause and an `AS OF` temporal
    // clause on the same query lower independently -- both must land on the
    // single resulting `Query` (scope AND temporal_context), neither
    // clobbering the other.
    use crate::core::namespace::{Namespace, NamespaceScope};
    // `AS OF` via the bare `parse_query` path takes microseconds since epoch
    // (1704067200000000 == 2024-01-01T00:00:00Z), mirroring the existing
    // `parse_query` temporal doc example.
    let query = super::parse_query(
        "USE NAMESPACE 'agent:a' AS OF 1704067200000000 MATCH (n:Person) RETURN n",
    )
    .unwrap();
    assert_eq!(
        query.scope,
        Some(NamespaceScope::Single(Namespace::new("agent:a").unwrap()))
    );
    // The temporal clause lowered too (valid-time set), not dropped.
    assert!(
        query.temporal_context.is_some(),
        "AS OF should lower onto temporal_context alongside the namespace scope"
    );
}

#[test]
fn test_parse_query_with_params() {
    use std::collections::HashMap;

    let mut params = HashMap::new();
    params.insert(
        "embedding".to_string(),
        ParameterValue::Embedding(Arc::from([0.1f32, 0.2, 0.3].as_slice())),
    );

    let query = super::parse_query_with_params("SIMILAR TO $embedding LIMIT 10", params).unwrap();
    assert!(matches!(&query.ops[0], QueryOp::VectorSearch { k: 10, .. }));
}

// ========================================================================
// Planner integration tests
// ========================================================================

#[test]
fn test_planner_integration_simple_match() {
    use crate::query::planner::{QueryPlanner, Statistics};
    use crate::storage::CurrentStorage;
    use std::sync::Arc;

    // Parse and convert
    let query = super::parse_query("MATCH (n:Person) RETURN n LIMIT 10").unwrap();

    // Create storage and planner
    let storage = Arc::new(CurrentStorage::new());
    let stats = Arc::new(Statistics::default());
    let planner = QueryPlanner::new(stats, storage);

    // Plan the query - should succeed
    let result = planner.plan(query);
    assert!(result.is_ok());

    let plan = result.unwrap();
    // Verify the plan has a valid root operation (not empty)
    assert!(!matches!(
        plan.root,
        crate::query::planner::PhysicalOp::Empty
    ));
}

#[test]
fn test_planner_integration_with_traversal() {
    use crate::query::planner::{QueryPlanner, Statistics};
    use crate::storage::CurrentStorage;
    use std::sync::Arc;

    // Parse and convert
    let query = super::parse_query("MATCH (n:Person)-[:KNOWS]->(m:Person) RETURN m").unwrap();

    // Create storage and planner
    let storage = Arc::new(CurrentStorage::new());
    let stats = Arc::new(Statistics::default());
    let planner = QueryPlanner::new(stats, storage);

    // Plan the query
    let result = planner.plan(query);
    assert!(result.is_ok());
}

#[test]
fn test_planner_integration_with_filter() {
    use crate::query::planner::{QueryPlanner, Statistics};
    use crate::storage::CurrentStorage;
    use std::sync::Arc;

    // Parse and convert
    let query = super::parse_query("MATCH (n:Person) WHERE n.age > 25 RETURN n LIMIT 10").unwrap();

    // Create storage and planner
    let storage = Arc::new(CurrentStorage::new());
    let stats = Arc::new(Statistics::default());
    let planner = QueryPlanner::new(stats, storage);

    // Plan the query
    let result = planner.plan(query);
    assert!(result.is_ok());
}

#[test]
fn test_planner_integration_temporal() {
    use crate::query::planner::{QueryPlanner, Statistics};
    use crate::storage::CurrentStorage;
    use std::sync::Arc;

    // Parse and convert - temporal query
    let query = super::parse_query("AS OF 1000000 MATCH (n:Person) RETURN n").unwrap();
    assert!(query.temporal_context.is_some());

    // Create storage and planner
    let storage = Arc::new(CurrentStorage::new());
    let stats = Arc::new(Statistics::default());
    let planner = QueryPlanner::new(stats, storage);

    // Plan the query
    let result = planner.plan(query);
    assert!(result.is_ok());

    let plan = result.unwrap();
    // Temporal queries should include temporal context in the plan
    assert!(plan.is_temporal());
}

#[test]
fn test_full_pipeline_parse_convert_plan() {
    use crate::query::planner::{QueryPlanner, Statistics};
    use crate::storage::CurrentStorage;
    use std::sync::Arc;

    // Complex query with multiple operations
    let aql = "MATCH (n:Person)-[:KNOWS*1..3]->(m:Person) WHERE n.age > 21 AND m.active = true RETURN m LIMIT 100";

    // Parse
    let ast = Parser::parse(aql).unwrap();

    // Convert
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    // Verify conversion produced expected operations
    assert!(
        query
            .ops
            .iter()
            .any(|op| matches!(op, QueryOp::ScanNodes { .. }))
    );
    assert!(
        query
            .ops
            .iter()
            .any(|op| matches!(op, QueryOp::TraverseOut { .. }))
    );
    assert!(query.ops.iter().any(|op| matches!(op, QueryOp::Filter(_))));
    assert!(query.ops.iter().any(|op| matches!(op, QueryOp::Limit(100))));

    // Plan
    let storage = Arc::new(CurrentStorage::new());
    let stats = Arc::new(Statistics::default());
    let planner = QueryPlanner::new(stats, storage);

    let plan = planner.plan(query).unwrap();
    // Verify the plan has a valid root operation (not empty)
    assert!(!matches!(
        plan.root,
        crate::query::planner::PhysicalOp::Empty
    ));
}

// ========================================================================
// ORDER BY conversion tests
// ========================================================================

#[test]
fn test_convert_order_by_property() {
    // MATCH (n:Person) RETURN n ORDER BY n.age DESC
    let ast = Parser::parse("MATCH (n:Person) RETURN n ORDER BY n.age DESC").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let sort_op = query
        .ops
        .iter()
        .find(|op| matches!(op, QueryOp::Sort { .. }));
    assert!(sort_op.is_some(), "Expected Sort operation");
    if let Some(QueryOp::Sort { key, descending }) = sort_op {
        assert!(
            matches!(key, SortKey::Property(p) if p == "age"),
            "Expected property key 'age'"
        );
        assert!(*descending, "Expected descending order");
    }
}

#[test]
fn test_convert_order_by_ascending() {
    // MATCH (n:Person) RETURN n ORDER BY n.name ASC
    let ast = Parser::parse("MATCH (n:Person) RETURN n ORDER BY n.name ASC").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let sort_op = query
        .ops
        .iter()
        .find(|op| matches!(op, QueryOp::Sort { .. }));
    assert!(sort_op.is_some(), "Expected Sort operation");
    if let Some(QueryOp::Sort { key, descending }) = sort_op {
        assert!(
            matches!(key, SortKey::Property(p) if p == "name"),
            "Expected property key 'name'"
        );
        assert!(!*descending, "Expected ascending order");
    }
}

#[test]
fn test_convert_order_by_score() {
    // SIMILAR TO [0.1, 0.2, 0.3] LIMIT 10 ORDER BY score DESC
    let ast = Parser::parse("SIMILAR TO [0.1, 0.2, 0.3] LIMIT 10 ORDER BY score DESC").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let sort_op = query
        .ops
        .iter()
        .find(|op| matches!(op, QueryOp::Sort { .. }));
    assert!(sort_op.is_some(), "Expected Sort operation");
    if let Some(QueryOp::Sort { key, descending }) = sort_op {
        assert!(matches!(key, SortKey::Score), "Expected Score key");
        assert!(*descending, "Expected descending order");
    }
}

#[test]
fn test_convert_order_by_multiple() {
    // MATCH (n) RETURN n ORDER BY n.age DESC, n.name ASC
    let ast = Parser::parse("MATCH (n) RETURN n ORDER BY n.age DESC, n.name ASC").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let sort_ops: Vec<_> = query
        .ops
        .iter()
        .filter(|op| matches!(op, QueryOp::Sort { .. }))
        .collect();

    assert_eq!(sort_ops.len(), 2, "Expected 2 Sort operations");

    // First sort by age DESC
    if let QueryOp::Sort { key, descending } = sort_ops[0] {
        assert!(
            matches!(key, SortKey::Property(p) if p == "age"),
            "First sort should be by age"
        );
        assert!(*descending, "First sort should be descending");
    }

    // Second sort by name ASC
    if let QueryOp::Sort { key, descending } = sort_ops[1] {
        assert!(
            matches!(key, SortKey::Property(p) if p == "name"),
            "Second sort should be by name"
        );
        assert!(!*descending, "Second sort should be ascending");
    }
}

#[test]
fn test_planner_integration_with_order_by() {
    use crate::query::planner::{QueryPlanner, Statistics};
    use crate::storage::CurrentStorage;
    use std::sync::Arc;

    // Parse and convert
    let query =
        super::parse_query("MATCH (n:Person) RETURN n ORDER BY n.age DESC LIMIT 10").unwrap();

    // Create storage and planner
    let storage = Arc::new(CurrentStorage::new());
    let stats = Arc::new(Statistics::default());
    let planner = QueryPlanner::new(stats, storage);

    // Plan the query - should succeed
    let result = planner.plan(query);
    assert!(result.is_ok(), "Planning should succeed");

    let plan = result.unwrap();
    assert!(!matches!(
        plan.root,
        crate::query::planner::PhysicalOp::Empty
    ));
}

// ========================================================================
// Issue #3979: AS OF / BETWEEN accept ISO 8601 literals
// ========================================================================

/// 2024-01-15T10:00:00Z in microseconds.
const T_2024_01_15_10: i64 = 1_705_312_800_000_000;

fn temporal_ctx(aql: &str) -> crate::query::plan::TemporalContext {
    let ast = Parser::parse(aql).unwrap();
    AstConverter::new()
        .convert(&ast)
        .unwrap()
        .temporal_context
        .expect("a temporal context")
}

#[test]
fn as_of_iso_matches_microseconds() {
    let iso = temporal_ctx("AS OF '2024-01-15T10:00:00Z' MATCH (n) RETURN n");
    let us = temporal_ctx("AS OF '1705312800000000' MATCH (n) RETURN n");
    assert_eq!(iso.valid_time_as_of, Some(Timestamp::from(T_2024_01_15_10)));
    assert_eq!(iso.valid_time_as_of, us.valid_time_as_of);
}

#[test]
fn as_of_two_arg_iso_sets_both_axes() {
    let ctx = temporal_ctx(
        "AS OF '2024-01-15T10:00:00Z', '2024-01-20T00:00:00+00:00' MATCH (n) RETURN n",
    );
    assert_eq!(ctx.valid_time_as_of, Some(Timestamp::from(T_2024_01_15_10)));
    assert_eq!(
        ctx.transaction_time_as_of,
        Some(Timestamp::from(1_705_708_800_000_000))
    );
}

#[test]
fn between_iso_and_bare_date() {
    let ctx = temporal_ctx("BETWEEN '2024-01-01' AND '2024-12-31T23:59:59Z' MATCH (n) RETURN n");
    let r = ctx.valid_time_between.expect("range");
    assert_eq!(r.start(), Timestamp::from(1_704_067_200_000_000));
    assert_eq!(r.end(), Timestamp::from(1_735_689_599_000_000));
}

#[test]
fn as_of_offset_is_normalised_to_utc() {
    let ctx = temporal_ctx("AS OF '2024-01-15T12:00:00+02:00' MATCH (n) RETURN n");
    assert_eq!(ctx.valid_time_as_of, Some(Timestamp::from(T_2024_01_15_10)));
}

#[test]
fn as_of_bad_timestamp_error_names_iso() {
    let ast = Parser::parse("AS OF 'yesterday' MATCH (n) RETURN n").unwrap();
    let err = AstConverter::new().convert(&ast).unwrap_err().to_string();
    assert!(err.contains("yesterday"), "{err}");
    assert!(err.contains("ISO"), "{err}");
}

#[test]
fn as_of_integer_and_bare_date_and_naive_datetime() {
    let int = temporal_ctx("AS OF 1705312800000000 MATCH (n) RETURN n");
    let naive = temporal_ctx("AS OF '2024-01-15T10:00:00' MATCH (n) RETURN n");
    let date = temporal_ctx("AS OF '2024-01-15' MATCH (n) RETURN n");
    assert_eq!(int.valid_time_as_of, Some(Timestamp::from(T_2024_01_15_10)));
    assert_eq!(naive.valid_time_as_of, int.valid_time_as_of);
    assert_eq!(
        date.valid_time_as_of,
        Some(Timestamp::from(1_705_276_800_000_000))
    );
}

#[test]
fn between_offset_bounds_are_normalised() {
    let ctx = temporal_ctx(
        "BETWEEN '2024-01-15T12:00:00+02:00' AND '2024-01-15T09:00:00-05:00' MATCH (n) RETURN n",
    );
    let r = ctx.valid_time_between.expect("range");
    assert_eq!(r.start(), Timestamp::from(T_2024_01_15_10));
    assert_eq!(r.end(), Timestamp::from(1_705_327_200_000_000));
}

#[test]
fn as_of_malformed_timestamps_are_rejected() {
    for bad in ["2024-13-45", "", "2024-01-15T25:00:00Z"] {
        let ast = Parser::parse(&format!("AS OF '{bad}' MATCH (n) RETURN n")).unwrap();
        assert!(AstConverter::new().convert(&ast).is_err(), "{bad:?}");
    }
}
