use super::*;
use crate::core::NodeId;
use crate::query::parser::Parser;

#[test]
fn test_start_node_optimization_with_parameter() {
    // 🎯 Target: convert_first_node optimization for id lookup
    // 💣 Risk: Optimization missed when using parameters -> full scan -> slow
    // 🧪 Strategy: Bind a parameter for ID and check for QueryOp::StartNode

    let ast = Parser::parse("MATCH (n {id: $id}) RETURN n").unwrap();
    let mut converter = AstConverter::new();
    converter.bind("id", ParameterValue::NodeId(NodeId::new(123).unwrap()));

    let query = converter.convert(&ast).unwrap();

    // Should optimize to StartNode(123)
    let has_start_node = query.ops.iter().any(|op| match op {
        QueryOp::StartNode(id) => id.as_u64() == 123,
        _ => false,
    });

    assert!(
        has_start_node,
        "Query should be optimized to use StartNode when id is a parameter. Ops: {:?}",
        query.ops
    );
}

#[test]
fn test_comparison_asymmetry() {
    // 🎯 Target: convert_comparison
    // 💣 Risk: Inconvenient API (WHERE 1 = n.a fails)
    // 🧪 Strategy: Try WHERE value = property and assert success

    let ast = Parser::parse("MATCH (n) WHERE 1 = n.age RETURN n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast);

    assert!(
        query.is_ok(),
        "Comparison should be symmetric (value = property). Error: {:?}",
        query.err()
    );

    let query = query.unwrap();
    let has_filter = query.ops.iter().any(|op| match op {
        QueryOp::Filter(Predicate::Eq { key, .. }) => key == "age",
        _ => false,
    });
    assert!(has_filter, "Should produce equality filter for age");
}

#[test]
fn test_invalid_node_id_in_match() {
    // 🎯 Target: convert_first_node with invalid ID
    // 💣 Risk: Undefined behavior or panic
    // 🧪 Strategy: Use negative ID (invalid for u64 NodeId)

    let ast = Parser::parse("MATCH (n {id: -1}) RETURN n").unwrap();
    let converter = AstConverter::new();
    let result = converter.convert(&ast);

    // Should handle gracefully (error or empty result), but definitely not panic
    // Currently expect error because NodeId::new fails
    assert!(result.is_err());
}

#[test]
fn test_duplicate_property_keys() {
    // 🎯 Target: convert_first_node property handling
    // 💣 Risk: Ambiguous behavior
    // 🧪 Strategy: Use duplicate keys

    let ast = Parser::parse("MATCH (n {a: 1, a: 2}) RETURN n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    // Should produce two filters
    let filters = query
        .ops
        .iter()
        .filter(|op| matches!(op, QueryOp::Filter(_)))
        .count();
    // convert_first_node generates QueryOp::Filter for each property
    assert_eq!(filters, 2);
}

#[test]
fn test_start_node_optimization_preserves_filters() {
    // 🎯 Target: convert_first_node optimization correctness
    // 💣 Risk: Optimization drops other filters (e.g. {id: 1, active: true} -> active ignored)
    // 🧪 Strategy: Bind parameter for ID, add another property, verify both StartNode and Filter present

    let ast = Parser::parse("MATCH (n {id: $id, active: true}) RETURN n").unwrap();
    let mut converter = AstConverter::new();
    converter.bind("id", ParameterValue::NodeId(NodeId::new(123).unwrap()));

    let query = converter.convert(&ast).unwrap();

    let has_start_node = query
        .ops
        .iter()
        .any(|op| matches!(op, QueryOp::StartNode(_)));
    let has_filter = query
        .ops
        .iter()
        .any(|op| matches!(op, QueryOp::Filter(Predicate::Eq { key, .. }) if key == "active"));

    assert!(has_start_node, "Should use StartNode");
    assert!(has_filter, "Should preserve 'active' filter");
}

#[test]
fn test_start_node_optimization_with_integer_parameter() {
    // 🎯 Target: convert_first_node optimization with Integer value
    // 💣 Risk: Integer parameters (common from JSON) not optimizing
    // 🧪 Strategy: Bind ParameterValue::Value(Int) instead of NodeId

    let ast = Parser::parse("MATCH (n {id: $id}) RETURN n").unwrap();
    let mut converter = AstConverter::new();
    converter.bind("id", ParameterValue::Value(PredicateValue::Int(123)));

    let query = converter.convert(&ast).unwrap();

    let has_start_node = query.ops.iter().any(|op| match op {
        QueryOp::StartNode(id) => id.as_u64() == 123,
        _ => false,
    });
    assert!(has_start_node, "Should optimize Int parameter to StartNode");
}

#[test]
fn test_symmetric_comparison_operators() {
    // 🎯 Target: convert_comparison operator flipping
    // 💣 Risk: Incorrect logic (e.g., < becomes > instead of >)
    // 🧪 Strategy: Test all inequalities in swapped position

    let cases = vec![
        (
            "10 = n.a",
            Predicate::Eq {
                key: "a".to_string(),
                value: PredicateValue::Int(10),
            },
        ),
        (
            "10 <> n.a",
            Predicate::Ne {
                key: "a".to_string(),
                value: PredicateValue::Int(10),
            },
        ),
        (
            "10 > n.a",
            Predicate::Lt {
                key: "a".to_string(),
                value: PredicateValue::Int(10),
            },
        ), // 10 > a  => a < 10
        (
            "10 >= n.a",
            Predicate::Lte {
                key: "a".to_string(),
                value: PredicateValue::Int(10),
            },
        ), // 10 >= a => a <= 10
        (
            "10 < n.a",
            Predicate::Gt {
                key: "a".to_string(),
                value: PredicateValue::Int(10),
            },
        ), // 10 < a  => a > 10
        (
            "10 <= n.a",
            Predicate::Gte {
                key: "a".to_string(),
                value: PredicateValue::Int(10),
            },
        ), // 10 <= a => a >= 10
    ];

    for (query_str, expected) in cases {
        let full_query = format!("MATCH (n) WHERE {query_str} RETURN n");
        let ast = Parser::parse(&full_query).unwrap();
        let converter = AstConverter::new();
        let query = converter.convert(&ast).unwrap();

        let found = query.ops.iter().any(|op| {
            if let QueryOp::Filter(pred) = op {
                *pred == expected
            } else {
                false
            }
        });
        assert!(
            found,
            "Failed to convert '{query_str}'. Expected {expected:?}"
        );
    }
}

#[test]
fn test_comparison_invalid_syntax() {
    // 🎯 Target: convert_comparison error path
    // 💣 Risk: Panic or incorrect behavior on invalid syntax
    // 🧪 Strategy: Compare two literals

    let ast = Parser::parse("MATCH (n) WHERE 1 = 1 RETURN n").unwrap();
    let converter = AstConverter::new();
    let result = converter.convert(&ast);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Comparison must involve a property")
    );
}

#[test]
fn test_comparison_with_parameter_resolution() {
    // 🎯 Target: expression_to_predicate_value with parameter
    // 💣 Risk: Parameters not resolving in WHERE clause
    // 🧪 Strategy: Use parameter in WHERE

    let ast = Parser::parse("MATCH (n) WHERE n.age = $age RETURN n").unwrap();
    let mut converter = AstConverter::new();
    converter.bind("age", ParameterValue::Value(PredicateValue::Int(30)));
    let query = converter.convert(&ast).unwrap();

    let found = query.ops.iter().any(|op| {
        matches!(
            op,
            QueryOp::Filter(Predicate::Eq {
                value: PredicateValue::Int(30),
                ..
            })
        )
    });
    assert!(found, "Should resolve parameter in comparison");

    // Also test swapped with parameter
    let ast_swapped = Parser::parse("MATCH (n) WHERE $age = n.age RETURN n").unwrap();
    let query_swapped = converter.convert(&ast_swapped).unwrap();
    let found_swapped = query_swapped.ops.iter().any(|op| {
        matches!(
            op,
            QueryOp::Filter(Predicate::Eq {
                value: PredicateValue::Int(30),
                ..
            })
        )
    });
    assert!(
        found_swapped,
        "Should resolve parameter in swapped comparison"
    );
}

#[test]
fn test_parameter_not_found_error() {
    // 🎯 Target: expression_to_predicate_value error path
    // 💣 Risk: Silent failure or panic on missing parameter
    // 🧪 Strategy: Use unbound parameter

    let ast = Parser::parse("MATCH (n) WHERE n.age = $missing RETURN n").unwrap();
    let converter = AstConverter::new();
    let result = converter.convert(&ast);
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("missing"));
    assert!(err.contains("not found"));
}

