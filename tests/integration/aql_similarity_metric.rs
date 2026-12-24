//! `SIMILAR TO ... USING <metric>` and `RANK BY SIMILARITY` score with the
//! right metric (Issue #4119).
//!
//! A vector index has one metric. The planner used to drop the metric a query
//! named, so the index answered with its own, and `RANK BY` always scored with
//! cosine. The oracle here is a sort of the same vectors by the metric.

use aletheiadb::core::error::{Error, QueryError, VectorError};
use aletheiadb::core::id::NodeId;
use aletheiadb::core::namespace::{Namespace, NamespaceScope};
use aletheiadb::core::property::PropertyMapBuilder;
use aletheiadb::core::temporal::time;
use aletheiadb::core::vector::DistanceMetric as RankMetric;
use aletheiadb::index::vector::temporal::TemporalVectorConfig;
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::query::executor::QueryRow;
use aletheiadb::query::{QueryBuilder, builder::Query};
use aletheiadb::{AletheiaDB, WriteOps};
use proptest::prelude::*;

const METRICS: [(DistanceMetric, &str); 3] = [
    (DistanceMetric::Cosine, "COSINE"),
    (DistanceMetric::Euclidean, "EUCLIDEAN"),
    (DistanceMetric::DotProduct, "DOT_PRODUCT"),
];

fn add(db: &AletheiaDB, vector: &[f32]) -> NodeId {
    let props = PropertyMapBuilder::new()
        .insert_vector("embedding", vector)
        .build();
    db.create_node("Doc", props).expect("node")
}

fn db_with(metric: DistanceMetric) -> AletheiaDB {
    let db = AletheiaDB::new().expect("db");
    db.enable_vector_index("embedding", HnswConfig::new(2, metric))
        .expect("index");
    db
}

/// `long` points the same way as the query; `close` is near it.
fn long_and_close(metric: DistanceMetric) -> (AletheiaDB, NodeId, NodeId) {
    let db = db_with(metric);
    let long = add(&db, &[10.0, 0.0]);
    let close = add(&db, &[1.0, 0.1]);
    (db, long, close)
}

fn rows(db: &AletheiaDB, q: &str) -> Vec<QueryRow> {
    db.execute_aql(q)
        .and_then(|r| r.collect_all())
        .unwrap_or_else(|e| panic!("{q}: {e}"))
}

fn ids(rows: &[QueryRow]) -> Vec<NodeId> {
    rows.iter()
        .map(|r| r.entity.as_node().expect("node row").id)
        .collect()
}

fn run(db: &AletheiaDB, query: Query) -> Vec<NodeId> {
    ids(&db
        .execute_query(query)
        .and_then(|r| r.collect_all())
        .expect("query"))
}

/// Score an index with `metric` gives (higher is closer).
fn index_score(metric: DistanceMetric, q: &[f32], v: &[f32]) -> f32 {
    let dot: f32 = q.iter().zip(v).map(|(a, b)| a * b).sum();
    let norm = |x: &[f32]| x.iter().map(|a| a * a).sum::<f32>().sqrt();
    match metric {
        DistanceMetric::Cosine => dot / (norm(q) * norm(v)),
        DistanceMetric::Euclidean => -q.iter().zip(v).map(|(a, b)| (a - b).powi(2)).sum::<f32>(),
        _ => dot,
    }
}

#[test]
fn using_names_the_metric_on_every_index() {
    for (index, _) in METRICS {
        let (db, long, close) = long_and_close(index);
        for (metric, name) in METRICS {
            let got = ids(&rows(
                &db,
                &format!("SIMILAR TO [1.0, 0.0] USING {name} LIMIT 2"),
            ));
            let want = if metric == DistanceMetric::Euclidean {
                [close, long]
            } else {
                [long, close]
            };
            assert_eq!(got, want, "{index:?} index, USING {name}");
        }
    }
}

#[test]
fn a_search_without_using_takes_the_index_metric() {
    let (db, long, close) = long_and_close(DistanceMetric::Euclidean);
    assert_eq!(
        ids(&rows(&db, "SIMILAR TO [1.0, 0.0] LIMIT 2")),
        [close, long]
    );
    let builder = QueryBuilder::new().find_similar(&[1.0, 0.0], 2).build();
    assert_eq!(run(&db, builder), [close, long]);
}

