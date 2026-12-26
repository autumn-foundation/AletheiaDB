use super::*;
use tempfile::tempdir;

#[test]
fn test_legitimate_compressed_index_loads_fine() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("compressed.idx");

    // Create and save a legitimate compressed index
    let data = new_graph_index_data();
    save_graph_index_compressed(&data, &path, 3).unwrap();

    // Should load without error
    let loaded = load_graph_index(&path).unwrap();
    assert_eq!(loaded.node_count, 0);
}

/// The uncompressed size has no limit either. It was 100 MiB in a unit test
/// (16 GiB in production), and only the load knew it.
#[test]
fn compressed_index_that_expands_a_lot_loads() {
    use crate::storage::index_persistence::formats::PersistedNode;

    let dir = tempdir().unwrap();
    let path = dir.path().join("compressed.idx");
    // Every byte value, or the encoder itself makes it small.
    let bytes: Vec<u8> = (0..=255).cycle().take(101 * 1024 * 1024).collect();
    let mut data = new_graph_index_data();
    data.node_count = 1;
    data.nodes.push(PersistedNode {
        id: 1,
        label_idx: 0,
        version_id: 1,
        properties: PersistedPropertyMap {
            entries: vec![(0, PersistedPropertyValue::Bytes(bytes))],
        },
    });
    assert!(bitcode::encode(&data).len() > 100 * 1024 * 1024);
    save_graph_index_compressed(&data, &path, 1).unwrap();

    assert_eq!(load_graph_index(&path).unwrap().nodes.len(), 1);
    assert_eq!(load_graph_index_mmap(&path).unwrap().nodes.len(), 1);
}
