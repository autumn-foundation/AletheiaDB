use super::*;

// =====================================================
// Basic Token Tests
// =====================================================

#[test]
fn test_empty_input() {
    let tokens = Lexer::tokenize("").unwrap();
    assert_eq!(tokens, vec![Token::Eof]);
}

#[test]
fn test_whitespace_only() {
    let tokens = Lexer::tokenize("   \n\t  ").unwrap();
    assert_eq!(tokens, vec![Token::Eof]);
}

// =====================================================
// Keyword Tests
// =====================================================

#[test]
fn test_graph_keywords() {
    let tokens = Lexer::tokenize("MATCH WHERE RETURN ORDER BY LIMIT SKIP").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Match,
            Token::Where,
            Token::Return,
            Token::Order,
            Token::By,
            Token::Limit,
            Token::Skip,
            Token::Eof
        ]
    );
}

#[test]
fn test_keywords_case_insensitive() {
    let tokens = Lexer::tokenize("match Match MATCH").unwrap();
    assert_eq!(
        tokens,
        vec![Token::Match, Token::Match, Token::Match, Token::Eof]
    );
}

#[test]
fn test_vector_keywords() {
    let tokens = Lexer::tokenize("SIMILAR TO USING FIND RANK SIMILARITY TOP").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Similar,
            Token::To,
            Token::Using,
            Token::Find,
            Token::Rank,
            Token::Similarity,
            Token::Top,
            Token::Eof
        ]
    );
}

#[test]
fn test_temporal_keywords() {
    let tokens = Lexer::tokenize("AS OF BETWEEN").unwrap();
    assert_eq!(
        tokens,
        vec![Token::As, Token::Of, Token::Between, Token::Eof]
    );
}

#[test]
fn test_logical_keywords() {
    let tokens = Lexer::tokenize("AND OR NOT IN IS NULL TRUE FALSE").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::And,
            Token::Or,
            Token::Not,
            Token::In,
            Token::Is,
            Token::Null,
            Token::True,
            Token::False,
            Token::Eof
        ]
    );
}

#[test]
fn test_string_predicate_keywords() {
    let tokens = Lexer::tokenize("EXISTS CONTAINS STARTS ENDS WITH").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Exists,
            Token::Contains,
            Token::Starts,
            Token::Ends,
            Token::With,
            Token::Eof
        ]
    );
}

#[test]
fn test_metric_keywords() {
    let tokens = Lexer::tokenize("COSINE EUCLIDEAN DOT_PRODUCT").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Cosine,
            Token::Euclidean,
            Token::DotProduct,
            Token::Eof
        ]
    );
}

#[test]
fn test_result_keywords() {
    let tokens = Lexer::tokenize("DISTINCT COUNT ASC DESC").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Distinct,
            Token::Count,
            Token::Asc,
            Token::Desc,
            Token::Eof
        ]
    );
}

// =====================================================
// Punctuation Tests
// =====================================================

#[test]
fn test_punctuation() {
    let tokens = Lexer::tokenize("()[]{}:,.*").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::LeftParen,
            Token::RightParen,
            Token::LeftBracket,
            Token::RightBracket,
            Token::LeftBrace,
            Token::RightBrace,
            Token::Colon,
            Token::Comma,
            Token::Dot,
            Token::Star,
            Token::Eof
        ]
    );
}

#[test]
fn test_arrows() {
    let tokens = Lexer::tokenize("-> <- -").unwrap();
    assert_eq!(
        tokens,
        vec![Token::Arrow, Token::LeftArrow, Token::Dash, Token::Eof]
    );
}

// =====================================================
// Operator Tests
// =====================================================

#[test]
fn test_comparison_operators() {
    let tokens = Lexer::tokenize("= <> != < <= > >=").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Eq,
            Token::Ne,
            Token::Ne,
            Token::Lt,
            Token::Le,
            Token::Gt,
            Token::Ge,
            Token::Eof
        ]
    );
}

// =====================================================
// Identifier Tests
// =====================================================

#[test]
fn test_identifiers() {
    let tokens = Lexer::tokenize("foo bar_baz _underscore camelCase").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Identifier("foo".to_string()),
            Token::Identifier("bar_baz".to_string()),
            Token::Identifier("_underscore".to_string()),
            Token::Identifier("camelCase".to_string()),
            Token::Eof
        ]
    );
}

