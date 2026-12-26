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

/// Node 1 with vector `[1, 0]`, and a strategy that makes no snapshot.
fn anchor_request_index() -> Result<(TemporalVectorIndex, NodeId)> {
    let config = TemporalVectorConfig {
        snapshot_strategy: SnapshotStrategy::TransactionInterval(1_000),
        hnsw_config: Some(HnswConfig::new(2, DistanceMetric::Cosine)),
        ..TemporalVectorConfig::default_temporal_only()
    };
    let index = TemporalVectorIndex::new(config)?;
    let node = NodeId::new(1).unwrap();
    index.add(node, &[1.0, 0.0], 10.into())?;
    Ok((index, node))
}

fn anchor_event(timestamp: i64, edge: bool) -> StorageEvent {
    let version_id = VersionId::new(1).unwrap();
    let timestamp = timestamp.into();
    if edge {
        StorageEvent::EdgeAnchorCreated {
            version_id,
            edge_id: crate::core::id::EdgeId::new(1).unwrap(),
            timestamp,
        }
    } else {
        StorageEvent::NodeAnchorCreated {
            version_id,
            node_id: NodeId::new(1).unwrap(),
            timestamp,
        }
    }
}

/// Issue #4227: an anchor asks for a snapshot, and the end of the commit makes
/// it, with the vectors that came after the anchor.
#[test]
fn anchor_snapshot_is_made_at_the_end_of_the_commit() -> Result<()> {
    for edge in [false, true] {
        let (index, node) = anchor_request_index()?;
        let index = Arc::new(index);
        let observer = VectorIndexObserver::new(Arc::clone(&index));

        observer.on_event(&anchor_event(20, edge))?;
        assert_eq!(index.snapshot_count(), 0, "the anchor makes no snapshot");
        index.add(node, &[0.0, 1.0], 20.into())?;
        index.create_requested_snapshot(20.into())?;

        let range = TimeRange::new(0.into(), 100.into()).unwrap();
        let evolution = index.semantic_evolution(node, range)?;
        assert_eq!(evolution.len(), 1);
        assert_eq!(evolution[0].0, 20.into());
        assert_eq!(evolution[0].1.as_ref(), &[0.0, 1.0]);

        // The request is used up.
        index.create_requested_snapshot(20.into())?;
        index.create_requested_snapshot(30.into())?;
        assert_eq!(index.snapshot_count(), 1);
    }
    Ok(())
}

#[test]
fn anchors_of_one_commit_get_the_id_of_its_snapshot() -> Result<()> {
    let (index, _) = anchor_request_index()?;
    for (commit, id) in [(20, 0), (30, 1)] {
        assert_eq!(index.request_snapshot_for_anchor(commit.into()), Some(id));
        assert_eq!(index.request_snapshot_for_anchor(commit.into()), Some(id));
        index.create_requested_snapshot(commit.into())?;
        let newest = index.timeline.read().newest().unwrap();
        assert_eq!((newest.timestamp, newest.id), (commit.into(), id));
    }
    Ok(())
}

#[test]
fn a_left_over_anchor_request_makes_no_snapshot() -> Result<()> {
    let (index, _) = anchor_request_index()?;
    // The commit at 20 failed after it made an anchor.
    index.request_snapshot_for_anchor(20.into());
    index.create_requested_snapshot(30.into())?;
    assert_eq!(index.snapshot_count(), 0);

    // A late hook of the commit at 20 does not hide the request of 40.
    index.request_snapshot_for_anchor(40.into());
    index.request_snapshot_for_anchor(20.into());
    index.create_requested_snapshot(40.into())?;
    assert_eq!(index.snapshot_count(), 1);
    Ok(())
}

#[test]
fn an_anchor_of_an_empty_index_asks_for_no_snapshot() -> Result<()> {
    let config =
        TemporalVectorConfig::default_with_hnsw(HnswConfig::new(2, DistanceMetric::Cosine));
    let index = TemporalVectorIndex::new(config)?;
    assert_eq!(index.request_snapshot_for_anchor(20.into()), None);
    index.create_requested_snapshot(20.into())?;
    assert_eq!(index.snapshot_count(), 0);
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
