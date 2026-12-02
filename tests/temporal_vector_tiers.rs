//! The temporal vector index keeps old snapshots on disk. An open and a
//! commit build no snapshot HNSW.

use aletheiadb::config::{VectorIndexConfigBuilder, durable_config_for_data_dir};
use aletheiadb::core::NodeId;
use aletheiadb::core::temporal::{Timestamp, time};
use aletheiadb::index::vector::temporal::{
    RetentionPolicy, SnapshotStrategy, SnapshotTierConfig, TemporalVectorConfig,
};
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::storage::wal::DurabilityMode;
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use std::path::Path;

const PROPERTY: &str = "embedding";
const DIMS: usize = 8;

fn hnsw() -> HnswConfig {
    HnswConfig::new(DIMS, DistanceMetric::Cosine)
}

fn temporal(max_snapshots: usize) -> TemporalVectorConfig {
    TemporalVectorConfig {
        snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
        retention_policy: RetentionPolicy::KeepAll,
        max_snapshots,
        full_snapshot_interval: 32,
        hnsw_config: Some(hnsw()),
    }
}

/// Open with a fast WAL and the given snapshot tiers.
fn open(dir: &Path, tiers: SnapshotTierConfig) -> AletheiaDB {
    let mut config = durable_config_for_data_dir(dir);
    config.wal.durability_mode = DurabilityMode::Synchronous;
    config.vector = VectorIndexConfigBuilder::new()
        .temporal_tiers(tiers)
        .build();
    AletheiaDB::with_unified_config(config).unwrap()
}

fn vector(i: usize) -> Vec<f32> {
    (0..DIMS)
        .map(|d| ((i * 7 + d * 3) % 11) as f32 + 1.0)
        .collect()
}

fn ids_at(db: &AletheiaDB, t: Timestamp) -> Vec<NodeId> {
    let mut ids: Vec<NodeId> = db
        .find_similar_as_of_in(PROPERTY, &vector(0), 2000, t)
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    ids.sort_unstable();
    ids
}

#[test]
fn reopen_with_1000_snapshots_builds_no_hnsw_before_the_first_as_of_search() {
    let dir = tempfile::tempdir().unwrap();
    let hnsw_tiers = SnapshotTierConfig::default().with_exact_search_limit(0);
    let mut marks = Vec::new();
    {
        let db = open(dir.path(), hnsw_tiers.clone());
        db.enable_vector_index(PROPERTY, hnsw()).unwrap();
        db.enable_temporal_vector_index(PROPERTY, temporal(1000))
            .unwrap();
        for i in 0..1050 {
            db.create_node(
                "Fact",
                PropertyMapBuilder::new()
                    .insert_vector(PROPERTY, &vector(i))
                    .build(),
            )
            .unwrap();
            if i % 150 == 149 {
                marks.push(time::now());
            }
        }
        let stats = db.temporal_vector_tier_stats(PROPERTY).unwrap();
        assert_eq!(stats.hnsw_builds, 0, "commits build no snapshot HNSW");
        assert!(stats.disk_snapshots > 0, "old snapshots are on disk");
        db.persist_indexes().unwrap();
    }

    let db = open(dir.path(), hnsw_tiers);
    let stats = db.temporal_vector_tier_stats(PROPERTY).unwrap();
    assert_eq!(stats.recent_snapshots + stats.disk_snapshots, 1000);
    assert_eq!(stats.hnsw_builds, 0, "the open builds no snapshot HNSW");

    // The newest 1,000 of 1,050 commits have a snapshot.
    let old = marks[1];
    assert_eq!(ids_at(&db, old).len(), 300);
    assert!(db.temporal_vector_tier_stats(PROPERTY).unwrap().hnsw_builds >= 1);
}

fn hits_at(db: &AletheiaDB, t: Timestamp) -> Vec<(NodeId, f32)> {
    let mut hits = db
        .find_similar_as_of_in(PROPERTY, &vector(0), 2000, t)
        .unwrap();
    hits.sort_by_key(|(id, _)| *id);
    hits
}

#[test]
fn as_of_hits_are_the_same_after_reopen_and_spill() {
    let dir = tempfile::tempdir().unwrap();
    let tiers = SnapshotTierConfig::default().with_recent_window(4);
    let mut before = Vec::new();
    {
        let db = open(dir.path(), tiers.clone());
        db.enable_vector_index(PROPERTY, hnsw()).unwrap();
        db.enable_temporal_vector_index(PROPERTY, temporal(100))
            .unwrap();
        for i in 0..40 {
            db.create_node(
                "Fact",
                PropertyMapBuilder::new()
                    .insert_vector(PROPERTY, &vector(i))
                    .build(),
            )
            .unwrap();
            let t = time::now();
            before.push((t, hits_at(&db, t)));
        }
        db.persist_indexes().unwrap();
    }
    let db = open(dir.path(), tiers);
    // A background job moves the rebuilt snapshots to disk after the open.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while db
        .temporal_vector_tier_stats(PROPERTY)
        .unwrap()
        .recent_snapshots
        > 4
    {
        assert!(std::time::Instant::now() < deadline, "spill backlog stuck");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        db.temporal_vector_tier_stats(PROPERTY)
            .unwrap()
            .disk_snapshots
            > 0
    );
    for (t, hits) in before {
        assert_eq!(hits_at(&db, t), hits, "ids and scores");
    }
}

#[test]
fn tier_stats_is_none_without_a_temporal_index() {
    let db = AletheiaDB::new().unwrap();
    assert!(db.temporal_vector_tier_stats(PROPERTY).is_none());
}

#[test]
fn a_temporal_index_with_another_hnsw_config_keeps_its_own_live_index() {
    let db = AletheiaDB::new().unwrap();
    db.enable_vector_index(PROPERTY, hnsw()).unwrap();
    let mut other = hnsw();
    other.m = 8;
    let mut config = temporal(100);
    config.hnsw_config = Some(other);
    db.enable_temporal_vector_index(PROPERTY, config).unwrap();
    for i in 0..5 {
        db.create_node(
            "Fact",
            PropertyMapBuilder::new()
                .insert_vector(PROPERTY, &vector(i))
                .build(),
        )
        .unwrap();
    }
    assert_eq!(ids_at(&db, time::now()).len(), 5);
}
