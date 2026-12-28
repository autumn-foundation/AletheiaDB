//! Tests for the graph delta mechanism in index persistence.
//!
//! This module validates the logic used to calculate and apply incremental changes
//! (deltas) to graph indexes, ensuring efficient and correct background persistence.

use super::*;
use crate::storage::index_persistence::formats::{
    GraphIndexDelta, PersistedEdge, PersistedNode, PersistedPropertyMap,
};
use crate::storage::index_persistence::{DELTA_MAGIC, MANIFEST_VERSION};
use tempfile::tempdir;

fn create_test_node(id: u64, label_idx: u32, version_id: u64) -> PersistedNode {
    PersistedNode {
        id,
        label_idx,
        version_id,
        properties: PersistedPropertyMap::default(),
    }
}

fn create_test_edge(
    id: u64,
    source_id: u64,
    target_id: u64,
    label_idx: u32,
    version_id: u64,
) -> PersistedEdge {
    PersistedEdge {
        id,
        source_id,
        target_id,
        label_idx,
        version_id,
        properties: PersistedPropertyMap::default(),
    }
}

#[test]
fn test_delta_additions() {
    let dir = tempdir().unwrap();
    let base_path = dir.path().join("base.idx");
    let delta_path = dir.path().join("delta.idx");

    // Base state: 1 node
    let mut base_data = new_graph_index_data();
    base_data.nodes.push(create_test_node(1, 1, 100));
    base_data.node_count = 1;
    save_graph_index(&base_data, &base_path).unwrap();

    // Modified state: 2 nodes
    let mut modified_data = base_data.clone();
    modified_data.nodes.push(create_test_node(2, 2, 101));
    modified_data.node_count = 2;

    // Save delta
    save_graph_index_delta(&base_data, &modified_data, &delta_path, 3).unwrap();

    // Load with delta
    let loaded = load_graph_index_with_delta(&base_path, &delta_path, None).unwrap();

    assert_eq!(loaded.node_count, 2);
    assert_eq!(loaded.nodes.len(), 2);
    assert!(loaded.nodes.iter().any(|n| n.id == 1));
    assert!(loaded.nodes.iter().any(|n| n.id == 2));
}

#[test]
fn test_delta_deletions() {
    let dir = tempdir().unwrap();
    let base_path = dir.path().join("base.idx");
    let delta_path = dir.path().join("delta.idx");

    // Base state: 2 nodes
    let mut base_data = new_graph_index_data();
    base_data.nodes.push(create_test_node(1, 1, 100));
    base_data.nodes.push(create_test_node(2, 2, 101));
    base_data.node_count = 2;
    save_graph_index(&base_data, &base_path).unwrap();

    // Modified state: 1 node (node 2 deleted)
    let mut modified_data = new_graph_index_data();
    modified_data.nodes.push(create_test_node(1, 1, 100));
    modified_data.node_count = 1;

    // Save delta
    save_graph_index_delta(&base_data, &modified_data, &delta_path, 3).unwrap();

    // Load with delta
    let loaded = load_graph_index_with_delta(&base_path, &delta_path, None).unwrap();

    assert_eq!(loaded.node_count, 1);
    assert_eq!(loaded.nodes.len(), 1);
    assert!(loaded.nodes.iter().any(|n| n.id == 1));
    assert!(!loaded.nodes.iter().any(|n| n.id == 2));
}

#[test]
fn test_delta_modifications() {
    let dir = tempdir().unwrap();
    let base_path = dir.path().join("base.idx");
    let delta_path = dir.path().join("delta.idx");

    // Base state
    let mut base_data = new_graph_index_data();
    base_data.nodes.push(create_test_node(1, 1, 100));
    base_data.node_count = 1;
    save_graph_index(&base_data, &base_path).unwrap();

    // Modified state: node 1 version changed
    let mut modified_data = new_graph_index_data();
    modified_data.nodes.push(create_test_node(1, 1, 102)); // Changed version
    modified_data.node_count = 1;

    // Save delta
    save_graph_index_delta(&base_data, &modified_data, &delta_path, 3).unwrap();

    // Load with delta
    let loaded = load_graph_index_with_delta(&base_path, &delta_path, None).unwrap();

    assert_eq!(loaded.node_count, 1);
    assert_eq!(loaded.nodes[0].version_id, 102);
}

