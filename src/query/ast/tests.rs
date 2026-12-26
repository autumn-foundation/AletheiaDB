use super::*;

// =====================================================
// QueryAst Tests
// =====================================================

#[test]
fn test_query_ast_new() {
    let source = SourceClause::Match(vec![Pattern::node(NodePattern::var("n"))]);
    let query = QueryAst::new(source);

    assert!(query.temporal.is_none());
    assert!(query.rank.is_none());
    assert!(query.where_clause.is_none());
    assert!(query.return_clause.is_none());
    assert!(query.order.is_none());
    assert!(query.skip.is_none());
    assert!(query.limit.is_none());
}

#[test]
fn test_query_ast_with_temporal() {
    let source = SourceClause::Match(vec![Pattern::node(NodePattern::var("n"))]);
    let query = QueryAst::new(source).with_temporal(TemporalClause::AsOf {
        valid_time: TimestampLiteral::String("2024-01-15".to_string()),
        transaction_time: None,
    });

    assert!(query.is_temporal());
}

#[test]
fn test_query_ast_has_vector_ops() {
    // Vector search
    let query = QueryAst::new(SourceClause::VectorSearch {
        embedding: EmbeddingRef::Parameter("emb".to_string()),
        metric: None,
        limit: 10,
    });
    assert!(query.has_vector_ops());

    // Find similar
    let query = QueryAst::new(SourceClause::FindSimilar {
        node_ref: NodeRef::Identifier("n".to_string()),
        limit: 10,
    });
    assert!(query.has_vector_ops());

    // Match with rank
    let query = QueryAst::new(SourceClause::Match(vec![Pattern::node(NodePattern::var(
        "n",
    ))]))
    .with_rank(RankClause {
        embedding: EmbeddingRef::Parameter("emb".to_string()),
        metric: None,
        top_k: Some(10),
    });
    assert!(query.has_vector_ops());

    // Plain match
    let query = QueryAst::new(SourceClause::Match(vec![Pattern::node(NodePattern::var(
        "n",
    ))]));
    assert!(!query.has_vector_ops());
}

// =====================================================
// Pattern Tests
// =====================================================

#[test]
fn test_node_pattern_empty() {
    let node = NodePattern::empty();
    assert!(node.variable.is_none());
    assert!(node.label.is_none());
    assert!(node.properties.is_none());
}

#[test]
fn test_node_pattern_var() {
    let node = NodePattern::var("n");
    assert_eq!(node.variable, Some("n".to_string()));
    assert!(node.label.is_none());
}

#[test]
fn test_node_pattern_with_label() {
    let node = NodePattern::with_label("n", "Person");
    assert_eq!(node.variable, Some("n".to_string()));
    assert_eq!(node.label, Some("Person".to_string()));
}

#[test]
fn test_node_pattern_with_properties() {
    let props = vec![(
        "name".to_string(),
        PropertyValue::String("Alice".to_string()),
    )];
    let node = NodePattern::with_label("n", "Person").with_properties(props.clone());
    assert_eq!(node.properties, Some(props));
}

#[test]
fn test_relationship_pattern_outgoing() {
    let rel = RelationshipPattern::outgoing().with_type("KNOWS");
    assert_eq!(rel.direction, RelationshipDirection::Outgoing);
    assert_eq!(rel.rel_type, Some("KNOWS".to_string()));
}

#[test]
fn test_relationship_pattern_incoming() {
    let rel = RelationshipPattern::incoming().with_type("FOLLOWS");
    assert_eq!(rel.direction, RelationshipDirection::Incoming);
    assert_eq!(rel.rel_type, Some("FOLLOWS".to_string()));
}

#[test]
fn test_relationship_pattern_both() {
    let rel = RelationshipPattern::both();
    assert_eq!(rel.direction, RelationshipDirection::Both);
}

#[test]
fn test_relationship_pattern_with_depth() {
    let rel = RelationshipPattern::outgoing()
        .with_type("KNOWS")
        .with_depth(DepthSpec::range(1, 3).unwrap());
    assert_eq!(rel.depth, Some(DepthSpec::Range { min: 1, max: 3 }));
}

#[test]
fn test_pattern_chain() {
    let pattern = Pattern::node(NodePattern::var("a"))
        .then(
            RelationshipPattern::outgoing().with_type("KNOWS"),
            NodePattern::var("b"),
        )
        .then(
            RelationshipPattern::outgoing().with_type("LIKES"),
            NodePattern::var("c"),
        );

    assert_eq!(pattern.elements.len(), 5); // a, -[:KNOWS]->, b, -[:LIKES]->, c
}

// =====================================================
// Predicate Tests
// =====================================================