#[test]
fn test_start_node_optimization_preserves_labels() {
    // 🎯 Target: convert_first_node optimization security
    // 💣 Risk: Optimization drops label check (e.g. MATCH (n:Secret {id: 1}) returns node 1 even if not Secret)
    // 🧪 Strategy: Bind parameter for ID, include label, verify both StartNode and FilterLabel present

    let ast = Parser::parse("MATCH (n:Secret {id: $id}) RETURN n").unwrap();
    let mut converter = AstConverter::new();
    converter.bind("id", ParameterValue::NodeId(NodeId::new(123).unwrap()));

    let query = converter.convert(&ast).unwrap();

    let has_start_node = query
        .ops
        .iter()
        .any(|op| matches!(op, QueryOp::StartNode(_)));
    let has_label_filter = query
        .ops
        .iter()
        .any(|op| matches!(op, QueryOp::FilterLabel(label) if label == "Secret"));

    assert!(has_start_node, "Should use StartNode");
    assert!(has_label_filter, "Should preserve 'Secret' label check");
}

#[test]
fn test_pagination_order() {
    // 🎯 Target: convert_pagination order (Skip before Limit)
    // 💣 Risk: Semantic change (Skip 5 then Take 10 vs Take 10 then Skip 5)
    // 🧪 Strategy: Parse query with both and check IR order

    let ast = Parser::parse("MATCH (n) RETURN n SKIP 5 LIMIT 10").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let skip_idx = query
        .ops
        .iter()
        .position(|op| matches!(op, QueryOp::Skip(_)));
    let limit_idx = query
        .ops
        .iter()
        .position(|op| matches!(op, QueryOp::Limit(_)));

    assert!(skip_idx.is_some(), "Skip op missing");
    assert!(limit_idx.is_some(), "Limit op missing");

    assert!(
        skip_idx.unwrap() < limit_idx.unwrap(),
        "Skip operation must precede Limit operation"
    );
}

