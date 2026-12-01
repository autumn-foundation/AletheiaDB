//! 🛡️ Sentry Coverage Tests for Temporal Vector Indexing
//!
//! Targeted tests for edge cases and error paths of the temporal vector
//! index: thresholds, observers, stats, and removal on the HNSW search path.

use super::*;
use crate::core::error::Result;
use crate::core::id::{NodeId, VersionId};
use crate::core::observer::{StorageEvent, StorageObserver};
use crate::index::vector::{DistanceMetric, HnswConfig};
use std::collections::HashSet;
use std::sync::Arc;

#[test]
fn test_config_coverage() {
    let config = TemporalVectorConfig::with_change_threshold(
        HnswConfig::new(4, DistanceMetric::Cosine),
        0.5,
    );
    assert!(
        matches!(config.snapshot_strategy, SnapshotStrategy::ChangeThreshold(t) if (t - 0.5).abs() < f64::EPSILON)
    );
}

#[test]
fn test_observer_coverage() -> Result<()> {
    let config =
        TemporalVectorConfig::default_with_hnsw(HnswConfig::new(4, DistanceMetric::Cosine));
    let index = Arc::new(TemporalVectorIndex::new(config)?);
    let observer = VectorIndexObserver::new(index);

    // Use NodeVersionCreated with is_anchor=false to hit the "not interested" path
    let event = StorageEvent::NodeVersionCreated {
        version_id: VersionId::new(1).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        timestamp: 100.into(),
        is_anchor: false,
    };

    // on_event logic:
    // match event { NodeAnchorCreated | EdgeAnchorCreated => ... , _ => Ok(()) }
    // So this should hit the wildcard.
    assert!(observer.on_event(&event).is_ok());

    // verify interested_in coverage too
    assert!(!observer.interested_in(&event)); // Should be false for non-anchor events

    Ok(())
}

#[test]
fn test_stats_coverage() {
    let stats = MemoryStats {
        changes_accumulated_size: 100,
        vectors_changed_since_snapshot: 0,
        snapshots_since_full: 0,
        total_snapshots: 0,
        current_vectors: 0,
    };
    assert_eq!(stats.estimated_accumulated_bytes(), 800);
}

#[test]
fn test_delta_search_with_filter_coverage() -> Result<()> {
    // Setup: Create a temporal index
    let config = TemporalVectorConfig {
        snapshot_strategy: SnapshotStrategy::TransactionInterval(1), // Snapshot every txn
        full_snapshot_interval: 10,                                  // Ensure next is Delta
        hnsw_config: Some(HnswConfig::new(2, DistanceMetric::Cosine)),
        ..TemporalVectorConfig::default_temporal_only()
    };
    let index = TemporalVectorIndex::with_tiers(
        config,
        SnapshotTierConfig::default().with_exact_search_limit(0),
    )?;

    let id1 = NodeId::new(1).unwrap();
    let id2 = NodeId::new(2).unwrap();
    let id3 = NodeId::new(3).unwrap(); // Will be removed

    // Batch 1: id1, id3
    index.add_batch(&[
        (id1, vec![1.0, 0.0], 100.into()),
        (id3, vec![0.0, 1.0], 100.into()),
    ])?;
    index.on_transaction_at(100.into())?; // Snapshot 1 (Full) containing id1, id3

    // Batch 2: Add id2, Remove id3
    index.add(id2, &[0.5, 0.5], 200.into())?;
    index.remove(id3, 200.into())?;
    index.on_transaction_at(200.into())?; // Snapshot 2 (Delta)
    // Delta should have: Added: {id2}, Removed: {id3}, Base: Snapshot 1

    // The HNSW path: an anchor HNSW at snapshot 1, then the changes.
    let results = index.find_similar_as_of(&[1.0, 0.0], 10, 200.into())?;
    let ids: HashSet<NodeId> = results.iter().map(|(id, _)| *id).collect();
    assert!(ids.contains(&id1));
    assert!(ids.contains(&id2));
    assert!(!ids.contains(&id3));
    assert!(index.tier_stats().hnsw_builds >= 1);

    Ok(())
}
