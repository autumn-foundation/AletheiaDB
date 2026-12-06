use super::*;
use crate::storage::redb_cold_storage::CompressionAlgorithm;

#[test]
fn test_compress_decompress_zstd() {
    let config = ColdStorageConfig {
        compression: CompressionAlgorithm::Zstd,
        enable_checksums: true,
        ..Default::default()
    };

    // Use longer, repetitive data for effective compression
    let data = b"Hello, world! This is test data. Hello, world! This is test data. Hello, world! This is test data.";
    let compressed = compress(data, &config).unwrap();
    let decompressed = decompress(&compressed, &config).unwrap();

    assert_eq!(data, decompressed.as_slice());
    // With repetitive data, compression should provide benefit
    assert!(compressed.len() < data.len());
}

#[test]
fn test_compress_decompress_none() {
    let config = ColdStorageConfig {
        compression: CompressionAlgorithm::None,
        enable_checksums: false,
        ..Default::default()
    };

    let data = b"Hello, world!";
    let compressed = compress(data, &config).unwrap();
    let decompressed = decompress(&compressed, &config).unwrap();

    assert_eq!(data, decompressed.as_slice());
    assert_eq!(data.len(), compressed.len()); // No compression or checksum
}

#[test]
fn test_checksum_verification() {
    let config = ColdStorageConfig {
        compression: CompressionAlgorithm::None,
        enable_checksums: true,
        ..Default::default()
    };

    let data = b"Test data";
    let mut compressed = compress(data, &config).unwrap();

    // Corrupt the data
    compressed[5] ^= 0xFF;

    // Should fail checksum
    let result = decompress(&compressed, &config);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Checksum mismatch")
    );
}

#[test]
fn test_decompress_with_limit_success() {
    let data = [42u8; 100];
    let compressed = zstd::encode_all(&data[..], 1).unwrap();

    let decompressed = decompress_with_limit(&compressed, 200).unwrap();
    assert_eq!(decompressed.len(), 100);
    assert_eq!(decompressed, data);
}

#[test]
fn test_decompress_with_limit_exact_boundary() {
    let data = [42u8; 100];
    let compressed = zstd::encode_all(&data[..], 1).unwrap();

    // Exactly at the limit should succeed
    let decompressed = decompress_with_limit(&compressed, 100).unwrap();
    assert_eq!(decompressed.len(), 100);
}

#[test]
fn test_decompress_with_limit_exceeded() {
    let data = [0u8; 200];
    let compressed = zstd::encode_all(&data[..], 1).unwrap();

    let result = decompress_with_limit(&compressed, 100);
    assert!(result.is_err());
    match result.unwrap_err() {
        crate::core::error::Error::Storage(StorageError::CapacityExceeded {
            resource,
            limit,
            ..
        }) => {
            assert_eq!(resource, "decompressed_size");
            assert_eq!(limit, 100);
        }
        e => panic!("Expected CapacityExceeded, got: {:?}", e),
    }
}

#[test]
fn test_decompress_with_limit_zstd_bomb() {
    // Simulate a zip bomb: 10MB of zeros compresses to very few bytes
    let data = vec![0u8; 10 * 1024 * 1024];
    let compressed = zstd::encode_all(&data[..], 1).unwrap();

    // The compressed payload should be tiny
    assert!(compressed.len() < 1000, "Bomb should compress well");

    // But decompression with a 1MB limit should fail fast
    let result = decompress_with_limit(&compressed, 1024 * 1024);
    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        crate::core::error::Error::Storage(StorageError::CapacityExceeded { .. })
    ));
}
