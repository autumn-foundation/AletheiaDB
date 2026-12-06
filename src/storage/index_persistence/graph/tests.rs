use super::*;
use crate::storage::index_persistence::formats::PersistedNode;
use tempfile::tempdir;

#[test]
fn test_property_value_round_trip() {
    // Test various property types
    let values = vec![
        PropertyValue::Null,
        PropertyValue::Bool(true),
        PropertyValue::Int(42),
        PropertyValue::Float(2.71), // e approximation, not PI
        PropertyValue::String(Arc::from("test")),
        PropertyValue::Bytes(Arc::from(vec![1u8, 2, 3].as_slice())),
        PropertyValue::Vector(Arc::from(vec![1.0f32, 2.0, 3.0].as_slice())),
    ];

    for value in values {
        let persisted = persist_property_value(&value).unwrap();
        let restored = restore_property_value(&persisted).unwrap();

        // Compare string representation for simplicity
        assert_eq!(format!("{:?}", value), format!("{:?}", restored));
    }
}

#[test]
fn test_graph_index_round_trip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");

    let mut data = new_graph_index_data();
    data.node_count = 2;
    data.nodes.push(PersistedNode {
        id: 1,
        label_idx: GLOBAL_INTERNER.intern("Person").unwrap().as_u32(),
        version_id: 1,
        properties: PersistedPropertyMap { entries: vec![] },
    });
    data.nodes.push(PersistedNode {
        id: 2,
        label_idx: GLOBAL_INTERNER.intern("Document").unwrap().as_u32(),
        version_id: 2,
        properties: PersistedPropertyMap { entries: vec![] },
    });

    save_graph_index(&data, &path).unwrap();
    let loaded = load_graph_index(&path).unwrap();

    assert_eq!(loaded.node_count, 2);
    assert_eq!(loaded.nodes.len(), 2);
}

// ── Encryption-at-rest tests (Issue #481) ────────────────────────

fn enc_test_cipher() -> Arc<dyn Cipher> {
    use crate::encryption::Aes256GcmCipher;
    use zeroize::Zeroizing;
    let mut key = Zeroizing::new([0u8; 32]);
    key[0] = 0x5A;
    key[7] = 0xE1;
    Arc::new(Aes256GcmCipher::new(&key))
}

fn sample_graph() -> GraphIndexData {
    let mut data = new_graph_index_data();
    data.node_count = 1;
    data.nodes.push(PersistedNode {
        id: 7,
        label_idx: GLOBAL_INTERNER.intern("Person").unwrap().as_u32(),
        version_id: 3,
        properties: PersistedPropertyMap { entries: vec![] },
    });
    data
}

#[test]
fn test_graph_index_encrypted_round_trip_plain() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");
    let cipher = enc_test_cipher();
    let data = sample_graph();

    save_graph_index_with_cipher(&data, &path, Some(&cipher)).unwrap();

    // On-disk file carries the encrypted-index header.
    let raw = fs::read(&path).unwrap();
    assert!(super::super::common::is_encrypted_index(&raw));

    let loaded = load_graph_index_with_cipher(&path, Some(&cipher)).unwrap();
    assert_eq!(loaded.nodes.len(), 1);
    assert_eq!(loaded.nodes[0].id, 7);

    // Without a cipher, loading fails closed (never reads ciphertext as data).
    assert!(load_graph_index_with_cipher(&path, None).is_err());
}

#[test]
fn test_graph_index_encrypted_round_trip_zstd() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");
    let cipher = enc_test_cipher();
    let data = sample_graph();

    save_graph_index_compressed_with_cipher(&data, &path, 3, Some(&cipher)).unwrap();
    assert!(super::super::common::is_encrypted_index(
        &fs::read(&path).unwrap()
    ));

    let loaded = load_graph_index_with_cipher(&path, Some(&cipher)).unwrap();
    assert_eq!(loaded.nodes.len(), 1);
    assert_eq!(loaded.nodes[0].id, 7);
}

#[test]
fn test_graph_index_mmap_falls_back_to_buffered_decrypt() {
    // use_mmap + encryption: the mmap loader must NOT map ciphertext; it
    // falls back to buffered decrypt and returns correct data.
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");
    let cipher = enc_test_cipher();
    let data = sample_graph();

    save_graph_index_with_cipher(&data, &path, Some(&cipher)).unwrap();

    let loaded = load_graph_index_mmap_with_cipher(&path, Some(&cipher)).unwrap();
    assert_eq!(loaded.nodes.len(), 1);
    assert_eq!(loaded.nodes[0].id, 7);
}