#[test]
fn test_filter_before_project() {
    // 🎯 Target: Pipeline order (Filter before Project)
    // 💣 Risk: Filtering on projected-away columns
    // 🧪 Strategy: Parse query with WHERE and RETURN specific property

    let ast = Parser::parse("MATCH (n) WHERE n.age > 10 RETURN n.name").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let filter_idx = query
        .ops
        .iter()
        .position(|op| matches!(op, QueryOp::Filter(_)));
    let project_idx = query
        .ops
        .iter()
        .position(|op| matches!(op, QueryOp::Project(_)));

    assert!(filter_idx.is_some(), "Filter op missing");
    assert!(project_idx.is_some(), "Project op missing");

    assert!(
        filter_idx.unwrap() < project_idx.unwrap(),
        "Filter operation must precede Project operation"
    );
}

#[test]
fn test_project_after_sort_and_pagination() {
    // 🎯 Target: Pipeline order (Project last)
    // 💣 Risk: Sorting on projected-away properties (Issue #4084)
    // 🧪 Strategy: Parse a query that sorts by a property RETURN does not name

    for distinct in ["", "DISTINCT "] {
        let aql = format!(
            "MATCH (n:P) RETURN {distinct}n.name ORDER BY n.age DESC, n.email SKIP 1 LIMIT 3"
        );
        let ast = Parser::parse(&aql).unwrap();
        let ops = AstConverter::new().convert(&ast).unwrap().ops;
        let from_sort = ops
            .iter()
            .position(|op| matches!(op, QueryOp::Sort { .. }))
            .expect("Sort op missing");
        assert!(
            matches!(
                &ops[from_sort..],
                [
                    QueryOp::Sort { .. },
                    QueryOp::Sort { .. },
                    QueryOp::Skip(1),
                    QueryOp::Limit(3),
                    QueryOp::Project(_)
                ]
            ),
            "{aql}: {ops:?}"
        );
    }
}