#[test]
fn rank_by_similarity_takes_the_index_metric_or_the_named_one() {
    for (index, _) in METRICS {
        let (db, long, close) = long_and_close(index);
        let order = |metric| match metric {
            DistanceMetric::Euclidean => [close, long],
            _ => [long, close],
        };
        let q = "MATCH (d:Doc) RANK BY SIMILARITY TO [1.0, 0.0] TOP 2 RETURN d";
        assert_eq!(ids(&rows(&db, q)), order(index), "{index:?}");
        for (metric, name) in METRICS {
            let q = format!(
                "MATCH (d:Doc) RANK BY SIMILARITY TO [1.0, 0.0] USING {name} TOP 2 RETURN d"
            );
            assert_eq!(ids(&rows(&db, &q)), order(metric), "{index:?}, {name}");
        }
    }
}

#[test]
fn builder_metrics_are_honoured() {
    let (db, long, close) = long_and_close(DistanceMetric::Cosine);
    let search = QueryBuilder::new()
        .find_similar_with_metric(&[1.0, 0.0], 2, DistanceMetric::Euclidean)
        .build();
    assert_eq!(run(&db, search), [close, long]);

    let rank = |metric| {
        QueryBuilder::new()
            .start_from(vec![long, close])
            .rank_by_similarity_builder(&[1.0, 0.0], 2)
            .metric(metric)
            .finish()
            .build()
    };
    assert_eq!(run(&db, rank(RankMetric::Euclidean)), [close, long]);
    assert_eq!(run(&db, rank(RankMetric::Cosine)), [long, close]);
}

#[test]
fn an_exact_search_reads_the_indexed_property_of_several() {
    let db = AletheiaDB::new().expect("db");
    for property in ["abstract", "embedding"] {
        db.enable_vector_index(property, HnswConfig::new(2, DistanceMetric::Cosine))
            .expect("index");
    }
    let node = |a: &[f32], e: &[f32]| {
        let props = PropertyMapBuilder::new()
            .insert_vector("abstract", a)
            .insert_vector("embedding", e)
            .build();
        db.create_node("Doc", props).expect("node")
    };
    let first = node(&[0.0, 1.0], &[1.0, 0.0]);
    let second = node(&[1.0, 0.0], &[0.0, 1.0]);
    for q in [
        "SIMILAR TO [1.0, 0.0] LIMIT 2",
        "SIMILAR TO [1.0, 0.0] USING EUCLIDEAN LIMIT 2",
        "MATCH (d:Doc) RANK BY SIMILARITY TO [1.0, 0.0] TOP 2 RETURN d",
    ] {
        assert_eq!(ids(&rows(&db, q)), [first, second], "{q}");
    }
}

#[test]
fn an_exact_search_skips_vectors_the_index_does_not_hold() {
    let db = AletheiaDB::new().expect("db");
    // Written before the index: a wrong dimension, and no vector at all.
    add(&db, &[1.0, 0.0, 0.0]);
    db.create_node("Doc", PropertyMapBuilder::new().build())
        .expect("node");
    db.enable_vector_index("embedding", HnswConfig::new(2, DistanceMetric::Cosine))
        .expect("index");
    let kept = add(&db, &[1.0, 0.1]);
    let got = rows(&db, "SIMILAR TO [1.0, 0.0] USING EUCLIDEAN LIMIT 5");
    assert_eq!(ids(&got), [kept]);
}

#[test]
fn an_exact_search_checks_the_query_vector_as_the_index_does() {
    let (db, ..) = long_and_close(DistanceMetric::Cosine);
    for q in [
        "SIMILAR TO [1.0] USING COSINE LIMIT 2",
        "SIMILAR TO [1.0] USING EUCLIDEAN LIMIT 2",
    ] {
        let err = db
            .execute_aql(q)
            .and_then(|r| r.collect_all())
            .expect_err(q);
        assert!(
            matches!(
                err,
                Error::Vector(VectorError::DimensionMismatch {
                    expected: 2,
                    actual: 1
                })
            ),
            "{q}: {err}"
        );
    }
}

#[test]
fn an_exact_search_fills_k_from_the_namespace_scope() {
    let db = db_with(DistanceMetric::Cosine);
    let scoped = db
        .create_node_in_namespace(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[5.0, 5.0])
                .build(),
            "agent_a",
        )
        .expect("node");
    add(&db, &[1.0, 0.0]);
    let scope = NamespaceScope::single(Namespace::new("agent_a").expect("namespace"));
    let got = db
        .execute_aql_scoped("SIMILAR TO [1.0, 0.0] USING EUCLIDEAN LIMIT 1", scope)
        .and_then(|r| r.collect_all())
        .expect("query");
    assert_eq!(ids(&got), [scoped]);
}