#[test]
fn test_identifier_with_numbers() {
    let tokens = Lexer::tokenize("node1 var2name item_3").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Identifier("node1".to_string()),
            Token::Identifier("var2name".to_string()),
            Token::Identifier("item_3".to_string()),
            Token::Eof
        ]
    );
}

// =====================================================
// String Literal Tests
// =====================================================

#[test]
fn test_single_quoted_string() {
    let tokens = Lexer::tokenize("'hello world'").unwrap();
    assert_eq!(
        tokens,
        vec![Token::StringLiteral("hello world".to_string()), Token::Eof]
    );
}

#[test]
fn test_double_quoted_string() {
    let tokens = Lexer::tokenize("\"hello world\"").unwrap();
    assert_eq!(
        tokens,
        vec![Token::StringLiteral("hello world".to_string()), Token::Eof]
    );
}

#[test]
fn test_string_with_escape_sequences() {
    let tokens = Lexer::tokenize("'hello\\nworld\\ttab'").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::StringLiteral("hello\nworld\ttab".to_string()),
            Token::Eof
        ]
    );
}

#[test]
fn test_string_with_escaped_quote() {
    let tokens = Lexer::tokenize("'it''s escaped'").unwrap();
    assert_eq!(
        tokens,
        vec![Token::StringLiteral("it's escaped".to_string()), Token::Eof]
    );
}

#[test]
fn test_empty_string() {
    let tokens = Lexer::tokenize("''").unwrap();
    assert_eq!(
        tokens,
        vec![Token::StringLiteral(String::new()), Token::Eof]
    );
}

// =====================================================
// Number Literal Tests
// =====================================================

#[test]
fn test_integer_literals() {
    let tokens = Lexer::tokenize("0 42 12345").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::IntegerLiteral(0),
            Token::IntegerLiteral(42),
            Token::IntegerLiteral(12345),
            Token::Eof
        ]
    );
}

#[test]
fn test_negative_integer() {
    let tokens = Lexer::tokenize("-42").unwrap();
    assert_eq!(tokens, vec![Token::IntegerLiteral(-42), Token::Eof]);
}

#[test]
fn test_float_literals() {
    let tokens = Lexer::tokenize("2.71 0.5 10.0").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::FloatLiteral(2.71),
            Token::FloatLiteral(0.5),
            Token::FloatLiteral(10.0),
            Token::Eof
        ]
    );
}

#[test]
fn test_negative_float() {
    let tokens = Lexer::tokenize("-2.71").unwrap();
    assert_eq!(tokens, vec![Token::FloatLiteral(-2.71), Token::Eof]);
}

#[test]
fn test_scientific_notation() {
    let tokens = Lexer::tokenize("1e10 2.5E-3 1e+5").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::FloatLiteral(1e10),
            Token::FloatLiteral(2.5e-3),
            Token::FloatLiteral(1e5),
            Token::Eof
        ]
    );
}

// =====================================================
// Parameter Tests
// =====================================================

#[test]
fn test_parameters() {
    let tokens = Lexer::tokenize("$embedding $user_id $1").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Parameter("embedding".to_string()),
            Token::Parameter("user_id".to_string()),
            Token::Parameter("1".to_string()),
            Token::Eof
        ]
    );
}

// =====================================================
// Comment Tests
// =====================================================

#[test]
fn test_line_comment_double_dash() {
    let tokens = Lexer::tokenize("MATCH -- this is a comment\nWHERE").unwrap();
    assert_eq!(tokens, vec![Token::Match, Token::Where, Token::Eof]);
}

#[test]
fn test_line_comment_double_slash() {
    let tokens = Lexer::tokenize("MATCH // this is a comment\nWHERE").unwrap();
    assert_eq!(tokens, vec![Token::Match, Token::Where, Token::Eof]);
}

#[test]
fn test_block_comment() {
    let tokens = Lexer::tokenize("MATCH /* multi\nline\ncomment */ WHERE").unwrap();
    assert_eq!(tokens, vec![Token::Match, Token::Where, Token::Eof]);
}

// =====================================================
// Complex Query Tests
// =====================================================

#[test]
fn test_simple_match_query() {
    let tokens = Lexer::tokenize("MATCH (n:Person) RETURN n").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Match,
            Token::LeftParen,
            Token::Identifier("n".to_string()),
            Token::Colon,
            Token::Identifier("Person".to_string()),
            Token::RightParen,
            Token::Return,
            Token::Identifier("n".to_string()),
            Token::Eof
        ]
    );
}

