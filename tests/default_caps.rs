//! Default caps must allow realistic use (Issue #3888 follow-up).
//!
//! The old defaults stopped writes to an entity after 1,000 versions and kept
//! only 100 temporal vector snapshots.

use aletheiadb::index::vector::temporal::TemporalVectorConfig;
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::{AletheiaDB, PropertyMapBuilder};

/// An entity takes more writes than the old cap of 1,000 versions.
#[test]
fn entity_accepts_more_than_one_thousand_writes() {
    let db = AletheiaDB::new().unwrap();
    let id = db
        .create_node(
            "Counter",
            PropertyMapBuilder::new().insert("n", 0i64).build(),
        )
        .unwrap();
    for n in 1..=1_200i64 {
        db.update_node_with_valid_time(id, PropertyMapBuilder::new().insert("n", n).build(), None)
            .unwrap_or_else(|e| panic!("write {n} failed: {e}"));
    }
    assert_eq!(db.get_node_history(id).unwrap().versions.len(), 1_201);
}

/// The default temporal vector config keeps more than 100 snapshots.
#[test]
fn default_temporal_vector_config_keeps_more_than_one_hundred_snapshots() {
    let db = AletheiaDB::new().unwrap();
    let hnsw = HnswConfig::new(2, DistanceMetric::Cosine);
    db.enable_temporal_vector_index("embedding", TemporalVectorConfig::default_with_hnsw(hnsw))
        .unwrap();
    // Each new node is a graph anchor, and each anchor makes a snapshot.
    for i in 0..150 {
        db.create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[1.0, i as f32])
                .build(),
        )
        .unwrap();
    }
    let count = db.temporal_vector_snapshot_count("embedding").unwrap();
    assert!(count > 100, "only {count} snapshots kept");
}