#[test]
fn test_graph_index_mmap_plaintext_still_works_with_cipher_present() {
    // A legacy plaintext file loads through the mmap+cipher path (upgrade).
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");
    let cipher = enc_test_cipher();
    let data = sample_graph();

    save_graph_index(&data, &path).unwrap(); // plaintext
    let loaded = load_graph_index_mmap_with_cipher(&path, Some(&cipher)).unwrap();
    assert_eq!(loaded.nodes[0].id, 7);
}

#[test]
fn test_graph_index_legacy_plaintext_loads_with_cipher() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");
    let cipher = enc_test_cipher();
    let data = sample_graph();

    save_graph_index(&data, &path).unwrap(); // plaintext, no header
    let loaded = load_graph_index_with_cipher(&path, Some(&cipher)).unwrap();
    assert_eq!(loaded.nodes[0].id, 7);
}

#[test]
fn test_graph_index_encrypted_wrong_key_fails() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");
    let cipher = enc_test_cipher();
    let data = sample_graph();

    save_graph_index_with_cipher(&data, &path, Some(&cipher)).unwrap();

    let wrong = {
        use crate::encryption::Aes256GcmCipher;
        use zeroize::Zeroizing;
        let mut key = Zeroizing::new([0u8; 32]);
        key[0] = 0x11;
        Arc::new(Aes256GcmCipher::new(&key)) as Arc<dyn Cipher>
    };
    assert!(load_graph_index_with_cipher(&path, Some(&wrong)).is_err());
}

#[test]
fn test_graph_index_mmap_encrypted_fails_closed_without_cipher() {
    // The mmap load path must also fail closed for an encrypted file when
    // no cipher is supplied: it detects the header, routes to the buffered
    // decrypt, and errors rather than mapping ciphertext as a live struct.
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");
    let cipher = enc_test_cipher();
    let data = sample_graph();

    save_graph_index_with_cipher(&data, &path, Some(&cipher)).unwrap();

    assert!(load_graph_index_mmap_with_cipher(&path, None).is_err());
}

#[test]
fn test_graph_index_zstd_encrypted_tampered_fails() {
    // A tampered byte inside an encrypted+compressed graph file must fail
    // authentication on decrypt (Corrupted), never surface a half-decoded
    // or wrong graph.
    let dir = tempdir().unwrap();
    let path = dir.path().join("graph.idx");
    let cipher = enc_test_cipher();
    let data = sample_graph();

    save_graph_index_compressed_with_cipher(&data, &path, 3, Some(&cipher)).unwrap();

    let mut raw = fs::read(&path).unwrap();
    let mid = raw.len() / 2;
    raw[mid] ^= 0xFF;
    fs::write(&path, &raw).unwrap();

    match load_graph_index_with_cipher(&path, Some(&cipher)) {
        Err(IndexPersistenceError::Corrupted { .. }) => {}
        other => {
            panic!("expected Corrupted error for tampered encrypted zstd graph, got {other:?}")
        }
    }
}

#[test]
fn test_array_property_errors() {
    // Test that Array properties properly error instead of silently losing data
    let array_value = PropertyValue::Array(Arc::from(vec![
        PropertyValue::Int(1),
        PropertyValue::Int(2),
        PropertyValue::Int(3),
    ]));

    let result = persist_property_value(&array_value);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Array properties are not yet supported")
    );
}

#[test]
fn test_missing_string_interned_id_errors() {
    // Test that missing interned string IDs properly error
    let persisted = PersistedPropertyValue::String(999999); // Non-existent ID

    let result = restore_property_value(&persisted);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Failed to resolve interned string")
    );
}

#[test]
fn test_vector_size_limit_dos_protection() {
    // Test that vectors exceeding MAX_VECTOR_DIMENSIONS are rejected
    let oversized_vector = vec![0.0f32; super::super::MAX_VECTOR_DIMENSIONS + 1];
    let persisted = PersistedPropertyValue::Vector(oversized_vector);

    let result = restore_property_value(&persisted);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("Size limit exceeded"));
    assert!(err.to_string().contains("Vector dimension"));
}

#[test]
fn test_vector_at_size_limit_allowed() {
    // Test that vectors exactly at MAX_VECTOR_DIMENSIONS are allowed
    let max_vector = vec![1.0f32; super::super::MAX_VECTOR_DIMENSIONS];
    let persisted = PersistedPropertyValue::Vector(max_vector);

    let result = restore_property_value(&persisted);
    assert!(result.is_ok());
    if let PropertyValue::Vector(ref v) = result.unwrap() {
        assert_eq!(v.len(), super::super::MAX_VECTOR_DIMENSIONS);
    } else {
        panic!("Expected vector property");
    }
}