#[test]
fn test_match_with_properties() {
    let tokens = Lexer::tokenize("MATCH (n:Person {name: 'Alice'})").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Match,
            Token::LeftParen,
            Token::Identifier("n".to_string()),
            Token::Colon,
            Token::Identifier("Person".to_string()),
            Token::LeftBrace,
            Token::Identifier("name".to_string()),
            Token::Colon,
            Token::StringLiteral("Alice".to_string()),
            Token::RightBrace,
            Token::RightParen,
            Token::Eof
        ]
    );
}

#[test]
fn test_match_with_relationship() {
    let tokens = Lexer::tokenize("MATCH (a)-[:KNOWS]->(b)").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Match,
            Token::LeftParen,
            Token::Identifier("a".to_string()),
            Token::RightParen,
            Token::Dash,
            Token::LeftBracket,
            Token::Colon,
            Token::Identifier("KNOWS".to_string()),
            Token::RightBracket,
            Token::Arrow,
            Token::LeftParen,
            Token::Identifier("b".to_string()),
            Token::RightParen,
            Token::Eof
        ]
    );
}

#[test]
fn test_vector_search_query() {
    let tokens = Lexer::tokenize("SIMILAR TO $embedding USING COSINE LIMIT 10").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Similar,
            Token::To,
            Token::Parameter("embedding".to_string()),
            Token::Using,
            Token::Cosine,
            Token::Limit,
            Token::IntegerLiteral(10),
            Token::Eof
        ]
    );
}

#[test]
fn test_temporal_query() {
    let tokens = Lexer::tokenize("AS OF '2024-01-15' MATCH (n)").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::As,
            Token::Of,
            Token::StringLiteral("2024-01-15".to_string()),
            Token::Match,
            Token::LeftParen,
            Token::Identifier("n".to_string()),
            Token::RightParen,
            Token::Eof
        ]
    );
}

#[test]
fn test_where_clause() {
    let tokens = Lexer::tokenize("WHERE n.age > 18 AND n.name = 'Alice'").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Where,
            Token::Identifier("n".to_string()),
            Token::Dot,
            Token::Identifier("age".to_string()),
            Token::Gt,
            Token::IntegerLiteral(18),
            Token::And,
            Token::Identifier("n".to_string()),
            Token::Dot,
            Token::Identifier("name".to_string()),
            Token::Eq,
            Token::StringLiteral("Alice".to_string()),
            Token::Eof
        ]
    );
}

#[test]
fn test_hybrid_query() {
    let tokens = Lexer::tokenize(
        "AS OF '2024-01-01' MATCH (a:Person)-[:KNOWS]->(b) RANK BY SIMILARITY TO $embedding TOP 10",
    )
    .unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::As,
            Token::Of,
            Token::StringLiteral("2024-01-01".to_string()),
            Token::Match,
            Token::LeftParen,
            Token::Identifier("a".to_string()),
            Token::Colon,
            Token::Identifier("Person".to_string()),
            Token::RightParen,
            Token::Dash,
            Token::LeftBracket,
            Token::Colon,
            Token::Identifier("KNOWS".to_string()),
            Token::RightBracket,
            Token::Arrow,
            Token::LeftParen,
            Token::Identifier("b".to_string()),
            Token::RightParen,
            Token::Rank,
            Token::By,
            Token::Similarity,
            Token::To,
            Token::Parameter("embedding".to_string()),
            Token::Top,
            Token::IntegerLiteral(10),
            Token::Eof
        ]
    );
}

#[test]
fn test_order_by_clause() {
    let tokens = Lexer::tokenize("ORDER BY n.age DESC, n.name ASC").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Order,
            Token::By,
            Token::Identifier("n".to_string()),
            Token::Dot,
            Token::Identifier("age".to_string()),
            Token::Desc,
            Token::Comma,
            Token::Identifier("n".to_string()),
            Token::Dot,
            Token::Identifier("name".to_string()),
            Token::Asc,
            Token::Eof
        ]
    );
}