#[test]
fn test_delta_mixed_operations() {
    let dir = tempdir().unwrap();
    let base_path = dir.path().join("base.idx");
    let delta_path = dir.path().join("delta.idx");

    // Base: Nodes 1, 2, 3. Edges 1 (1->2)
    let mut base_data = new_graph_index_data();
    base_data.nodes.push(create_test_node(1, 1, 100));
    base_data.nodes.push(create_test_node(2, 2, 100));
    base_data.nodes.push(create_test_node(3, 3, 100));
    base_data.edges.push(create_test_edge(1, 1, 2, 10, 200));
    base_data.node_count = 3;
    base_data.edge_count = 1;
    save_graph_index(&base_data, &base_path).unwrap();

    // Modified:
    // - Node 1 modified (ver 101)
    // - Node 2 deleted
    // - Node 3 kept
    // - Node 4 added
    // - Edge 1 deleted
    // - Edge 2 added (1->3)
    let mut modified_data = new_graph_index_data();
    modified_data.nodes.push(create_test_node(1, 1, 101));
    modified_data.nodes.push(create_test_node(3, 3, 100));
    modified_data.nodes.push(create_test_node(4, 4, 100));
    modified_data.edges.push(create_test_edge(2, 1, 3, 11, 201));
    modified_data.node_count = 3;
    modified_data.edge_count = 1;

    // Save delta
    save_graph_index_delta(&base_data, &modified_data, &delta_path, 3).unwrap();

    // Load with delta
    let loaded = load_graph_index_with_delta(&base_path, &delta_path, None).unwrap();

    assert_eq!(loaded.node_count, 3);
    assert_eq!(loaded.nodes.len(), 3);
    assert_eq!(loaded.edge_count, 1);
    assert_eq!(loaded.edges.len(), 1);

    // Verify content
    let node1 = loaded.nodes.iter().find(|n| n.id == 1).unwrap();
    assert_eq!(node1.version_id, 101);

    assert!(!loaded.nodes.iter().any(|n| n.id == 2));

    let node3 = loaded.nodes.iter().find(|n| n.id == 3).unwrap();
    assert_eq!(node3.version_id, 100);

    let node4 = loaded.nodes.iter().find(|n| n.id == 4).unwrap();
    assert_eq!(node4.id, 4);

    let edge2 = loaded.edges.iter().find(|e| e.id == 2).unwrap();
    assert_eq!(edge2.source_id, 1);
    assert_eq!(edge2.target_id, 3);

    assert!(!loaded.edges.iter().any(|e| e.id == 1));
}

#[test]
fn test_delta_empty() {
    let dir = tempdir().unwrap();
    let base_path = dir.path().join("base.idx");
    let delta_path = dir.path().join("delta.idx");

    let mut base_data = new_graph_index_data();
    base_data.nodes.push(create_test_node(1, 1, 100));
    base_data.node_count = 1;
    save_graph_index(&base_data, &base_path).unwrap();

    // Modified is identical to base
    let modified_data = base_data.clone();

    save_graph_index_delta(&base_data, &modified_data, &delta_path, 3).unwrap();
    let loaded = load_graph_index_with_delta(&base_path, &delta_path, None).unwrap();

    assert_eq!(loaded.nodes.len(), 1);
    assert_eq!(loaded.nodes[0], base_data.nodes[0]);
}

#[test]
fn test_delta_uncompressed_loads_correctly() {
    // Regression test: ensures the zstd detection condition correctly requires
    // BOTH length >= 4 AND magic bytes match. Without the && short-circuit,
    // uncompressed data would be incorrectly fed to the zstd decompressor.
    let dir = tempdir().unwrap();
    let base_path = dir.path().join("base.idx");
    let delta_path = dir.path().join("delta.idx");

    // Create and save base
    let mut base_data = new_graph_index_data();
    base_data.nodes.push(create_test_node(1, 1, 100));
    base_data.node_count = 1;
    save_graph_index(&base_data, &base_path).unwrap();

    // Build an uncompressed delta file manually (no zstd wrapper)
    let delta = GraphIndexDelta {
        magic: DELTA_MAGIC,
        version: MANIFEST_VERSION,
        added_nodes: vec![create_test_node(2, 2, 101)],
        modified_nodes: vec![],
        deleted_node_ids: vec![],
        added_edges: vec![],
        modified_edges: vec![],
        deleted_edge_ids: vec![],
        new_node_count: 2,
        new_edge_count: 0,
        texts: vec![],
    };

    let encoded = bitcode::encode(&delta);

    // CRC32 of uncompressed data
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&encoded);
    let checksum = hasher.finalize();

    // Write raw encoded data + checksum (no zstd compression)
    let mut file_data = encoded;
    file_data.extend_from_slice(&checksum.to_le_bytes());
    std::fs::write(&delta_path, &file_data).unwrap();

    // Load must succeed — the loader should detect no zstd magic and skip decompression
    let loaded = load_graph_index_with_delta(&base_path, &delta_path, None).unwrap();

    assert_eq!(loaded.node_count, 2);
    assert_eq!(loaded.nodes.len(), 2);
    assert!(loaded.nodes.iter().any(|n| n.id == 1));
    assert!(loaded.nodes.iter().any(|n| n.id == 2));
}

#[test]
fn test_load_mmap_valid() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");

    let mut data = new_graph_index_data();
    data.nodes.push(create_test_node(1, 1, 100));
    data.node_count = 1;

    save_graph_index(&data, &path).unwrap();

    let loaded = load_graph_index_mmap(&path).unwrap();
    assert_eq!(loaded.nodes.len(), 1);
    assert_eq!(loaded.nodes[0].id, 1);
}

