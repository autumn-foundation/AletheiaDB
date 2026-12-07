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

#[test]
fn exponent_float_literals() {
    for text in ["1e-300", "6.022E23", "2e+5", "1.5e0"] {
        let tokens = CypherLexer::tokenize(text).expect("lex");
        assert_eq!(tokens[0].kind, TokenKind::FloatLiteral, "{text}");
        assert_eq!(tokens[0].text, text);
        assert_eq!(tokens[1].kind, TokenKind::Eof, "{text}");
    }
}

#[test]
fn bare_e_after_number_is_not_an_exponent() {
    // `1e` and `1e-` have no exponent digits, so `e` starts the next token.
    for (text, int_text) in [("1e", "1"), ("1ex", "1"), ("2E-x", "2")] {
        let tokens = CypherLexer::tokenize(text).expect("lex");
        assert_eq!(tokens[0].kind, TokenKind::IntegerLiteral, "{text}");
        assert_eq!(tokens[0].text, int_text);
        assert_eq!(tokens[1].kind, TokenKind::Identifier, "{text}");
    }
}
