use super::*;
use std::io::Write;
use tempfile::tempdir;
use zstd::stream::write::Encoder;

/// Create a compressed zstd bomb: `uncompressed_mb` MB of zeros,
/// wrapped with a fake CRC32 trailer to look like our file format.
fn create_zstd_bomb(uncompressed_mb: usize) -> Vec<u8> {
    let mut compressed = Vec::new();
    {
        let mut encoder = Encoder::new(&mut compressed, 1).unwrap();
        let chunk = vec![0u8; 1024 * 1024]; // 1MB chunk
        for _ in 0..uncompressed_mb {
            encoder.write_all(&chunk).unwrap();
        }
        encoder.finish().unwrap();
    }
    // Append fake CRC32 (4 bytes) — the loader splits on trailing 4 bytes
    compressed.extend_from_slice(&[0, 0, 0, 0]);
    compressed
}

#[test]
fn test_zstd_bomb_blocked_by_load_graph_index() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("bomb.idx");

    // 200MB bomb, test limit is 100MB
    let bomb = create_zstd_bomb(200);
    // Bomb should be small on disk (zeros compress extremely well)
    assert!(bomb.len() < 500_000, "Bomb compressed size: {}", bomb.len());

    std::fs::write(&path, &bomb).unwrap();

    let result = load_graph_index(&path);
    assert!(
        matches!(result, Err(IndexPersistenceError::SizeLimitExceeded { .. })),
        "Expected SizeLimitExceeded, got: {:?}",
        result,
    );
}

#[test]
fn test_zstd_bomb_blocked_by_load_graph_index_mmap() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("bomb_mmap.idx");

    let bomb = create_zstd_bomb(200);
    std::fs::write(&path, &bomb).unwrap();

    let result = load_graph_index_mmap(&path);
    assert!(
        matches!(result, Err(IndexPersistenceError::SizeLimitExceeded { .. })),
        "Expected SizeLimitExceeded, got: {:?}",
        result,
    );
}

#[test]
fn test_zstd_bomb_blocked_by_load_graph_index_with_delta() {
    let dir = tempdir().unwrap();

    // Create a valid base index
    let base_path = dir.path().join("base.idx");
    let base_data = new_graph_index_data();
    save_graph_index(&base_data, &base_path).unwrap();

    // Create a bomb as the delta
    let delta_path = dir.path().join("bomb_delta.idx");
    let bomb = create_zstd_bomb(200);
    std::fs::write(&delta_path, &bomb).unwrap();

    let result = load_graph_index_with_delta(&base_path, &delta_path, None);
    assert!(
        matches!(result, Err(IndexPersistenceError::SizeLimitExceeded { .. })),
        "Expected SizeLimitExceeded, got: {:?}",
        result,
    );
}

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
