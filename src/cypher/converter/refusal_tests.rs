//! Statements the converter refuses, and the operand-order and literal
//! cases it lowers, checked through parse + convert.

use super::*;
use crate::cypher::CypherParser;

fn convert(cypher: &str) -> Result<Query, CypherError> {
    let stmt = CypherParser::parse(cypher).unwrap_or_else(|e| panic!("parse `{cypher}`: {e:?}"));
    CypherConverter::default().convert(stmt)
}

fn convert_with(
    cypher: &str,
    params: Vec<(&str, CypherParameterValue)>,
) -> Result<Query, CypherError> {
    let stmt = CypherParser::parse(cypher).unwrap_or_else(|e| panic!("parse `{cypher}`: {e:?}"));
    let params = params
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    CypherConverter::with_params(params).convert(stmt)
}

fn refusal(result: Result<Query, CypherError>) -> String {
    match result {
        Ok(q) => panic!("expected a refusal, got {q:?}"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn refuses_statements_that_do_not_lower_into_a_read_plan() {
    let cases = [
        (
            "EXPLAIN MATCH (n) RETURN n",
            "EXPLAIN/PROFILE are query directives",
        ),
        ("CREATE (n:Person {name: 'a'})", "write statements"),
        (
            "MATCH (n) RETURN n, count(*)",
            "grouping by a whole node/edge",
        ),
        ("MATCH (n) RETURN n.age, sum(5)", "aggregate argument"),
        (
            "MATCH (n)-[:R]->(m) RETURN m, source(n)",
            "supported only for a single bound entity",
        ),
        (
            "MATCH (n) WHERE confidence(n) > n.other RETURN n",
            "compared to a literal or parameter",
        ),
        (
            "MATCH (n) WHERE confidence(n) > true RETURN n",
            "must be a string or number",
        ),
        (
            "MATCH (d) WHERE vector.cosine(d.embedding) > 0.5 RETURN d",
            "expects exactly 2 arguments",
        ),
        (
            "MATCH (d) WHERE vector.cosine(d, [1.0, 0.0]) > 0.5 RETURN d",
            "must be a property access",
        ),
        (
            "MATCH (d) WHERE vector.cosine(d.embedding, 'x') > 0.5 RETURN d",
            "must be a parameter or a numeric vector literal",
        ),
        (
            "MATCH (d) WHERE vector.cosine(d.embedding, [1.0, 0.0]) > 'high' RETURN d",
            "threshold must compare against a numeric literal",
        ),
        (
            "MATCH (d) WHERE vector.cosine(d.embedding, [1.0, 0.0]) = 0.5 RETURN d",
            "only >, >=, <, <=",
        ),
    ];
    for (cypher, expected) in cases {
        let msg = refusal(convert(cypher));
        assert!(
            msg.contains(expected),
            "`{cypher}`: expected `{expected}` in `{msg}`"
        );
    }
}

#[test]
fn refuses_an_embedding_parameter_of_the_wrong_type() {
    let cypher = "MATCH (d) WHERE vector.cosine(d.embedding, $q) > 0.5 RETURN d";
    let msg = refusal(convert_with(
        cypher,
        vec![(
            "q",
            CypherParameterValue::String("not a vector".to_string()),
        )],
    ));
    assert!(msg.contains("$q must be an Embedding"), "{msg}");

    let msg = refusal(convert_with(cypher, vec![]));
    assert!(msg.contains("unbound parameter: $q"), "{msg}");

    let ok = convert_with(
        cypher,
        vec![(
            "q",
            CypherParameterValue::Embedding(Arc::from([1.0f32, 0.0].as_slice())),
        )],
    );
    assert!(ok.is_ok(), "{ok:?}");
}

#[test]
fn a_threshold_written_value_first_lowers_like_score_first() {
    let pairs = [
        (
            "0.5 < vector.cosine(d.embedding, [1.0, 0.0])",
            "vector.cosine(d.embedding, [1.0, 0.0]) > 0.5",
        ),
        (
            "0.5 <= vector.cosine(d.embedding, [1.0, 0.0])",
            "vector.cosine(d.embedding, [1.0, 0.0]) >= 0.5",
        ),
        (
            "0.5 > vector.cosine(d.embedding, [1.0, 0.0])",
            "vector.cosine(d.embedding, [1.0, 0.0]) < 0.5",
        ),
        (
            "0.5 >= vector.cosine(d.embedding, [1.0, 0.0])",
            "vector.cosine(d.embedding, [1.0, 0.0]) <= 0.5",
        ),
    ];
    for (value_first, score_first) in pairs {
        let a = convert(&format!("MATCH (d) WHERE {value_first} RETURN d")).unwrap();
        let b = convert(&format!("MATCH (d) WHERE {score_first} RETURN d")).unwrap();
        assert_eq!(format!("{a:?}"), format!("{b:?}"), "{value_first}");
    }
}

#[test]
fn null_and_boolean_literals_lower_to_predicate_values() {
    let q = convert("MATCH (n) WHERE n.flag = true RETURN n").unwrap();
    assert!(format!("{q:?}").contains("Bool(true)"), "{q:?}");
    let q = convert("MATCH (n) WHERE n.gone = null RETURN n").unwrap();
    assert!(format!("{q:?}").contains("Null"), "{q:?}");
}

#[test]
fn provenance_accessors_accept_every_ordering_operator() {
    for op in ["<", "<=", ">", ">=", "=", "<>"] {
        let q = convert(&format!("MATCH (n) WHERE confidence(n) {op} 0.5 RETURN n"));
        assert!(q.is_ok(), "{op}: {q:?}");
    }
    let q = convert("MATCH (n) WHERE source(n) = $s RETURN n");
    assert!(q.is_err(), "an unbound parameter is refused");
    let q = convert_with(
        "MATCH (n) WHERE source(n) = $s RETURN n",
        vec![("s", CypherParameterValue::String("sensor".to_string()))],
    )
    .unwrap();
    assert!(format!("{q:?}").contains("sensor"), "{q:?}");
}

/// A scored `RETURN` never drops an item in silence (Issue #4147).
#[test]
fn refuses_a_scored_return_item_it_cannot_answer() {
    let score = "vector.cosine(d.embedding, [1.0, 0.0])";
    let cases = [
        (format!("RETURN d, id(d), {score} AS s"), "beside a vector"),
        (format!("RETURN d, 1, {score} AS s"), "beside a vector"),
        (
            format!("RETURN d, {score} AS s, vector.euclidean(d.embedding, [1.0, 0.0])"),
            "multiple vector score",
        ),
        (format!("RETURN x, {score} AS s"), "variable 'x'"),
        (format!("RETURN x.n, {score} AS s"), "variable 'x'"),
        (
            format!("RETURN d, {} AS s", score.replace("d.", "x.")),
            "variable 'x'",
        ),
        (
            format!("OPTIONAL MATCH (d)-[:R]->(e) RETURN d, {score} AS s"),
            "variable 'd'",
        ),
        (format!("RETURN d AS s, {score} AS s"), "more than one"),
        (format!("RETURN d, d, {score} AS s"), "more than one"),
    ];
    for (tail, reason) in cases {
        // The score is also refused when nothing sorts by it (Issue #4187).
        for order in ["ORDER BY s DESC", ""] {
            let message = refusal(convert(&format!("MATCH (d) {tail} {order}")));
            assert!(message.contains(reason), "{tail} {order}: {message}");
        }
    }
}

/// A score without an alias follows the rules of one with an alias
/// (Issue #4187).
#[test]
fn refuses_an_unaliased_score_it_cannot_answer() {
    let score = "vector.cosine(d.embedding, [1.0, 0.0])";
    let other = "vector.euclidean(d.embedding, [1.0, 0.0])";
    for (tail, reason) in [
        (format!("RETURN {score}, {other}"), "multiple vector score"),
        (
            format!("RETURN d, {other} ORDER BY {score} DESC"),
            "differs",
        ),
        (
            format!("RETURN d, {}", score.replace("d.", "x.")),
            "variable 'x'",
        ),
        (
            format!("RETURN d, source(d), {} AS s", score.replace("d.", "x.")),
            "variable 'x'",
        ),
        (
            "RETURN d, vector.cosine(d, [1.0, 0.0]) AS s".to_string(),
            "must be a property access",
        ),
    ] {
        let message = refusal(convert(&format!("MATCH (d) {tail}")));
        assert!(message.contains(reason), "{tail}: {message}");
    }
}
