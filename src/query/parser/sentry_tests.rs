use super::*;

#[test]
fn test_parser_recursion_limit_nested_parens() {
    // 🎯 Target: Parser recursion depth limit (DoS protection)
    // 💣 Risk: Stack overflow from deeply nested queries
    // 🧪 Strategy: Construct a query exceeding MAX_RECURSION_DEPTH

    let depth = MAX_RECURSION_DEPTH + 1;
    let query = format!(
        "MATCH (n) WHERE {}(n.age > 10){} RETURN n",
        "(".repeat(depth),
        ")".repeat(depth)
    );

    let result = Parser::parse(&query);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.message.contains("Recursion limit exceeded"),
        "Expected recursion limit error, got: {}",
        err.message
    );
}

#[test]
fn test_parser_recursion_limit_nested_not() {
    // 🎯 Target: Parser recursion depth limit for unary operators
    // 💣 Risk: Stack overflow from deeply nested NOT operators

    let depth = MAX_RECURSION_DEPTH + 1;
    let query = format!(
        "MATCH (n) WHERE {}n.active = true RETURN n",
        "NOT ".repeat(depth)
    );

    let result = Parser::parse(&query);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.message.contains("Recursion limit exceeded"),
        "Expected recursion limit error, got: {}",
        err.message
    );
}

#[test]
fn test_parser_recursion_limit_boundary() {
    // 🧪 Strategy: Verify that exactly MAX_RECURSION_DEPTH is allowed

    let depth = MAX_RECURSION_DEPTH;
    // Note: We avoid adding an extra pair of parens around the expression itself
    // so that the total nesting depth is exactly `depth`.
    let query = format!(
        "MATCH (n) WHERE {}n.age > 10{} RETURN n",
        "(".repeat(depth),
        ")".repeat(depth)
    );

    let result = Parser::parse(&query);
    assert!(result.is_ok(), "Should accept recursion up to the limit");
}

#[test]
fn test_limit_zero_allowed() {
    // 🎯 Target: Boundary condition in parse_usize (n < 0 vs n <= 0)
    // 💣 Risk: LIMIT 0 should be valid but would fail if < became <=
    let query = Parser::parse("MATCH (n) RETURN n LIMIT 0").unwrap();
    assert_eq!(query.limit, Some(0));
}

#[test]
fn test_skip_zero_allowed() {
    // 🎯 Target: Boundary condition in parse_usize (n < 0 vs n <= 0)
    // 💣 Risk: SKIP 0 should be valid but would fail if < became <=
    let query = Parser::parse("MATCH (n) RETURN n SKIP 0").unwrap();
    assert_eq!(query.skip, Some(0));
}

#[test]
fn test_depth_range_equal_min_max() {
    // 🎯 Target: Boundary condition in parse_depth_range (min > max vs min >= max)
    // 💣 Risk: Range *2..2 (exact match syntax) would fail if > became >=
    let query = Parser::parse("MATCH (a)-[:REL*2..2]->(b) RETURN b").unwrap();

    if let SourceClause::Match(patterns) = &query.source {
        if let PatternElement::Relationship(rel) = &patterns[0].elements[1] {
            assert_eq!(
                rel.depth,
                Some(DepthSpec::Range { min: 2, max: 2 }),
                "Expected DepthSpec::Range {{ min: 2, max: 2 }}, got {:?}",
                rel.depth
            );
        } else {
            panic!("Expected relationship pattern");
        }
    } else {
        panic!("Expected Match clause");
    }
}

#[test]
fn test_spaced_negative_integer() {
    // 🎯 Target: Parser token interaction (Token::Dash -> IntegerLiteral)
    // 💣 Risk: Code path handling spaced negatives (e.g. RETURN - 5) is rarely exercised
    // compared to unspaced negatives handled by Lexer.
    let query = Parser::parse("MATCH (n) RETURN - 5").unwrap();
    let ret = query.return_clause.expect("Expected return clause");
    let item = &ret.items[0];
    // Use full equality check to avoid uncovered panic branches
    assert_eq!(item.expression, Expression::Literal(PropertyValue::Int(-5)));
}

#[test]
fn test_spaced_negative_float() {
    // 🎯 Target: Parser token interaction (Token::Dash -> FloatLiteral)
    let query = Parser::parse("MATCH (n) RETURN - 5.5").unwrap();
    let ret = query.return_clause.expect("Expected return clause");
    let item = &ret.items[0];
    assert_eq!(
        item.expression,
        Expression::Literal(PropertyValue::Float(-5.5))
    );
}

