//! Malformed MATCH patterns are refused with a message that names what is
//! wrong, and the edge spec's optional parts get their documented defaults.

use super::*;

fn refusal(pattern: &str) -> String {
    let sql = format!("SELECT * FROM nodes AS a MATCH {pattern}");
    match extract_match_clauses(&sql) {
        Err(SqlError::ParseError(msg)) => msg,
        other => panic!("`{pattern}` should be refused, got {other:?}"),
    }
}

#[test]
fn malformed_patterns_are_refused_with_the_reason() {
    let cases = [
        ("(a)-->(b)", "missing '['"),
        ("(a)-[:KNOWS->(b)", "missing ']'"),
        ("(a)-]:KNOWS[->(b)", "']' before '['"),
        ("(a)[:KNOWS](b)", "Cannot determine direction"),
        ("a)-[:KNOWS]->(b", "')' before '('"),
        ("()-[:KNOWS]->(b)", "Empty source alias"),
        ("(a)-[:KNOWS]->()", "Empty target alias"),
        ("(a)-[KNOWS]->(b)", "must start with ':'"),
        ("(a)-[:KNOWS*x..3]->(b)", "Invalid minimum depth 'x'"),
        ("(a)-[:KNOWS*1..y]->(b)", "Invalid maximum depth 'y'"),
        ("(a)-[:KNOWS*3..1]->(b)", "min (3) > max (1)"),
        ("(a)-[:KNOWS*z]->(b)", "Invalid depth 'z'"),
    ];
    for (pattern, expected) in cases {
        let msg = refusal(pattern);
        assert!(
            msg.contains(expected),
            "`{pattern}`: expected `{expected}` in `{msg}`"
        );
    }
}

#[test]
fn missing_parentheses_are_refused() {
    let msg = refusal("a-[:KNOWS]->b");
    assert!(msg.contains("missing '(' for source alias"), "{msg}");
}

#[test]
fn an_empty_match_clause_is_refused() {
    match extract_match_clauses("SELECT * FROM nodes AS a MATCH WHERE x = 1") {
        Err(SqlError::ParseError(msg)) => assert_eq!(msg, "Empty MATCH pattern"),
        other => panic!("expected refusal, got {other:?}"),
    }
}

#[test]
fn an_untyped_edge_spec_keeps_its_depth() {
    let extracted = extract_match_clauses("SELECT * FROM nodes AS a MATCH (a)-[:*2]->(b)").unwrap();
    let pattern = &extracted.patterns[0];
    assert_eq!(pattern.edge_type, None);
    assert_eq!(pattern.depth, TraversalDepth::Exact(2));

    let extracted = extract_match_clauses("SELECT * FROM nodes AS a MATCH (a)-[:]->(b)").unwrap();
    assert_eq!(extracted.patterns[0].edge_type, None);
    assert_eq!(extracted.patterns[0].depth, TraversalDepth::Exact(1));
}

#[test]
fn the_match_clause_ends_at_the_first_following_keyword() {
    let extracted = extract_match_clauses(
        "SELECT * FROM nodes AS a MATCH (a)-[:KNOWS]->(b) ORDER BY a.name LIMIT 3",
    )
    .unwrap();
    assert_eq!(extracted.patterns[0].target_alias, "b");
    assert!(extracted.cleaned_sql.contains("ORDER BY a.name LIMIT 3"));
    assert!(!extracted.cleaned_sql.contains("MATCH"));
}
