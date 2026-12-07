//! SQL the converter refuses, and the error each refusal carries
//! (Issue #3948). A client sees these messages verbatim, so each names the
//! construct that is not supported.

use std::collections::HashMap;
use std::sync::Arc;

use super::*;
use crate::query::ir::PredicateValue;

fn refusal(sql: &str) -> SqlError {
    match parse_sql(sql) {
        Ok(query) => panic!("`{sql}` should be refused, got {query:?}"),
        Err(e) => e,
    }
}

/// Each refusal, the error kind it must carry, and a fragment of its message.
#[test]
fn unsupported_sql_is_refused_with_the_construct_named() {
    type Kind = fn(&SqlError) -> bool;
    let unsupported: Kind = |e| matches!(e, SqlError::UnsupportedFeature(_));
    let column: Kind = |e| matches!(e, SqlError::InvalidColumn(_));
    let type_error: Kind = |e| matches!(e, SqlError::TypeError(_));
    let parameter: Kind = |e| matches!(e, SqlError::ParameterError(_));
    let parse: Kind = |e| matches!(e, SqlError::ParseError(_));

    let cases: [(&str, Kind, &str); 17] = [
        ("", parse, "No SQL statement found"),
        (
            "SELECT * FROM nodes; SELECT * FROM edges",
            unsupported,
            "Multiple statements",
        ),
        (
            "INSERT INTO nodes VALUES (1)",
            unsupported,
            "Only SELECT queries",
        ),
        (
            "SELECT * FROM nodes UNION SELECT * FROM edges",
            unsupported,
            "Only simple SELECT",
        ),
        (
            "SELECT * FROM nodes LIMIT 1 BY name",
            unsupported,
            "LIMIT ... BY",
        ),
        (
            "SELECT * FROM nodes, edges",
            unsupported,
            "Multiple tables (joins)",
        ),
        (
            "SELECT * FROM (SELECT * FROM nodes) AS t",
            unsupported,
            "Complex table expressions",
        ),
        (
            "SELECT * FROM nodes WHERE age BETWEEN 1 AND 2",
            unsupported,
            "not supported in WHERE",
        ),
        (
            "SELECT * FROM nodes WHERE name = 'a' + 'b'",
            unsupported,
            "not supported as value",
        ),
        (
            "SELECT * FROM nodes WHERE age = (1)",
            unsupported,
            "not supported as value",
        ),
        (
            "SELECT * FROM nodes WHERE age = +1",
            unsupported,
            "Unary operator not supported",
        ),
        (
            "SELECT * FROM nodes WHERE age % 2 = 1",
            column,
            "Cannot extract property key",
        ),
        (
            "SELECT * FROM nodes WHERE 1 = age",
            column,
            "Cannot extract property key",
        ),
        (
            "SELECT * FROM nodes WHERE age = -'x'",
            type_error,
            "Cannot negate non-numeric",
        ),
        (
            "SELECT * FROM nodes WHERE name LIKE 5",
            type_error,
            "Expected string literal",
        ),
        (
            "SELECT * FROM nodes LIMIT 'a'",
            type_error,
            "Expected integer literal",
        ),
        (
            "SELECT * FROM nodes WHERE name = missing_param",
            parameter,
            "Unknown parameter: missing_param",
        ),
    ];
    for (sql, kind, fragment) in cases {
        let error = refusal(sql);
        assert!(kind(&error), "`{sql}`: wrong kind {error:?}");
        assert!(error.to_string().contains(fragment), "`{sql}`: {error}");
    }
}

/// A parameter bound with the wrong shape is refused where it is used.
#[test]
fn parameters_of_the_wrong_shape_are_refused() {
    let mut params = HashMap::new();
    params.insert(
        "vec".to_string(),
        SqlParameterValue::Embedding(Arc::from(vec![0.1_f32, 0.2])),
    );
    params.insert(
        "name".to_string(),
        SqlParameterValue::Scalar(PredicateValue::String("Ada".into())),
    );

    let scalar_expected =
        parse_sql_with_params("SELECT * FROM nodes WHERE name = vec", params.clone())
            .expect_err("an embedding is not a scalar");
    assert!(
        matches!(&scalar_expected, SqlError::TypeError(m) if m.contains("scalar")),
        "{scalar_expected:?}"
    );

    let embedding_expected = parse_sql_with_params(
        "SELECT * FROM KNN('Documents', 'embedding', $name, 10)",
        params.clone(),
    )
    .expect_err("a scalar is not an embedding");
    assert!(
        matches!(&embedding_expected, SqlError::TypeError(m) if m.contains("not an embedding")),
        "{embedding_expected:?}"
    );

    let unbound = parse_sql_with_params(
        "SELECT * FROM KNN('Documents', 'embedding', $missing, 10)",
        params.clone(),
    )
    .expect_err("an unbound embedding");
    assert!(
        matches!(&unbound, SqlError::ParameterError(m) if m.contains("missing")),
        "{unbound:?}"
    );

    // The bound scalar is accepted where a value is expected.
    let mut converter = SqlConverter::default();
    converter.bind(
        "name",
        SqlParameterValue::Scalar(PredicateValue::String("Ada".into())),
    );
    converter
        .convert_sql("SELECT * FROM nodes WHERE name = name")
        .expect("bound scalar");
}
