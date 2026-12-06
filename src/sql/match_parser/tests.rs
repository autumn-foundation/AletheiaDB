use super::*;

#[test]
fn test_extract_no_match() {
    let result = extract_match_clauses("SELECT * FROM nodes WHERE x = 1").unwrap();
    assert!(result.patterns.is_empty());
    assert_eq!(result.cleaned_sql, "SELECT * FROM nodes WHERE x = 1");
}

#[test]
fn test_extract_simple_outgoing() {
    let result = extract_match_clauses(
        "SELECT * FROM nodes AS a MATCH (a)-[:KNOWS]->(b) WHERE a.name = 'Alice'",
    )
    .unwrap();

    assert_eq!(result.patterns.len(), 1);
    assert_eq!(result.patterns[0].source_alias, "a");
    assert_eq!(result.patterns[0].target_alias, "b");
    assert_eq!(result.patterns[0].edge_type, Some("KNOWS".to_string()));
    assert_eq!(result.patterns[0].direction, PatternDirection::Outgoing);
    assert_eq!(result.patterns[0].depth, TraversalDepth::Exact(1));

    // Cleaned SQL should not contain MATCH
    assert!(!result.cleaned_sql.to_uppercase().contains("MATCH"));
    assert!(result.cleaned_sql.contains("WHERE"));
}

#[test]
fn test_extract_incoming() {
    let result =
        extract_match_clauses("SELECT * FROM nodes AS child MATCH (parent)<-[:PARENT_OF]-(child)")
            .unwrap();

    assert_eq!(result.patterns.len(), 1);
    assert_eq!(result.patterns[0].direction, PatternDirection::Incoming);
    assert_eq!(result.patterns[0].edge_type, Some("PARENT_OF".to_string()));
}

#[test]
fn test_extract_bidirectional() {
    let result =
        extract_match_clauses("SELECT * FROM nodes AS n MATCH (n)-[:RELATED]-(related)").unwrap();

    assert_eq!(result.patterns.len(), 1);
    assert_eq!(result.patterns[0].direction, PatternDirection::Both);
}

#[test]
fn test_extract_with_variable_depth() {
    let result =
        extract_match_clauses("SELECT * FROM nodes AS a MATCH (a)-[:KNOWS*1..3]->(b)").unwrap();

    assert_eq!(
        result.patterns[0].depth,
        TraversalDepth::Range { min: 1, max: 3 }
    );
}

#[test]
fn test_extract_exact_depth() {
    let result =
        extract_match_clauses("SELECT * FROM nodes AS a MATCH (a)-[:KNOWS*2]->(b)").unwrap();

    assert_eq!(result.patterns[0].depth, TraversalDepth::Exact(2));
}

#[test]
fn test_extract_unbounded() {
    let result =
        extract_match_clauses("SELECT * FROM nodes AS a MATCH (a)-[:KNOWS*]->(b)").unwrap();

    assert_eq!(result.patterns[0].depth, TraversalDepth::Variable);
}

#[test]
fn test_extract_open_min() {
    let result =
        extract_match_clauses("SELECT * FROM nodes AS a MATCH (a)-[:KNOWS*2..]->(b)").unwrap();

    assert_eq!(
        result.patterns[0].depth,
        TraversalDepth::Range {
            min: 2,
            max: DEFAULT_MAX_DEPTH
        }
    );
}

#[test]
fn test_extract_open_max() {
    let result =
        extract_match_clauses("SELECT * FROM nodes AS a MATCH (a)-[:KNOWS*..3]->(b)").unwrap();

    assert_eq!(
        result.patterns[0].depth,
        TraversalDepth::Range { min: 1, max: 3 }
    );
}

#[test]
fn test_match_inside_string_ignored() {
    let result =
        extract_match_clauses("SELECT * FROM nodes WHERE name = 'MATCH (a)-[:X]->(b)'").unwrap();

    assert!(result.patterns.is_empty());
}

#[test]
fn test_case_insensitive_match() {
    let result = extract_match_clauses("SELECT * FROM nodes AS a match (a)-[:KNOWS]->(b)").unwrap();

    assert_eq!(result.patterns.len(), 1);
}

#[test]
fn test_to_query_op_outgoing() {
    let pattern = GraphPattern {
        source_alias: "a".to_string(),
        target_alias: "b".to_string(),
        edge_type: Some("KNOWS".to_string()),
        direction: PatternDirection::Outgoing,
        depth: TraversalDepth::Exact(1),
    };

    let op = pattern.to_query_op();
    assert!(matches!(
        op,
        QueryOp::TraverseOut {
            label: Some(ref l),
            depth: TraversalDepth::Exact(1),
        } if l == "KNOWS"
    ));
}

#[test]
fn test_to_query_op_incoming() {
    let pattern = GraphPattern {
        source_alias: "a".to_string(),
        target_alias: "b".to_string(),
        edge_type: Some("PARENT_OF".to_string()),
        direction: PatternDirection::Incoming,
        depth: TraversalDepth::Exact(1),
    };

    let op = pattern.to_query_op();
    assert!(matches!(op, QueryOp::TraverseIn { .. }));
}

#[test]
fn test_to_query_op_both() {
    let pattern = GraphPattern {
        source_alias: "a".to_string(),
        target_alias: "b".to_string(),
        edge_type: Some("RELATED".to_string()),
        direction: PatternDirection::Both,
        depth: TraversalDepth::Exact(1),
    };

    let op = pattern.to_query_op();
    assert!(matches!(op, QueryOp::TraverseBoth { .. }));
}

#[test]
fn test_cleaned_sql_valid_for_sqlparser() {
    let result = extract_match_clauses(
        "SELECT * FROM nodes AS source MATCH (source)-[:KNOWS]->(target) WHERE source.name = 'Alice' ORDER BY target.name LIMIT 10",
    )
    .unwrap();

    // The cleaned SQL must be parseable by sqlparser
    assert!(result.cleaned_sql.contains("SELECT"));
    assert!(result.cleaned_sql.contains("FROM"));
    assert!(result.cleaned_sql.contains("WHERE"));
    assert!(result.cleaned_sql.contains("ORDER BY"));
    assert!(result.cleaned_sql.contains("LIMIT"));
    assert!(!result.cleaned_sql.to_uppercase().contains("MATCH"));
}

#[test]
fn test_extract_multiple_match_clauses() {
    let result = extract_match_clauses(
        "SELECT * FROM nodes AS a MATCH (a)-[:KNOWS]->(b) MATCH (b)-[:WORKS_AT]->(c) WHERE a.name = 'Alice'",
    )
    .unwrap();

    assert_eq!(result.patterns.len(), 2);
    assert_eq!(result.patterns[0].edge_type, Some("KNOWS".to_string()));
    assert_eq!(result.patterns[0].direction, PatternDirection::Outgoing);
    assert_eq!(result.patterns[1].edge_type, Some("WORKS_AT".to_string()));
    assert_eq!(result.patterns[1].direction, PatternDirection::Outgoing);

    // Cleaned SQL should have NO MATCH keywords remaining
    assert!(!result.cleaned_sql.to_uppercase().contains("MATCH"));
    assert!(result.cleaned_sql.contains("WHERE"));
}

#[test]
fn test_extract_empty_edge_spec() {
    let result = extract_match_clauses("SELECT * FROM nodes AS a MATCH (a)-[]->(b)").unwrap();

    assert_eq!(result.patterns.len(), 1);
    assert_eq!(result.patterns[0].edge_type, None);
    assert_eq!(result.patterns[0].direction, PatternDirection::Outgoing);
    assert_eq!(result.patterns[0].depth, TraversalDepth::Exact(1));
}
