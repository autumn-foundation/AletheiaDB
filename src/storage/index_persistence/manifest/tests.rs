use super::*;
use crate::storage::index_persistence::formats::*;
use std::fs;
use tempfile::tempdir;

#[test]
fn test_manifest_round_trip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("manifest.idx");

    let mut manifest = IndexManifest::new(42);
    manifest.string_interner = Some(StringInternerManifestEntry {
        interner_file: "strings/interner.idx".to_string(),
        string_count: 100,
    });
    manifest.vector_indexes.push(VectorIndexManifestEntry {
        property_name: "embedding".to_string(),
        dimensions: 384,
        metric: 0,
        current_file: "vector/embedding/current.usearch".to_string(),
        mappings_file: "vector/embedding/current.mappings".to_string(),
        snapshot_count: 5,
        temporal_enabled: true,
    });

    save_manifest(&manifest, &path).unwrap();
    let loaded = load_manifest(&path).unwrap();

    assert_eq!(loaded.magic, MANIFEST_MAGIC);
    assert_eq!(loaded.lsn, 42);
    assert_eq!(loaded.vector_indexes.len(), 1);
    assert_eq!(loaded.vector_indexes[0].property_name, "embedding");
    assert!(loaded.string_interner.is_some());
}

#[test]
fn test_manifest_encrypted_round_trip() {
    use crate::encryption::Aes256GcmCipher;
    use zeroize::Zeroizing;

    let dir = tempdir().unwrap();
    let path = dir.path().join("manifest.idx");
    let cipher: Arc<dyn Cipher> = {
        let mut key = Zeroizing::new([0u8; 32]);
        key[4] = 0x88;
        Arc::new(Aes256GcmCipher::new(&key))
    };

    let manifest = IndexManifest::new(4242);
    save_manifest_with_cipher(&manifest, &path, Some(&cipher)).unwrap();
    assert!(super::super::common::is_encrypted_index(
        &fs::read(&path).unwrap()
    ));

    let loaded = load_manifest_with_cipher(&path, Some(&cipher)).unwrap();
    assert_eq!(loaded.lsn, 4242);
    assert_eq!(loaded.magic, MANIFEST_MAGIC);

    // Fails closed without a cipher; a legacy plaintext manifest still loads.
    assert!(load_manifest_with_cipher(&path, None).is_err());
    save_manifest(&manifest, &path).unwrap();
    assert_eq!(
        load_manifest_with_cipher(&path, Some(&cipher)).unwrap().lsn,
        4242
    );
}

#[test]
fn test_manifest_touch_updates_timestamp() {
    let mut manifest = IndexManifest::new(0);
    let original = manifest.last_modified;

    std::thread::sleep(std::time::Duration::from_millis(10));
    manifest.touch();

    assert!(manifest.last_modified >= original);
}

#[test]
fn test_manifest_crc_corruption_detected() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("manifest.idx");

    // Save a valid manifest
    let manifest = IndexManifest::new(42);
    save_manifest(&manifest, &path).unwrap();

    // Corrupt the data (change a byte in the middle)
    let mut bytes = fs::read(&path).unwrap();
    bytes[10] ^= 0xFF; // Flip all bits in one byte
    fs::write(&path, bytes).unwrap();

    // Loading should fail with corruption error
    let result = load_manifest(&path);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("Index file corrupted"));
}

#[test]
fn test_manifest_truncated_file_detected() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("manifest.idx");

    // Write a file that's too small
    fs::write(&path, b"ab").unwrap();

    let result = load_manifest(&path);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("Index file corrupted"));
}