#[test]
fn test_load_mmap_corrupted() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");

    // Create valid file then corrupt it
    let mut data = new_graph_index_data();
    data.nodes.push(create_test_node(1, 1, 100));
    save_graph_index(&data, &path).unwrap();

    let mut bytes = std::fs::read(&path).unwrap();
    // Flip bits in the middle of data (before CRC)
    if bytes.len() > 20 {
        bytes[10] ^= 0xFF;
    }
    std::fs::write(&path, &bytes).unwrap();

    let result = load_graph_index_mmap(&path);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("CRC mismatch") || err.to_string().contains("corrupted"));
}

#[test]
fn test_load_mmap_truncated() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");

    std::fs::write(&path, b"short").unwrap();

    let result = load_graph_index_mmap(&path);
    assert!(result.is_err());
}

#[test]
fn test_load_mmap_empty() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");

    std::fs::write(&path, b"").unwrap();

    let result = load_graph_index_mmap(&path);
    assert!(result.is_err());
}

/// A graph with one node per `(id, text)`.
fn graph_of_texts(nodes: &[(u64, &str)]) -> GraphIndexData {
    let mut texts = TextTable::default();
    let mut data = new_graph_index_data();
    for (id, text) in nodes {
        let properties = PropertyMapBuilder::new()
            .insert("delta_text", *text)
            .build();
        let mut node = create_test_node(*id, 1, *id);
        node.properties = persist_property_map_in(&properties, &mut texts).unwrap();
        data.nodes.push(node);
    }
    data.node_count = nodes.len() as u64;
    data.texts = texts.into_file();
    data
}

/// The same text has other ids in the two files. The delta holds only the node
/// whose text changed, and only the text that the base lacks.
#[test]
fn a_delta_compares_texts_and_not_their_ids() {
    let dir = tempdir().unwrap();
    let (base_path, delta_path) = (dir.path().join("base.idx"), dir.path().join("delta.idx"));
    let base = graph_of_texts(&[(1, "one"), (2, "two"), (3, "three")]);
    let modified = graph_of_texts(&[(3, "three"), (2, "changed"), (1, "one"), (4, "two")]);
    save_graph_index(&base, &base_path).unwrap();
    save_graph_index_delta(&base, &modified, &delta_path, 3).unwrap();

    let bytes = std::fs::read(&delta_path).unwrap();
    let bytes = zstd::decode_all(&bytes[..bytes.len() - 4]).unwrap();
    let delta: GraphIndexDelta = bitcode::decode(&bytes).unwrap();
    assert_eq!(delta.modified_nodes.len(), 1);
    assert_eq!(delta.texts, [Arc::from("changed")]);

    let loaded = load_graph_index_with_delta(&base_path, &delta_path, None).unwrap();
    let mut found: Vec<_> = loaded
        .nodes
        .iter()
        .map(|node| {
            let properties = restore_property_map_from(&node.properties, &loaded.texts).unwrap();
            let text = properties.get("delta_text").and_then(|v| v.as_str());
            (node.id, text.map(ToString::to_string).unwrap())
        })
        .collect();
    found.sort();
    let expected = [(1, "one"), (2, "changed"), (3, "three"), (4, "two")];
    assert_eq!(found, expected.map(|(id, text)| (id, text.to_string())));
}

/// Files of version 4 have no text table.
#[test]
fn files_without_a_text_table_load() {
    let dir = tempdir().unwrap();
    let (base_path, delta_path) = (dir.path().join("base.idx"), dir.path().join("delta.idx"));
    let mut base = new_graph_index_data();
    base.nodes.push(create_test_node(1, 1, 100));
    save_backup_graph_with_keyring(&base.clone().into(), &base_path, None).unwrap();
    let delta = GraphIndexDeltaV4 {
        magic: DELTA_MAGIC,
        version: legacy_v4::VERSION,
        added_nodes: vec![create_test_node(2, 2, 101)],
        modified_nodes: vec![],
        deleted_node_ids: vec![],
        added_edges: vec![],
        modified_edges: vec![],
        deleted_edge_ids: vec![],
        new_node_count: 2,
        new_edge_count: 0,
    };
    let mut file = bitcode::encode(&delta);
    let checksum = crc32fast::hash(&file);
    file.extend_from_slice(&checksum.to_le_bytes());
    std::fs::write(&delta_path, file).unwrap();

    let loaded = load_graph_index(&base_path).unwrap();
    assert_eq!(loaded.version, MANIFEST_VERSION);
    assert_eq!(loaded.nodes, base.nodes);
    let loaded = load_graph_index_with_delta(&base_path, &delta_path, None).unwrap();
    assert_eq!(loaded.nodes.len(), 2);
}

/// A file of a newer build is refused with its version.
#[test]
fn a_graph_file_of_a_newer_version_is_unsupported() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");
    let mut data = new_graph_index_data();
    data.version = MANIFEST_VERSION + 1;
    save_graph_index(&data, &path).unwrap();
    let error = load_graph_index(&path).unwrap_err();
    assert!(
        matches!(error, IndexPersistenceError::UnsupportedVersion { .. }),
        "{error}"
    );
}