#[test]
fn test_inline_property_filter_does_not_use_start_node() {
    // 🎯 Target: convert_first_node "id" check
    // 💣 Risk: Treating other properties as ID -> StartNode optimization -> Wrong results
    // 🧪 Strategy: Match with inline property (not id), ensure StartNode is NOT used.

    let ast = Parser::parse("MATCH (n {age: 30}) RETURN n").unwrap();
    let converter = AstConverter::new();
    let query = converter.convert(&ast).unwrap();

    let has_start_node = query
        .ops
        .iter()
        .any(|op| matches!(op, QueryOp::StartNode(_)));
    assert!(
        !has_start_node,
        "Should not use StartNode for non-id property"
    );

    // Also ensure it produces a Filter
    let has_filter = query.ops.iter().any(|op| matches!(op, QueryOp::Filter(_)));
    assert!(has_filter, "Should produce Filter for age");
}

#[test]
#[should_panic(expected = "convert_logic_predicate called on non-logic expr")]
fn test_convert_logic_predicate_unreachable() {
    let converter = AstConverter::new();
    let expr = PredicateExpr::Exists(crate::query::ast::PropertyAccess {
        variable: "n".to_string(),
        property: "prop".to_string(),
    });
    let _ = converter.convert_logic_predicate(&expr, &EdgeScope::default());
}

#[test]
#[should_panic(expected = "convert_string_predicate called on non-string expr")]
fn test_convert_string_predicate_unreachable() {
    let converter = AstConverter::new();
    let expr = PredicateExpr::Exists(crate::query::ast::PropertyAccess {
        variable: "n".to_string(),
        property: "prop".to_string(),
    });
    let _ = converter.convert_string_predicate(&expr, &EdgeScope::default());
}

/// Labels and inline properties of a later node become filters right after
/// the hop that reaches it, and `WHERE` conditions follow them.
#[test]
fn later_node_constraints_follow_their_hop() {
    let ast =
        Parser::parse("MATCH (a)-[:R]->(b:B {id: $id, k: 1})-[:R]->(c:C) WHERE b.x = 2 RETURN c")
            .unwrap();
    let id = NodeId::new(7).unwrap();
    for param in [
        ParameterValue::NodeId(id),
        ParameterValue::Value(PredicateValue::Int(7)),
    ] {
        let mut converter = AstConverter::new();
        converter.bind("id", param);
        let ops = converter.convert(&ast).unwrap().ops;
        let hop = QueryOp::TraverseOut {
            label: Some("R".to_string()),
            depth: TraversalDepth::Exact(1),
        };
        let filters = |ops: &[QueryOp]| format!("{ops:?}");
        assert_eq!(
            filters(&ops[1..8]),
            filters(&[
                hop.clone(),
                QueryOp::FilterLabel("B".to_string()),
                QueryOp::Filter(Predicate::HasNodeId(id)),
                QueryOp::Filter(Predicate::eq("k", 1i64)),
                QueryOp::Filter(Predicate::eq("x", 2i64)),
                hop,
                QueryOp::FilterLabel("C".to_string()),
            ])
        );
    }
}

#[test]
fn inline_id_refuses_a_value_that_is_not_a_node_id() {
    let ast = Parser::parse("MATCH (a {id: $id}) RETURN a").unwrap();
    for param in [
        ParameterValue::Value(PredicateValue::String("x".to_string())),
        ParameterValue::Embedding(Arc::from([0.1f32].as_slice())),
    ] {
        let mut converter = AstConverter::new();
        converter.bind("id", param);
        assert!(converter.convert(&ast).is_err());
    }
}