#[test]
fn an_as_of_search_scores_the_vectors_of_that_time() {
    let db = AletheiaDB::new().expect("db");
    let hnsw = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_temporal_vector_index("embedding", TemporalVectorConfig::default_with_hnsw(hnsw))
        .expect("index");
    let long = add(&db, &[10.0, 0.0]);
    let close = add(&db, &[1.0, 0.1]);
    let then = time::now();
    std::thread::sleep(std::time::Duration::from_millis(5));
    // Now the two trade places.
    let set = |id, v: &[f32]| {
        let props = PropertyMapBuilder::new()
            .insert_vector("embedding", v)
            .build();
        db.write(|tx| tx.update_node(id, props)).expect("update");
    };
    set(long, &[1.0, 0.1]);
    set(close, &[10.0, 0.0]);

    let search = |metric| {
        QueryBuilder::new()
            .as_of(then, then)
            .find_similar_with_metric(&[1.0, 0.0], 2, metric)
            .build()
    };
    assert_eq!(run(&db, search(DistanceMetric::Euclidean)), [close, long]);
    assert_eq!(
        ids(&rows(&db, "SIMILAR TO [1.0, 0.0] USING EUCLIDEAN LIMIT 2")),
        [long, close]
    );
}

#[test]
fn a_metric_that_cannot_be_scored_is_refused() {
    let unsupported = |db: &AletheiaDB, query: Query| {
        let err = db
            .execute_query(query)
            .and_then(|r| r.collect_all())
            .expect_err("refused");
        assert!(
            matches!(err, Error::Query(QueryError::UnsupportedFeature { .. })),
            "{err}"
        );
    };
    // The index cannot answer the metric and neither can a scan.
    let (db, ..) = long_and_close(DistanceMetric::Cosine);
    unsupported(
        &db,
        QueryBuilder::new()
            .find_similar_with_metric(&[1.0, 0.0], 2, DistanceMetric::Tanimoto)
            .build(),
    );
    // A rank that names no metric, on an index whose metric only it computes.
    let (db, long, close) = long_and_close(DistanceMetric::Tanimoto);
    let start = || QueryBuilder::new().start_from(vec![long, close]);
    unsupported(&db, start().rank_by_similarity(&[1.0, 0.0], 2).build());
    // Naming one works.
    let named = start()
        .rank_by_similarity_builder(&[1.0, 0.0], 2)
        .metric(RankMetric::Euclidean)
        .finish()
        .build();
    assert_eq!(run(&db, named), [close, long]);
}

#[test]
fn a_custom_metric_index_does_not_answer_a_named_metric() {
    let db = AletheiaDB::new().expect("db");
    // A constant distance: the index alone cannot order anything.
    let config = HnswConfig::new(2, DistanceMetric::Cosine).with_custom_metric("flat", |_, _| 1.0);
    db.enable_vector_index("embedding", config).expect("index");
    let far = add(&db, &[0.0, 1.0]);
    let near = add(&db, &[1.0, 0.1]);
    let got = rows(&db, "SIMILAR TO [1.0, 0.0] USING COSINE LIMIT 2");
    assert_eq!(ids(&got), [near, far]);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// For every index metric and named metric, the top-k scores are the best
    /// `k` scores of the named metric.
    #[test]
    fn using_matches_a_brute_force_sort(
        vectors in prop::collection::vec((-50i8..50, 1i8..50), 1..12),
        (qx, qy) in (-50i8..50, 1i8..50),
        k in 1usize..14,
    ) {
        let vectors: Vec<[f32; 2]> = vectors
            .into_iter()
            .map(|(x, y)| [f32::from(x), f32::from(y)])
            .collect();
        let query = [f32::from(qx), f32::from(qy)];
        for (index, _) in METRICS {
            let db = db_with(index);
            for v in &vectors {
                add(&db, v);
            }
            for (metric, name) in METRICS {
                let q = format!("SIMILAR TO [{qx}, {qy}] USING {name} LIMIT {k}");
                let got: Vec<f32> = rows(&db, &q)
                    .iter()
                    .map(|r| r.score.expect("score"))
                    .collect();
                let mut want: Vec<f32> = vectors
                    .iter()
                    .map(|v| index_score(metric, &query, v))
                    .collect();
                want.sort_by(|a, b| b.total_cmp(a));
                want.truncate(k);
                prop_assert_eq!(got.len(), want.len(), "{:?} {}", index, q);
                for (g, w) in got.iter().zip(&want) {
                    prop_assert!(
                        (g - w).abs() <= 1e-3 * w.abs().max(1.0),
                        "{:?} {}: {:?} != {:?}", index, q, got, want
                    );
                }
            }
        }
    }
}