#[test]
fn test_variable_length_path() {
    let tokens = Lexer::tokenize("MATCH (a)-[:KNOWS*1..3]->(b)").unwrap();
    assert_eq!(
        tokens,
        vec![
            Token::Match,
            Token::LeftParen,
            Token::Identifier("a".to_string()),
            Token::RightParen,
            Token::Dash,
            Token::LeftBracket,
            Token::Colon,
            Token::Identifier("KNOWS".to_string()),
            Token::Star,
            Token::IntegerLiteral(1),
            Token::Dot,
            Token::Dot,
            Token::IntegerLiteral(3),
            Token::RightBracket,
            Token::Arrow,
            Token::LeftParen,
            Token::Identifier("b".to_string()),
            Token::RightParen,
            Token::Eof
        ]
    );
}

// =====================================================
// Error Tests
// =====================================================

#[test]
fn test_unterminated_string() {
    let result = Lexer::tokenize("'unterminated");
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.message.contains("Unterminated string"));
}

#[test]
fn test_unexpected_character() {
    let result = Lexer::tokenize("MATCH @invalid");
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.message.contains("Unexpected character"));
}

#[test]
fn test_invalid_not_equal() {
    let result = Lexer::tokenize("!");
    assert!(result.is_err());
}

#[test]
fn test_empty_parameter() {
    let result = Lexer::tokenize("$");
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.message.contains("parameter name"));
}

// =====================================================
// Token Display Tests
// =====================================================

#[test]
fn test_token_display() {
    // Keywords - Graph
    assert_eq!(format!("{}", Token::Match), "MATCH");
    assert_eq!(format!("{}", Token::Where), "WHERE");
    assert_eq!(format!("{}", Token::Return), "RETURN");
    assert_eq!(format!("{}", Token::Order), "ORDER");
    assert_eq!(format!("{}", Token::By), "BY");
    assert_eq!(format!("{}", Token::Limit), "LIMIT");
    assert_eq!(format!("{}", Token::Skip), "SKIP");
    assert_eq!(format!("{}", Token::Distinct), "DISTINCT");
    assert_eq!(format!("{}", Token::Count), "COUNT");
    assert_eq!(format!("{}", Token::Asc), "ASC");
    assert_eq!(format!("{}", Token::Desc), "DESC");

    // Keywords - Logical
    assert_eq!(format!("{}", Token::And), "AND");
    assert_eq!(format!("{}", Token::Or), "OR");
    assert_eq!(format!("{}", Token::Not), "NOT");
    assert_eq!(format!("{}", Token::In), "IN");
    assert_eq!(format!("{}", Token::Is), "IS");
    assert_eq!(format!("{}", Token::Null), "NULL");
    assert_eq!(format!("{}", Token::True), "TRUE");
    assert_eq!(format!("{}", Token::False), "FALSE");

    // Keywords - Vector
    assert_eq!(format!("{}", Token::Similar), "SIMILAR");
    assert_eq!(format!("{}", Token::To), "TO");
    assert_eq!(format!("{}", Token::Using), "USING");
    assert_eq!(format!("{}", Token::Find), "FIND");
    assert_eq!(format!("{}", Token::Rank), "RANK");
    assert_eq!(format!("{}", Token::Similarity), "SIMILARITY");
    assert_eq!(format!("{}", Token::Top), "TOP");

    // Keywords - Temporal
    assert_eq!(format!("{}", Token::As), "AS");
    assert_eq!(format!("{}", Token::Of), "OF");
    assert_eq!(format!("{}", Token::Between), "BETWEEN");

    // Keywords - String predicates
    assert_eq!(format!("{}", Token::Exists), "EXISTS");
    assert_eq!(format!("{}", Token::Contains), "CONTAINS");
    assert_eq!(format!("{}", Token::Starts), "STARTS");
    assert_eq!(format!("{}", Token::Ends), "ENDS");
    assert_eq!(format!("{}", Token::With), "WITH");

    // Keywords - Distance metrics
    assert_eq!(format!("{}", Token::Cosine), "COSINE");
    assert_eq!(format!("{}", Token::Euclidean), "EUCLIDEAN");
    assert_eq!(format!("{}", Token::DotProduct), "DOT_PRODUCT");

    // Punctuation
    assert_eq!(format!("{}", Token::LeftParen), "(");
    assert_eq!(format!("{}", Token::RightParen), ")");
    assert_eq!(format!("{}", Token::LeftBracket), "[");
    assert_eq!(format!("{}", Token::RightBracket), "]");
    assert_eq!(format!("{}", Token::LeftBrace), "{");
    assert_eq!(format!("{}", Token::RightBrace), "}");
    assert_eq!(format!("{}", Token::Colon), ":");
    assert_eq!(format!("{}", Token::Comma), ",");
    assert_eq!(format!("{}", Token::Dot), ".");
    assert_eq!(format!("{}", Token::Star), "*");
    assert_eq!(format!("{}", Token::Dash), "-");

    // Arrow patterns
    assert_eq!(format!("{}", Token::Arrow), "->");
    assert_eq!(format!("{}", Token::LeftArrow), "<-");

    // Comparison operators
    assert_eq!(format!("{}", Token::Eq), "=");
    assert_eq!(format!("{}", Token::Ne), "<>");
    assert_eq!(format!("{}", Token::Lt), "<");
    assert_eq!(format!("{}", Token::Le), "<=");
    assert_eq!(format!("{}", Token::Gt), ">");
    assert_eq!(format!("{}", Token::Ge), ">=");

    // Literals
    assert_eq!(format!("{}", Token::Identifier("foo".to_string())), "foo");
    assert_eq!(
        format!("{}", Token::StringLiteral("bar".to_string())),
        "'bar'"
    );
    assert_eq!(format!("{}", Token::IntegerLiteral(42)), "42");
    assert_eq!(format!("{}", Token::FloatLiteral(2.71)), "2.71");
    assert_eq!(format!("{}", Token::Parameter("p".to_string())), "$p");
    assert_eq!(format!("{}", Token::Eof), "EOF");
}

