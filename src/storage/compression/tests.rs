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
        e => panic!("Expected CapacityExceeded, got: {e:?}"),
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

/// The content size in the header of `frame`, if the header states one.
fn stated_size(frame: &[u8]) -> Option<u64> {
    zstd::zstd_safe::get_frame_content_size(frame).expect("a zstd frame")
}

fn plain_zstd(compression: CompressionAlgorithm) -> ColdStorageConfig {
    ColdStorageConfig {
        compression,
        enable_checksums: false,
        ..Default::default()
    }
}

/// `decompress` uses the size to skip the 2 MB window of the streaming decoder.
#[test]
fn a_compressed_record_states_its_content_size() {
    for algorithm in [CompressionAlgorithm::Zstd, CompressionAlgorithm::Fast] {
        for len in [0usize, 1, 300, 70_000] {
            let data = vec![7u8; len];
            let frame = compress(&data, &plain_zstd(algorithm)).unwrap();
            assert_eq!(stated_size(&frame), Some(len as u64), "{algorithm:?}");
        }
    }
}

#[test]
fn records_of_older_builds_and_new_records_read_the_same_in_any_order() {
    let config = plain_zstd(CompressionAlgorithm::Zstd);
    for len in [0usize, 1, 300, 5_000, 300_000, 40] {
        let data: Vec<u8> = (0..len).map(|i| (i * i % 251) as u8).collect();
        let old = zstd::encode_all(data.as_slice(), 3).unwrap();
        // The streaming encoder of older builds leaves out a size that is not 0.
        assert_eq!(stated_size(&old), (len == 0).then_some(0));
        let new = compress(&data, &config).unwrap();

        assert_eq!(decompress(&old, &config).unwrap(), data);
        assert_eq!(decompress(&new, &config).unwrap(), data);
        // An older build reads new records with the streaming decoder.
        assert_eq!(zstd::decode_all(new.as_slice()).unwrap(), data);
    }
}

/// Each thread keeps its zstd contexts, so a bad record must not affect the
/// next one, and the level must follow the configuration.
#[test]
fn a_kept_context_gives_the_same_bytes_as_a_new_one() {
    let data: Vec<u8> = (0..20_000u32).flat_map(|i| (i / 7).to_le_bytes()).collect();
    for algorithm in [
        CompressionAlgorithm::Zstd,
        CompressionAlgorithm::Fast,
        CompressionAlgorithm::Zstd,
    ] {
        let config = plain_zstd(algorithm);
        let kept = compress(&data, &config).unwrap();
        let level = algorithm.zstd_level().unwrap();
        assert_eq!(kept, zstd::bulk::compress(&data, level).unwrap());

        let mut cut = kept.clone();
        cut.truncate(kept.len() / 2);
        assert!(decompress(&cut, &config).is_err());
        assert!(decompress(b"not a zstd frame", &config).is_err());
        assert_eq!(decompress(&kept, &config).unwrap(), data);
    }
}

/// The start of a frame whose header states `size`.
fn header_with_size(size: u64) -> Vec<u8> {
    // Magic, a descriptor for an 8-byte content size, the window, the size.
    let mut frame = vec![0x28, 0xB5, 0x2F, 0xFD, 0xC0, 0x00];
    frame.extend_from_slice(&size.to_le_bytes());
    frame
}

/// A frame header can state any size. A false one must not decide an allocation.
#[test]
fn only_a_stated_and_plausible_size_is_trusted() {
    let limit = 64 * 1024 * 1024;
    let trusted = |size| trusted_content_size(&header_with_size(size));
    assert_eq!(trusted(300), Some(300));
    assert_eq!(trusted(limit), Some(limit as usize));
    assert_eq!(trusted(limit + 1), None);
    assert_eq!(trusted(1 << 60), None);
    assert_eq!(trusted_content_size(b"not a zstd frame"), None);
    let old = zstd::encode_all(&[7u8; 300][..], 3).unwrap();
    assert_eq!(trusted_content_size(&old), None);
}

#[test]
fn a_false_content_size_is_an_error() {
    let config = plain_zstd(CompressionAlgorithm::Zstd);
    // One empty last block follows the header.
    let mut huge = header_with_size(1 << 60);
    huge.extend_from_slice(&[0x01, 0x00, 0x00]);
    assert!(decompress(&huge, &config).is_err());

    let mut small = compress(&[7u8; 200], &config).unwrap();
    assert_eq!(stated_size(&small), Some(200));
    // One byte of size follows the magic and the descriptor.
    small[5] = 100;
    assert_eq!(stated_size(&small), Some(100));
    assert!(decompress(&small, &config).is_err());
}