#[test]
fn test_spaced_negative_in_float_list() {
    // 🎯 Target: parse_float_list state machine
    // 💣 Risk: Ensure list parsing doesn't break on spaced negatives
    let query = Parser::parse("SIMILAR TO [ - 1.0, - 2.0 ] LIMIT 1").unwrap();
    // Construct expected source clause to avoid partial matching with panic
    let expected_source = SourceClause::VectorSearch {
        embedding: EmbeddingRef::Literal(Arc::from(vec![-1.0, -2.0])),
        metric: None,
        limit: 1,
    };
    assert_eq!(query.source, expected_source);
}

#[test]
fn test_unbounded_max_depth() {
    // 🎯 Target: parse_depth_range logic for missing max
    // 💣 Risk: Ensure *1.. is treated as 1..MAX (unbounded)
    let query = Parser::parse("MATCH (a)-[:REL*1..]->(b) RETURN b").unwrap();

    let SourceClause::Match(patterns) = query.source else {
        panic!("Expected Match clause");
    };

    // Construct expected relationship pattern to verify
    // Parser defaults: variable=None, direction=Outgoing (due to ->), depth=1..MAX/2
    let expected_rel = PatternElement::Relationship(RelationshipPattern {
        variable: None,
        rel_type: Some("REL".to_string()),
        direction: RelationshipDirection::Outgoing,
        depth: Some(DepthSpec::Range {
            min: 1,
            max: usize::MAX / 2,
        }),
    });

    // Element 1 is the relationship
    assert_eq!(patterns[0].elements[1], expected_rel);
}

// =====================================================
// Temporal Join / Align Clause Tests (Issue #3379)
// =====================================================

#[test]
fn test_parse_align_events_mode() {
    let query = Parser::parse(
        "MATCH (o:Purchase)-[:PLACED_BY]->(c:Customer) \
             ALIGN EVENTS DRIVER o \
             OVER VALID_TIME FROM '2024-01-01T00:00:00Z' TO '2025-01-01T00:00:00Z' \
             AS OF SYSTEM_TIME '2024-06-01T00:00:00Z' \
             RETURN o.total, c.tier AS tier",
    )
    .expect("parses");
    let align = query.align.expect("has align clause");
    assert_eq!(align.mode, AlignMode::Events);
    assert_eq!(align.driver.as_deref(), Some("o"));
    assert!(align.as_of_system_time.is_some());
    assert_eq!(align.items.len(), 2);
    assert_eq!(align.items[0].var, "o");
    assert_eq!(align.items[0].key.as_deref(), Some("total"));
    assert_eq!(align.items[1].var, "c");
    assert_eq!(align.items[1].alias.as_deref(), Some("tier"));
    // A terminal clause: no separate RETURN clause is parsed.
    assert!(query.return_clause.is_none());
}

#[test]
fn test_parse_align_overlap_mode_no_driver() {
    let query = Parser::parse(
        "MATCH (p:Product) ALIGN OVERLAP \
             OVER VALID_TIME FROM '2024-01-01T00:00:00Z' TO '2024-06-01T00:00:00Z' \
             RETURN p.price",
    )
    .expect("parses");
    let align = query.align.expect("has align clause");
    assert_eq!(align.mode, AlignMode::Overlap);
    assert!(align.driver.is_none());
    assert!(align.as_of_system_time.is_none());
    assert_eq!(align.items.len(), 1);
    assert_eq!(align.items[0].var, "p");
    assert_eq!(align.items[0].key.as_deref(), Some("price"));
}

#[test]
fn test_parse_align_rejects_trailing_clause_and_bad_mode() {
    // No trailing read clauses after ALIGN ... RETURN.
    assert!(
        Parser::parse(
            "MATCH (p:Product) ALIGN OVERLAP \
             OVER VALID_TIME FROM '2024-01-01T00:00:00Z' TO '2024-06-01T00:00:00Z' \
             RETURN p.price LIMIT 5",
        )
        .is_err()
    );
    // Unknown mode word.
    assert!(
        Parser::parse(
            "MATCH (p:Product) ALIGN SIDEWAYS \
             OVER VALID_TIME FROM '2024-01-01T00:00:00Z' TO '2024-06-01T00:00:00Z' \
             RETURN p.price",
        )
        .is_err()
    );
}
