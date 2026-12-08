//! Malformed AQL the parser refuses, and the message each refusal carries
//! (Issue #3948). The message, the expected token and the offending token
//! all reach the client, so each case pins the fragment that tells the
//! caller what to fix.

use super::*;

const OVER: &str = "OVER VALID_TIME FROM '2024-01-01T00:00:00Z' TO '2025-01-01T00:00:00Z'";

fn refusal(query: &str) -> ParseError {
    match Parser::parse(query) {
        Ok(_) => panic!("`{query}` should be refused"),
        Err(e) => e,
    }
}

#[test]
fn malformed_prefix_clauses_are_refused() {
    for (query, fragment) in [
        (
            "AS OF 1 AS OF 2 MATCH (n) RETURN n",
            "Duplicate temporal clause",
        ),
        (
            "BETWEEN 1 AND 2 AS OF 3 MATCH (n) RETURN n",
            "Duplicate temporal clause",
        ),
        (
            "AS OF true MATCH (n) RETURN n",
            "Expected timestamp (string or integer)",
        ),
        (
            "USE NAMESPACE 'a' USE NAMESPACE 'b' MATCH (n) RETURN n",
            "Duplicate namespace clause",
        ),
        (
            "USE NAMESPACE MATCH (n) RETURN n",
            "Expected a namespace name",
        ),
        (
            "MATCH (n) AS OF 1 RETURN n",
            "Unexpected tokens at end of query",
        ),
    ] {
        let error = refusal(query);
        assert!(error.to_string().contains(fragment), "`{query}`: {error}");
    }
}

#[test]
fn malformed_vector_searches_are_refused() {
    for (query, fragment) in [
        (
            "SIMILAR TO 5 LIMIT 1",
            "Expected parameter or embedding array",
        ),
        ("SIMILAR TO [1, -x] LIMIT 1", "Expected number after '-'"),
        ("FIND SIMILAR TO (true) LIMIT 1", "Expected node reference"),
        (
            "MATCH (n)-[:R]->(m) RANK BY SIMILARITY TO 5 RETURN m",
            "Expected parameter or embedding array",
        ),
    ] {
        let error = refusal(query);
        assert!(error.to_string().contains(fragment), "`{query}`: {error}");
    }

    // Without LIMIT a vector search takes the default limit; a negated
    // number inside an embedding is allowed with a space after the dash.
    Parser::parse("SIMILAR TO $e").expect("default limit");
    Parser::parse("FIND SIMILAR TO ($p)").expect("default limit");
    Parser::parse("SIMILAR TO [1, - 2] LIMIT 1").expect("spaced negative");
}

#[test]
fn malformed_align_clauses_are_refused() {
    for (query, fragment) in [
        (
            format!("MATCH (a)-[:R]->(b) ALIGN EVENTS DRIVER 5 {OVER} RETURN a.x"),
            "Expected the driving-entity variable after DRIVER",
        ),
        (
            format!("MATCH (a)-[:R]->(b) ALIGN EVENTS DRIVER a {OVER} RETURN 5"),
            "Expected a bound variable in the ALIGN RETURN list",
        ),
        (
            format!("MATCH (a)-[:R]->(b) ALIGN OVERLAP {OVER} RETURN"),
            "Expected a bound variable in the ALIGN RETURN list",
        ),
        (
            "MATCH (a)-[:R]->(b) ALIGN OVERLAP OVER VALID_TIME FROM 1 TO RETURN a.x".to_string(),
            "Expected timestamp (string or integer)",
        ),
        (
            "MATCH (a)-[:R]->(b) ALIGN OVERLAP OVER TX_TIME FROM 1 TO 2 RETURN a.x".to_string(),
            "Expected `VALID_TIME`",
        ),
        (
            "MATCH (a) ALIGN RETURN a".to_string(),
            "Expected an alignment mode",
        ),
    ] {
        let error = refusal(&query);
        assert!(error.to_string().contains(fragment), "`{query}`: {error}");
    }
}

/// The rendered error names the position, what was expected and what was
/// found.
#[test]
fn parse_errors_render_position_expected_and_found() {
    let error = refusal("MATCH (n:) RETURN n");
    let text = error.to_string();
    assert!(
        text.starts_with("Parse error at position 4: Expected label after ':'"),
        "{text}"
    );
    assert!(text.contains("(expected label)"), "{text}");
    assert!(text.contains("(found )"), "{text}");
}