#[test]
fn test_token_derive() {
    let tokens = vec![
        Token::Match,
        Token::Where,
        Token::Return,
        Token::Order,
        Token::By,
        Token::Limit,
        Token::Skip,
        Token::Distinct,
        Token::Count,
        Token::Asc,
        Token::Desc,
        Token::And,
        Token::Or,
        Token::Not,
        Token::In,
        Token::Is,
        Token::Null,
        Token::True,
        Token::False,
        Token::Similar,
        Token::To,
        Token::Using,
        Token::Find,
        Token::Rank,
        Token::Similarity,
        Token::Top,
        Token::As,
        Token::Of,
        Token::Between,
        Token::Exists,
        Token::Contains,
        Token::Starts,
        Token::Ends,
        Token::With,
        Token::Cosine,
        Token::Euclidean,
        Token::DotProduct,
        Token::LeftParen,
        Token::RightParen,
        Token::LeftBracket,
        Token::RightBracket,
        Token::LeftBrace,
        Token::RightBrace,
        Token::Colon,
        Token::Comma,
        Token::Dot,
        Token::Star,
        Token::Dash,
        Token::Arrow,
        Token::LeftArrow,
        Token::Eq,
        Token::Ne,
        Token::Lt,
        Token::Le,
        Token::Gt,
        Token::Ge,
        Token::Identifier("id".to_string()),
        Token::StringLiteral("s".to_string()),
        Token::IntegerLiteral(1),
        Token::FloatLiteral(1.0),
        Token::Parameter("p".to_string()),
        Token::Eof,
    ];

    for token in tokens {
        // Test Clone
        let cloned = token.clone();
        // Test PartialEq
        assert_eq!(token, cloned);
        // Test Debug
        let _ = format!("{:?}", token);
    }
}

#[test]
fn keywords_match_in_any_letter_case() {
    for (text, token) in [
        ("match", Token::Match),
        ("Match", Token::Match),
        ("aS", Token::As),
        ("dot_product", Token::DotProduct),
        ("DOT_Product", Token::DotProduct),
    ] {
        assert_eq!(
            Lexer::tokenize(text).unwrap(),
            [token, Token::Eof],
            "{text}"
        );
    }
}

#[test]
fn words_near_a_keyword_are_identifiers_with_their_case_kept() {
    for text in [
        "Matches",
        "mat",
        "_match",
        "Match1",
        "dot_products",
        "DotProductOfTwoLongVectors",
        "Unicodé",
    ] {
        assert_eq!(
            Lexer::tokenize(text).unwrap(),
            [Token::Identifier(text.to_string()), Token::Eof],
            "{text}"
        );
    }
}

#[test]
fn non_ascii_words_still_use_unicode_uppercase() {
    // U+017F (long s) uppercases to `S`.
    assert_eq!(
        Lexer::tokenize("a\u{17f}c").unwrap(),
        [Token::Asc, Token::Eof]
    );
}
