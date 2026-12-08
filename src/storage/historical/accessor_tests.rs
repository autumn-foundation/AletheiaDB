//! Historical-storage surfaces only higher layers reached (Issue #3948):
//! retraction versions written directly, hot-tier accounting, edge snapshot
//! policy defaults, and the cache-metric ratios.

use super::*;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;

fn ts(micros: i64) -> Timestamp {
    Timestamp::from(micros)
}

fn props(name: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("name", name).build()
}

/// A retraction closes the valid interval at `valid_to`: valid-time reads
/// before it still see the node, reads at or after it do not.
#[test]
fn retracted_node_version_stays_visible_before_valid_to() {
    let mut storage = HistoricalStorage::default();
    let node = NodeId::new(1).expect("id");
    let label = GLOBAL_INTERNER.intern("Person").expect("intern");

    storage
        .add_node_version(
            node,
            VersionId::new(1).expect("v"),
            ts(100),
            ts(100),
            label,
            props("Ada"),
            false,
        )
        .expect("create");
    storage
        .close_node_version_transaction_time(VersionId::new(1).expect("v"), ts(200))
        .expect("close");
    storage
        .add_retracted_node_version(
            node,
            VersionId::new(2).expect("v"),
            ts(100),
            ts(300),
            ts(200),
            label,
            props("Ada"),
        )
        .expect("retract");

    let before = storage
        .get_node_at_time(node, ts(250), ts(250))
        .expect("visible before valid_to");
    assert_eq!(before.properties.get("name"), props("Ada").get("name"));
    assert!(storage.get_node_at_time(node, ts(300), ts(250)).is_err());
    assert!(storage.get_node_at_time(node, ts(400), ts(250)).is_err());
    // Before the retraction was recorded, the open-ended version answers.
    assert!(storage.get_node_at_time(node, ts(400), ts(150)).is_ok());

    assert_eq!(storage.hot_version_count(), 2);
    assert_eq!(
        storage.hot_memory_usage(),
        2 * std::mem::size_of::<NodeVersion>()
    );
}

#[test]
fn retracted_edge_version_stays_visible_before_valid_to() {
    let mut storage = HistoricalStorage::new();
    let edge = EdgeId::new(7).expect("id");
    let (a, b) = (NodeId::new(1).expect("a"), NodeId::new(2).expect("b"));
    let label = GLOBAL_INTERNER.intern("KNOWS").expect("intern");

    storage
        .add_edge_version(
            edge,
            VersionId::new(1).expect("v"),
            ts(100),
            ts(100),
            label,
            a,
            b,
            props("e"),
            false,
        )
        .expect("create");
    storage
        .close_edge_version_transaction_time(VersionId::new(1).expect("v"), ts(200))
        .expect("close");
    storage
        .add_retracted_edge_version(
            edge,
            VersionId::new(2).expect("v"),
            ts(100),
            ts(300),
            ts(200),
            label,
            a,
            b,
            props("e"),
        )
        .expect("retract");

    let before = storage
        .get_edge_at_time(edge, ts(250), ts(250))
        .expect("visible");
    assert_eq!((before.source, before.target), (a, b));
    assert!(storage.get_edge_at_time(edge, ts(300), ts(250)).is_err());
    assert_eq!(storage.hot_version_count(), 2);
    assert_eq!(
        storage.hot_memory_usage(),
        2 * std::mem::size_of::<EdgeVersion>()
    );
}

#[test]
fn edge_snapshot_policy_override_clears_back_to_the_default() {
    let mut storage = HistoricalStorage::new();
    let edge = EdgeId::new(3).expect("id");
    assert_eq!(
        storage.default_edge_snapshot_policy(),
        SnapshotPolicy::Snapshot
    );

    storage.set_edge_snapshot_policy(edge, SnapshotPolicy::Skip);
    assert_eq!(storage.edge_snapshot_policy(edge), SnapshotPolicy::Skip);
    assert_eq!(
        storage.clear_edge_snapshot_policy(edge),
        Some(SnapshotPolicy::Skip)
    );
    assert_eq!(storage.clear_edge_snapshot_policy(edge), None);
    assert_eq!(storage.edge_snapshot_policy(edge), SnapshotPolicy::Snapshot);

    storage.set_default_edge_snapshot_policy(SnapshotPolicy::Skip);
    assert_eq!(storage.default_edge_snapshot_policy(), SnapshotPolicy::Skip);
    assert_eq!(storage.edge_snapshot_policy(edge), SnapshotPolicy::Skip);
}

#[test]
fn cache_metric_rates_split_the_total() {
    let none = CacheMetrics {
        primary_cache_hits: 0,
        anchor_cache_hits: 0,
        full_reconstructions: 0,
        partial_cache_hits: 0,
    };
    assert_eq!(none.primary_hit_rate(), None);
    assert_eq!(none.anchor_fallback_rate(), None);
    assert_eq!(none.reconstruction_rate(), None);

    let some = CacheMetrics {
        primary_cache_hits: 6,
        anchor_cache_hits: 3,
        full_reconstructions: 1,
        partial_cache_hits: 1,
    };
    assert_eq!(some.primary_hit_rate(), Some(0.6));
    assert_eq!(some.anchor_fallback_rate(), Some(0.3));
    assert_eq!(some.reconstruction_rate(), Some(0.1));
    assert_eq!(some.hit_rate(), Some(0.9));
}

#[test]
fn estimated_cache_memory_counts_every_cache() {
    let stats = HistoricalStats {
        total_node_versions: 0,
        total_edge_versions: 0,
        node_anchor_count: 0,
        node_delta_count: 0,
        edge_anchor_count: 0,
        edge_delta_count: 0,
        unique_nodes: 0,
        unique_edges: 0,
        node_cache_entries: 1,
        edge_cache_entries: 2,
        node_anchor_cache_entries: 3,
        edge_anchor_cache_entries: 4,
    };
    assert_eq!(stats.estimated_cache_memory_bytes(), 10 * 150);
    assert_eq!(
        HistoricalStorage::new()
            .stats()
            .estimated_cache_memory_bytes(),
        0
    );
}

#[test]
fn unbounded_retention_has_no_limits() {
    let policy = RetentionPolicy::unbounded();
    assert_eq!(policy.max_versions_per_entity, usize::MAX);
    assert_eq!(policy.max_age_ms, i64::MAX);
    assert_ne!(policy, RetentionPolicy::default());
}