#[test]
fn test_predicate_comparison() {
    let pred = PredicateExpr::eq(Expression::property("n", "age"), Expression::int(30));

    assert!(matches!(pred, PredicateExpr::Comparison { .. }));
}

#[test]
fn test_predicate_and() {
    let p1 = PredicateExpr::eq(Expression::property("n", "age"), Expression::int(30));
    let p2 = PredicateExpr::eq(
        Expression::property("n", "name"),
        Expression::string("Alice"),
    );

    let combined = p1.and(p2);
    assert!(matches!(combined, PredicateExpr::And(_, _)));
}

#[test]
fn test_predicate_or() {
    let p1 = PredicateExpr::eq(Expression::property("n", "age"), Expression::int(30));
    let p2 = PredicateExpr::eq(Expression::property("n", "age"), Expression::int(40));

    let combined = p1.or(p2);
    assert!(matches!(combined, PredicateExpr::Or(_, _)));
}

#[test]
fn test_predicate_not() {
    let pred = PredicateExpr::eq(
        Expression::property("n", "active"),
        Expression::literal(PropertyValue::Bool(true)),
    );
    let negated = !pred;
    assert!(matches!(negated, PredicateExpr::Not(_)));
}

// =====================================================
// Return Clause Tests
// =====================================================

#[test]
fn test_return_clause() {
    let items = vec![
        ReturnItem::new(Expression::property("n", "name")),
        ReturnItem::new(Expression::property("n", "age")).with_alias("years"),
    ];
    let ret = ReturnClause::new(items);

    assert!(!ret.distinct);
    assert_eq!(ret.items.len(), 2);
    assert_eq!(ret.items[1].alias, Some("years".to_string()));
}

#[test]
fn test_return_clause_distinct() {
    let items = vec![ReturnItem::new(Expression::property("n", "name"))];
    let ret = ReturnClause::new(items).distinct();
    assert!(ret.distinct);
}

// =====================================================
// Order Clause Tests
// =====================================================

#[test]
fn test_order_clause() {
    let items = vec![
        OrderItem::desc(Expression::property("n", "age")),
        OrderItem::asc(Expression::property("n", "name")),
    ];
    let order = OrderClause::new(items);

    assert_eq!(order.items.len(), 2);
    assert!(order.items[0].descending);
    assert!(!order.items[1].descending);
}

// =====================================================
// Property Value Tests
// =====================================================

#[test]
fn test_property_value_from() {
    let _v: PropertyValue = true.into();
    let _v: PropertyValue = 42i64.into();
    let _v: PropertyValue = 2.71f64.into();
    let _v: PropertyValue = "hello".into();
    let _v: PropertyValue = String::from("world").into();
}

// =====================================================
// Temporal Clause Tests
// =====================================================

#[test]
fn test_temporal_as_of() {
    let temporal = TemporalClause::AsOf {
        valid_time: TimestampLiteral::String("2024-01-15T10:00:00Z".to_string()),
        transaction_time: Some(TimestampLiteral::Integer(1705315200000)),
    };

    if let TemporalClause::AsOf {
        valid_time,
        transaction_time,
    } = temporal
    {
        assert!(matches!(valid_time, TimestampLiteral::String(_)));
        assert!(transaction_time.is_some());
    }
}

#[test]
fn test_temporal_between() {
    let temporal = TemporalClause::Between {
        start: TimestampLiteral::String("2024-01-01".to_string()),
        end: TimestampLiteral::String("2024-12-31".to_string()),
    };

    assert!(matches!(temporal, TemporalClause::Between { .. }));
}

// =====================================================
// Embedding Ref Tests
// =====================================================

#[test]
fn test_embedding_ref_parameter() {
    let emb = EmbeddingRef::Parameter("embedding".to_string());
    assert!(matches!(emb, EmbeddingRef::Parameter(_)));
}

#[test]
fn test_embedding_ref_literal() {
    let emb = EmbeddingRef::Literal(Arc::from([0.1f32, 0.2, 0.3].as_slice()));
    if let EmbeddingRef::Literal(arr) = emb {
        assert_eq!(arr.len(), 3);
    }
}

// =====================================================
// Depth Spec Tests
// =====================================================

#[test]
fn test_depth_spec() {
    assert_eq!(DepthSpec::one(), DepthSpec::Exact(1));
    assert_eq!(DepthSpec::exact(3), DepthSpec::Exact(3));
    assert_eq!(
        DepthSpec::range(1, 5).unwrap(),
        DepthSpec::Range { min: 1, max: 5 }
    );
    assert!(DepthSpec::range(5, 1).is_err()); // min > max should fail
}
