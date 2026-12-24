//! Tests for the unified `SimilarityQuery` builder API (Issue #352).
//!
//! These verify the builder-based `db.similarity_search(...)` entry point that
//! consolidates the previously separate `find_similar*` methods, and that it
//! stays in parity with the (now deprecated) legacy methods.

use aletheiadb::core::id::NodeId;
use aletheiadb::core::namespace::NamespaceScope;
use aletheiadb::core::property::PropertyMapBuilder;
use aletheiadb::index::vector::temporal::TemporalVectorConfig;
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::{AletheiaDB, SimilarityQuery};

/// Build a small database with three labeled documents and a vector index.
fn setup_db() -> (AletheiaDB, NodeId, NodeId, NodeId) {
    let db = AletheiaDB::new().unwrap();
    let config = HnswConfig::new(3, DistanceMetric::Cosine).with_capacity(100);
    db.enable_vector_index("embedding", config).unwrap();

    let doc1 = db
        .create_node(
            "Document",
            PropertyMapBuilder::new()
                .insert("title", "Rust Programming")
                .insert_vector("embedding", &[1.0f32, 0.0, 0.0])
                .build(),
        )
        .unwrap();
    let doc2 = db
        .create_node(
            "Document",
            PropertyMapBuilder::new()
                .insert("title", "Rust Advanced")
                .insert_vector("embedding", &[0.9f32, 0.1, 0.0])
                .build(),
        )
        .unwrap();
    let person = db
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert("name", "Alice")
                .insert_vector("embedding", &[0.85f32, 0.15, 0.0])
                .build(),
        )
        .unwrap();
    (db, doc1, doc2, person)
}

#[test]
fn builder_defaults_and_setters() {
    let (_db, doc1, _doc2, _person) = setup_db();
    // A from_node query with default k should be constructible.
    let _q = SimilarityQuery::from_node(doc1);
    // And fully configured via the fluent setters.
    let _q2 = SimilarityQuery::from_embedding(vec![0.1f32, 0.2, 0.3])
        .k(5)
        .with_label("Document");
}

#[test]
fn from_node_matches_legacy_find_similar() {
    let (db, doc1, _doc2, _person) = setup_db();

    let expected = {
        #[allow(deprecated)]
        db.find_similar(doc1, 2).unwrap()
    };
    let actual = db
        .similarity_search(SimilarityQuery::from_node(doc1).k(2))
        .unwrap();
    assert_eq!(expected, actual);
}

#[test]
fn from_node_with_label_matches_legacy() {
    let (db, doc1, _doc2, person) = setup_db();

    let expected = {
        #[allow(deprecated)]
        db.find_similar_with_label(doc1, "Document", 5).unwrap()
    };
    let actual = db
        .similarity_search(SimilarityQuery::from_node(doc1).k(5).with_label("Document"))
        .unwrap();
    assert_eq!(expected, actual);
    // Label filtering must exclude the Person node.
    assert!(actual.iter().all(|(id, _)| *id != person));
}

#[test]
fn from_embedding_matches_legacy() {
    let (db, _doc1, _doc2, _person) = setup_db();
    let query = [0.95f32, 0.05, 0.0];

    let expected = {
        #[allow(deprecated)]
        db.find_similar_by_embedding(&query, 3).unwrap()
    };
    let actual = db
        .similarity_search(SimilarityQuery::from_embedding(query.to_vec()).k(3))
        .unwrap();
    assert_eq!(expected, actual);
}

#[test]
fn from_embedding_with_label_matches_legacy() {
    let (db, _doc1, _doc2, _person) = setup_db();
    let query = [0.95f32, 0.05, 0.0];

    let expected = {
        #[allow(deprecated)]
        db.find_similar_by_embedding_with_label(&query, "Document", 5)
            .unwrap()
    };
    let actual = db
        .similarity_search(
            SimilarityQuery::from_embedding(query.to_vec())
                .k(5)
                .with_label("Document"),
        )
        .unwrap();
    assert_eq!(expected, actual);
}

