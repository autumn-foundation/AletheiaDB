use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::time;
use crate::index::vector::DistanceMetric;

fn temporal_config() -> TemporalVectorConfig {
    use crate::index::vector::temporal::{RetentionPolicy, SnapshotStrategy};
    TemporalVectorConfig {
        snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
        retention_policy: RetentionPolicy::KeepN(100),
        max_snapshots: 100,
        full_snapshot_interval: 5,
        hnsw_config: Some(HnswConfig::new(4, DistanceMetric::Cosine)),
    }
}

fn node(id: u64, version: u64, props: PropertyMap) -> Node {
    let label = GLOBAL_INTERNER.intern("Doc").unwrap();
    Node::new(
        NodeId::new(id).unwrap(),
        label,
        props,
        VersionId::new(version).unwrap(),
    )
}

fn advance() {
    std::thread::sleep(std::time::Duration::from_millis(25));
}

/// Replaying a create followed by a vector-property removal through the
/// direct (WAL-replay) methods leaves the temporal index de-indexed at the
/// current time while an earlier snapshot still finds the vector.
#[test]
fn replay_remove_vector_deindexes_current_but_preserves_history() {
    let storage = CurrentStorage::new();
    storage
        .enable_temporal_vector_index("embedding", temporal_config())
        .unwrap();

    // Replay: create a node with an embedding (recovery.rs -> insert_node_direct).
    let target_id = NodeId::new(1).unwrap();
    let create_props = PropertyMapBuilder::new()
        .insert("name", "target")
        .insert_vector("embedding", &[1.0f32, 0.0, 0.0, 0.0])
        .build();
    let t1 = time::now();
    storage
        .insert_node_direct(node(1, 1, create_props), t1)
        .unwrap();
    storage.on_temporal_vector_transaction().unwrap();

    advance();
    let t_before_remove = time::now();
    advance();

    // Replay: update the node, dropping the embedding (recovery.rs -> update_node_direct).
    let removed_props = PropertyMapBuilder::new().insert("name", "target").build();
    let t2 = time::now();
    storage
        .update_node_direct(node(1, 2, removed_props), t2)
        .unwrap();
    storage.on_temporal_vector_transaction().unwrap();

    advance();
    let t_after_remove = time::now();

    let query = [1.0f32, 0.0, 0.0, 0.0];

    // History preserved: the pre-removal snapshot still finds the target.
    let historical = storage
        .find_similar_as_of(&query, 10, t_before_remove)
        .unwrap();
    assert!(
        historical.iter().any(|(id, _)| *id == target_id),
        "replay must preserve the pre-removal snapshot, got {historical:?}"
    );

    // De-indexed now: the post-removal snapshot must NOT return the phantom.
    let current = storage
        .find_similar_as_of(&query, 10, t_after_remove)
        .unwrap();
    assert!(
        !current.iter().any(|(id, _)| *id == target_id),
        "replay through update_node_direct must de-index the removed vector, got {current:?}"
    );
}

/// Replaying a create then an embedding overwrite reconstructs the new
/// vector at the current time and the old vector as-of the earlier snapshot.
///
/// Regression lock, not a fix discriminator: this `Some -> Some` overwrite
/// already reconstructs correctly on trunk (the add-only temporal helper
/// upserted on overwrite). The fix-discriminating replay guard is
/// `replay_remove_vector_deindexes_current_but_preserves_history` above (the
/// `Some -> None` removal that trunk's add-only helper leaked).
#[test]
fn replay_overwrite_vector_reconstructs_corrected_state() {
    let storage = CurrentStorage::new();
    storage
        .enable_temporal_vector_index("embedding", temporal_config())
        .unwrap();

    let target_id = NodeId::new(1).unwrap();
    let create_props = PropertyMapBuilder::new()
        .insert_vector("embedding", &[1.0f32, 0.0, 0.0, 0.0])
        .build();
    storage
        .insert_node_direct(node(1, 1, create_props), time::now())
        .unwrap();
    storage.on_temporal_vector_transaction().unwrap();

    advance();
    let t_before = time::now();
    advance();

    let overwrite_props = PropertyMapBuilder::new()
        .insert_vector("embedding", &[0.0f32, 1.0, 0.0, 0.0])
        .build();
    storage
        .update_node_direct(node(1, 2, overwrite_props), time::now())
        .unwrap();
    storage.on_temporal_vector_transaction().unwrap();

    advance();
    let t_after = time::now();

    // As-of before: old embedding ~identical to old query.
    let before = storage
        .find_similar_as_of(&[1.0f32, 0.0, 0.0, 0.0], 10, t_before)
        .unwrap();
    assert!(
        before
            .iter()
            .find(|(id, _)| *id == target_id)
            .is_some_and(|(_, s)| *s > 0.99),
        "replay must reconstruct the old embedding as-of before, got {before:?}"
    );

    // As-of after: new embedding ~identical to new query; old region no longer matches.
    let after_new = storage
        .find_similar_as_of(&[0.0f32, 1.0, 0.0, 0.0], 10, t_after)
        .unwrap();
    assert!(
        after_new
            .iter()
            .find(|(id, _)| *id == target_id)
            .is_some_and(|(_, s)| *s > 0.99),
        "replay must reconstruct the new embedding as-of after, got {after_new:?}"
    );
    let after_old = storage
        .find_similar_as_of(&[1.0f32, 0.0, 0.0, 0.0], 10, t_after)
        .unwrap();
    assert!(
        after_old
            .iter()
            .find(|(id, _)| *id == target_id)
            .is_none_or(|(_, s)| *s < 0.1),
        "replay must drop the old embedding region after overwrite, got {after_old:?}"
    );
}

/// Regression for the Gemini review on PR #3632: an `UpdateNode` replayed
/// against a node ABSENT from the (lagging) current-state index — the
/// `old_props == None` create-through-update branch of `update_node_direct`
/// — must index the vector into the current-state HNSW too, not only the
/// temporal index. Otherwise the vector is invisible to current-state
/// `find_similar` after recovery. Mirrors `insert_node_direct`, which
/// indexes both.
#[test]
fn update_create_path_indexes_current_state_hnsw() {
    let storage = CurrentStorage::new();
    // Current-state (non-temporal) vector index enabled; temporal one too,
    // to exercise the exact fan-out the create-through-update branch runs.
    storage
        .enable_vector_index("embedding", HnswConfig::new(4, DistanceMetric::Cosine))
        .unwrap();
    storage
        .enable_temporal_vector_index("embedding", temporal_config())
        .unwrap();

    // Drive update_node_direct on a node that was NEVER inserted, so
    // old_props resolves to None (the create-through-update / lagging-replay
    // path). This is exactly `current.update_node_direct(...)` at
    // recovery.rs when the create was already truncated past the snapshot.
    let target_id = NodeId::new(1).unwrap();
    let props = PropertyMapBuilder::new()
        .insert("name", "target")
        .insert_vector("embedding", &[1.0f32, 0.0, 0.0, 0.0])
        .build();
    storage
        .update_node_direct(node(1, 1, props), time::now())
        .unwrap();

    // The node must now be findable via the CURRENT-STATE HNSW.
    let results = storage
        .find_similar_by_embedding(&[1.0f32, 0.0, 0.0, 0.0], 10)
        .unwrap();
    assert!(
        results.iter().any(|(id, _)| *id == target_id),
        "create-through-update must index the current-state HNSW, got {results:?}"
    );
}
