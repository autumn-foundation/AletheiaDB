//! Issue #4186: `SKIP` and `LIMIT` page the rows of a Cypher vector `ORDER BY`.
//!
//! The rank used to keep only `LIMIT` rows, so `SKIP` then dropped rows from
//! the first page instead of reaching the next one.

use std::collections::HashMap;

use aletheiadb::AletheiaDB;
use aletheiadb::core::property::{PropertyMapBuilder, PropertyValue};
use aletheiadb::cypher::CypherParameterValue;
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use proptest::prelude::*;

/// Each vector `ORDER BY` form, nearest row first.
const RANKED: [&str; 4] = [
    "MATCH (d:Doc) RETURN d ORDER BY vector.cosine(d.e, $q) DESC",
    "MATCH (d:Doc) RETURN d ORDER BY vector.euclidean(d.e, $q) ASC",
    "MATCH (d:Doc) RETURN d, vector.cosine(d.e, $q) AS score ORDER BY score DESC",
    "MATCH (d:Doc) WHERE vector.cosine(d.e, $q) > -2.0 RETURN d ORDER BY vector.cosine(d.e, $q) DESC",
];

/// `count` nodes on a quarter circle. The node with `rank` 0 is nearest to
/// `[1.0, 0.0]`. The farthest is written first, so that insertion order is not
/// the answer.
fn docs(count: i64) -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    db.vector_index("e")
        .hnsw(HnswConfig::new(2, DistanceMetric::Cosine))
        .enable()
        .expect("vector index");
    for rank in (0..count).rev() {
        let angle = std::f32::consts::FRAC_PI_2 * rank as f32 / count as f32;
        let doc = PropertyMapBuilder::new()
            .insert("rank", rank)
            .insert_vector("e", &[angle.cos(), angle.sin()])
            .build();
        db.create_node("Doc", doc).expect("node");
    }
    db
}

/// The `rank` of each row that `query` returns.
fn ranks(db: &AletheiaDB, query: &str) -> Vec<i64> {
    let params = HashMap::from([(
        "q".to_string(),
        CypherParameterValue::Embedding(vec![1.0f32, 0.0].into()),
    )]);
    db.execute_cypher_with_params(query, params)
        .and_then(|rows| rows.collect_all())
        .unwrap_or_else(|e| panic!("`{query}`: {e}"))
        .iter()
        .map(|row| {
            let node = row.entity.as_node().expect("node");
            match node.properties.get("rank") {
                Some(PropertyValue::Int(rank)) => *rank,
                other => panic!("`{query}`: rank is {other:?}"),
            }
        })
        .collect()
}

#[test]
fn skip_reaches_the_rows_after_the_first_page() {
    let db = docs(5);
    for ranked in RANKED {
        for (window, expected) in [
            ("LIMIT 2", vec![0, 1]),
            ("SKIP 0 LIMIT 2", vec![0, 1]),
            ("SKIP 1 LIMIT 1", vec![1]),
            ("SKIP 1 LIMIT 3", vec![1, 2, 3]),
            ("SKIP 2 LIMIT 2", vec![2, 3]),
            ("SKIP 4 LIMIT 2", vec![4]),
            ("SKIP 5 LIMIT 2", vec![]),
            ("SKIP 1 LIMIT 0", vec![]),
        ] {
            let query = format!("{ranked} {window}");
            assert_eq!(ranks(&db, &query), expected, "`{query}`");
        }
    }
}

#[test]
fn a_window_past_the_largest_count_does_not_overflow() {
    let db = docs(3);
    let max = i64::MAX;
    for ranked in RANKED {
        let query = format!("{ranked} SKIP 1 LIMIT {max}");
        assert_eq!(ranks(&db, &query), [1, 2], "`{query}`");
        let query = format!("{ranked} SKIP {max} LIMIT {max}");
        assert_eq!(ranks(&db, &query), [0i64; 0], "`{query}`");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// The pages, put end to end, are the whole ranking.
    #[test]
    fn pages_tile_the_ranking(count in 1i64..30, page in 1usize..8, form in 0..RANKED.len()) {
        let db = docs(count);
        let mut seen = Vec::new();
        for skip in (0..count as usize).step_by(page) {
            seen.extend(ranks(&db, &format!("{} SKIP {skip} LIMIT {page}", RANKED[form])));
        }
        prop_assert_eq!(seen, (0..count).collect::<Vec<_>>());
    }
}