#[test]
fn from_embedding_at_time_matches_legacy() {
    let db = AletheiaDB::new().unwrap();
    let hnsw = HnswConfig::new(3, DistanceMetric::Cosine);
    db.enable_temporal_vector_index("embedding", TemporalVectorConfig::default_with_hnsw(hnsw))
        .unwrap();

    let _node = db
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[1.0f32, 0.0, 0.0])
                .build(),
        )
        .unwrap();

    let ts = aletheiadb::core::temporal::time::now();
    let query = [1.0f32, 0.0, 0.0];

    let expected = {
        #[allow(deprecated)]
        db.find_similar_as_of(&query, 5, ts)
    };
    let actual = db.similarity_search(
        SimilarityQuery::from_embedding(query.to_vec())
            .k(5)
            .at_time(ts),
    );

    // Both paths should agree (either both Ok with equal results, or both Err).
    match (expected, actual) {
        (Ok(e), Ok(a)) => assert_eq!(e, a),
        (Err(_), Err(_)) => {}
        other => panic!("legacy and builder paths disagree: {other:?}"),
    }
}

#[test]
fn unsupported_node_plus_time_errors() {
    let (db, doc1, _doc2, _person) = setup_db();
    let ts = aletheiadb::core::temporal::time::now();
    let result = db.similarity_search(SimilarityQuery::from_node(doc1).k(5).at_time(ts));
    assert!(result.is_err(), "node + at_time should be rejected");
}

#[test]
fn unsupported_embedding_label_plus_time_errors() {
    let (db, _doc1, _doc2, _person) = setup_db();
    let ts = aletheiadb::core::temporal::time::now();
    let result = db.similarity_search(
        SimilarityQuery::from_embedding(vec![0.1f32, 0.2, 0.3])
            .k(5)
            .with_label("Document")
            .at_time(ts),
    );
    assert!(
        result.is_err(),
        "embedding + label + at_time should be rejected"
    );
}

// ---------------------------------------------------------------------------
// Property selection with several vector indexes (Issue #4117)
// ---------------------------------------------------------------------------

/// A database where every node ranks differently by `body_emb` (2 dimensions)
/// and `title_emb` (3 dimensions). Returns `(db, query, title, body)`: `title`
/// is nearest to `query` by title, and `body` is nearest by body.
fn two_index_db() -> (AletheiaDB, NodeId, NodeId, NodeId) {
    let db = AletheiaDB::new().unwrap();
    for (property, dimensions) in [("body_emb", 2), ("title_emb", 3)] {
        db.enable_vector_index(
            property,
            HnswConfig::new(dimensions, DistanceMetric::Cosine).with_capacity(100),
        )
        .unwrap();
    }
    let doc = |title: &[f32], body: &[f32]| {
        db.create_node(
            "Document",
            PropertyMapBuilder::new()
                .insert_vector("title_emb", title)
                .insert_vector("body_emb", body)
                .build(),
        )
        .unwrap()
    };
    let query = doc(&[1.0, 0.0, 0.0], &[1.0, 0.0]);
    let title = doc(&[0.9, 0.1, 0.0], &[0.0, 1.0]);
    let body = doc(&[0.0, 1.0, 0.0], &[0.9, 0.1]);
    (db, query, title, body)
}

fn ids(results: &[(NodeId, f32)]) -> Vec<NodeId> {
    results.iter().map(|(id, _)| *id).collect()
}

#[test]
fn property_selects_the_index_for_every_source_and_label() {
    let (db, query, title, body) = two_index_db();
    for (property, embedding, nearest) in [
        ("title_emb", vec![1.0f32, 0.0, 0.0], title),
        ("body_emb", vec![1.0f32, 0.0], body),
    ] {
        let from_node = SimilarityQuery::from_node(query).property(property).k(1);
        let from_embedding = SimilarityQuery::from_embedding(embedding)
            .property(property)
            .k(2);
        for (search, expected) in [
            (from_node.clone(), vec![nearest]),
            (from_node.with_label("Document"), vec![nearest]),
            (from_embedding.clone(), vec![query, nearest]),
            (from_embedding.with_label("Document"), vec![query, nearest]),
        ] {
            let results = db.similarity_search(search.clone()).unwrap();
            assert_eq!(ids(&results), expected, "{search:?}");
        }
        let other_label = SimilarityQuery::from_node(query)
            .property(property)
            .with_label("Person");
        assert!(db.similarity_search(other_label).unwrap().is_empty());
    }
}

