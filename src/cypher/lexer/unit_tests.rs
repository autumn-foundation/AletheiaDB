use super::*;

#[test]
fn keyword_lookup_exhaustive() {
    // Ensure every keyword string maps to a non-Identifier kind.
    let keywords = [
        "MATCH",
        "OPTIONAL",
        "WHERE",
        "RETURN",
        "WITH",
        "UNWIND",
        "CREATE",
        "SET",
        "DELETE",
        "DETACH",
        "MERGE",
        "ON",
        "ORDER",
        "BY",
        "LIMIT",
        "SKIP",
        "AS",
        "DISTINCT",
        "AND",
        "OR",
        "NOT",
        "IN",
        "IS",
        "ASC",
        "DESC",
        "TRUE",
        "FALSE",
        "NULL",
        "CONTAINS",
        "STARTS",
        "ENDS",
        "COUNT",
        "COLLECT",
        "AVG",
        "SUM",
        "MIN",
        "MAX",
        "OF",
        "TIMESTAMP",
        "BETWEEN",
        "FOR",
        "SYSTEM_TIME",
        "VALID_TIME",
    ];
    for kw in keywords {
        let tokens = CypherLexer::tokenize(kw).unwrap();
        assert_ne!(
            tokens[0].kind,
            TokenKind::Identifier,
            "{kw} should be a keyword, not an identifier"
        );
    }
}
