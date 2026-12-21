//! `RETURN COUNT(...)` lowers to one `count` row, never to the matched rows.

use super::*;
use crate::query::parser::Parser;

fn ops_of(aql: &str) -> Result<Vec<QueryOp>> {
    let ast = Parser::parse(aql).map_err(|e| {
        Error::Query(QueryError::SyntaxError {
            message: e.to_string(),
        })
    })?;
    AstConverter::new().convert(&ast).map(|q| q.ops)
}

fn has_project(ops: &[QueryOp]) -> bool {
    ops.iter().any(|op| matches!(op, QueryOp::Project(_)))
}

#[test]
fn count_star_lowers_to_count() {
    let ops = ops_of("MATCH (n:Person) WHERE n.age > 3 RETURN COUNT(*)").expect("convert");
    assert!(matches!(ops.last(), Some(QueryOp::Count)), "{ops:?}");
    assert!(!has_project(&ops), "{ops:?}");
}

#[test]
fn count_of_a_bound_variable_lowers_to_count() {
    let ops = ops_of("MATCH (n:Person) RETURN COUNT(n)").expect("convert");
    assert!(matches!(ops.last(), Some(QueryOp::Count)), "{ops:?}");
    let ops = ops_of("MATCH (a)-[:KNOWS]->(b) RETURN COUNT(a)").expect("convert");
    assert!(matches!(ops.last(), Some(QueryOp::Count)), "{ops:?}");
}

#[test]
fn count_of_a_property_counts_non_null_values_into_a_count_column() {
    let ops = ops_of("MATCH (n:Person) RETURN COUNT(n.city)").expect("convert");
    let Some(QueryOp::Aggregate {
        group_keys,
        aggregates,
    }) = ops.last()
    else {
        panic!("expected a global aggregate, got {ops:?}");
    };
    assert!(group_keys.is_empty());
    assert_eq!(
        aggregates.as_slice(),
        [AggregateSpec {
            func: AggregateFunc::Count,
            arg: AggregateArg::Property("city".to_string()),
            distinct: false,
            alias: "count".to_string(),
        }]
    );
}

#[test]
fn pagination_and_distinct_apply_to_the_count_row() {
    let ops = ops_of("MATCH (n) RETURN DISTINCT COUNT(*) SKIP 1 LIMIT 5").expect("convert");
    let tail: Vec<&QueryOp> = ops.iter().rev().take(4).collect();
    assert!(
        matches!(
            tail.as_slice(),
            [
                QueryOp::Limit(5),
                QueryOp::Skip(1),
                QueryOp::Distinct,
                QueryOp::Count
            ]
        ),
        "{ops:?}"
    );
}

#[test]
fn count_of_an_undeclared_variable_is_refused() {
    let err = ops_of("MATCH (n:Person) RETURN COUNT(m)").expect_err("unknown variable");
    assert!(
        matches!(err, Error::Query(QueryError::SyntaxError { .. })),
        "{err:?}"
    );
}

#[test]
fn count_of_a_relationship_property_is_refused() {
    let err = ops_of("MATCH (a)-[r:KNOWS]->(b) RETURN COUNT(r.weight)").expect_err("edge prop");
    assert!(
        matches!(err, Error::Query(QueryError::UnsupportedFeature { .. })),
        "{err:?}"
    );
}

#[test]
fn count_of_a_literal_is_refused() {
    let err = ops_of("MATCH (n) RETURN COUNT(1)").expect_err("literal");
    assert!(
        matches!(err, Error::Query(QueryError::SyntaxError { .. })),
        "{err:?}"
    );
}

#[test]
fn a_plain_return_still_projects() {
    let ops = ops_of("MATCH (n:Person) RETURN n.name").expect("convert");
    assert!(has_project(&ops), "{ops:?}");
    assert!(
        !ops.iter().any(|op| matches!(op, QueryOp::Count)),
        "{ops:?}"
    );
}