#[test]
fn scoped_searches_select_the_index_by_property() {
    let (db, query, title, body) = two_index_db();
    let scope = NamespaceScope::default();
    for (property, embedding, nearest) in [
        ("title_emb", vec![1.0f32, 0.0, 0.0], title),
        ("body_emb", vec![1.0f32, 0.0], body),
    ] {
        let by_node = db
            .find_similar_in_scoped(property, query, 1, &scope)
            .unwrap();
        assert_eq!(ids(&by_node), [nearest], "{property}");
        let by_embedding = db
            .find_similar_by_embedding_in_scoped(property, &embedding, 2, &scope)
            .unwrap();
        assert_eq!(ids(&by_embedding), [query, nearest], "{property}");
    }
}

#[test]
fn a_property_without_an_index_is_an_error() {
    let (db, query, ..) = two_index_db();
    for search in [
        SimilarityQuery::from_node(query),
        SimilarityQuery::from_embedding(vec![1.0f32, 0.0]),
    ] {
        let error = db
            .similarity_search(search.property("summary_emb"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("summary_emb"), "{error}");
    }
}

#[test]
fn property_selects_the_temporal_index() {
    let db = AletheiaDB::new().unwrap();
    for property in ["body_emb", "title_emb"] {
        db.enable_temporal_vector_index(
            property,
            TemporalVectorConfig::default_with_hnsw(HnswConfig::new(2, DistanceMetric::Cosine)),
        )
        .unwrap();
    }
    let doc = |title: &[f32], body: &[f32]| {
        db.create_node(
            "Document",
            PropertyMapBuilder::new()
                .insert_vector("title_emb", title)
                .insert_vector("body_emb", body)
                .build(),
        )
        .unwrap()
    };
    let title = doc(&[1.0, 0.0], &[0.0, 1.0]);
    let body = doc(&[0.0, 1.0], &[1.0, 0.0]);
    let now = aletheiadb::core::temporal::time::now();
    for (property, nearest) in [("title_emb", title), ("body_emb", body)] {
        let results = db
            .similarity_search(
                SimilarityQuery::from_embedding(vec![1.0f32, 0.0])
                    .property(property)
                    .k(1)
                    .at_time(now),
            )
            .unwrap();
        assert_eq!(ids(&results), [nearest], "{property}");
    }
}

/// A query that names no property reads `embedding`, and `similar_to` accepts
/// any indexed property, whatever other index sorts first.
#[test]
fn query_operators_do_not_fall_back_to_the_first_index() {
    let db = AletheiaDB::new().unwrap();
    for property in ["body_emb", "embedding", "title_emb"] {
        db.enable_vector_index(property, HnswConfig::new(2, DistanceMetric::Cosine))
            .unwrap();
    }
    let doc = |embedding: &[f32], body: &[f32], title: &[f32]| {
        db.create_node(
            "Document",
            PropertyMapBuilder::new()
                .insert_vector("embedding", embedding)
                .insert_vector("body_emb", body)
                .insert_vector("title_emb", title)
                .build(),
        )
        .unwrap()
    };
    let source = doc(&[1.0, 0.0], &[1.0, 0.0], &[1.0, 0.0]);
    let by_default = doc(&[0.9, 0.1], &[0.0, 1.0], &[0.0, 1.0]);
    let _by_body = doc(&[0.0, 1.0], &[0.9, 0.1], &[0.0, 1.0]);
    let by_title = doc(&[0.0, 1.0], &[0.0, 1.0], &[0.9, 0.1]);

    let run = |query: aletheiadb::query::Query| -> Vec<NodeId> {
        db.execute_query(query)
            .unwrap()
            .map(|row| row.unwrap().entity.node_id().unwrap())
            .collect()
    };
    let probe = [1.0f32, 0.0];
    assert_eq!(
        run(db.query().find_similar(&probe, 2).build()),
        [source, by_default],
        "find_similar"
    );
    assert_eq!(
        run(db
            .query()
            .scan_label("Document")
            .rank_by_similarity(&probe, 2)
            .build()),
        [source, by_default],
        "rank_by_similarity"
    );
    assert_eq!(
        run(db.query().start(source).similar_to(source, 1).build()),
        [by_default],
        "similar_to"
    );
    for label in [None, Some("Document")] {
        let mut builder = db
            .query()
            .start(source)
            .similar_to_builder(source, 1)
            .property("title_emb");
        if let Some(label) = label {
            builder = builder.label_filter(label);
        }
        assert_eq!(run(builder.finish().build()), [by_title], "{label:?}");
    }
}
