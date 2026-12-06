use super::*;
use crate::storage::index_persistence::formats::{PersistedSnapshotType, VectorMapping};
use tempfile::tempdir;

#[test]
fn test_vector_meta_round_trip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("meta.idx");

    let config = PersistedHnswConfig {
        m: 16,
        ef_construction: 128,
        ef_search: 64,
    };
    let meta = new_vector_meta("embedding", 384, 0, config);

    save_vector_meta(&meta, &path).unwrap();
    let loaded = load_vector_meta(&path).unwrap();

    assert_eq!(loaded.property_name, "embedding");
    assert_eq!(loaded.dimensions, 384);
    assert_eq!(loaded.hnsw_config.m, 16);
}

#[test]
fn test_vector_mappings_round_trip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("mappings.idx");

    let mut mappings = new_vector_mappings();
    mappings.count = 3;
    mappings.mappings.push(VectorMapping {
        node_id: 1,
        usearch_key: 100,
    });
    mappings.mappings.push(VectorMapping {
        node_id: 2,
        usearch_key: 101,
    });
    mappings.mappings.push(VectorMapping {
        node_id: 3,
        usearch_key: 102,
    });
    mappings.deleted_ids.push(99);

    save_vector_mappings(&mappings, &path).unwrap();
    let loaded = load_vector_mappings(&path).unwrap();

    assert_eq!(loaded.count, 3);
    assert_eq!(loaded.mappings.len(), 3);
    assert_eq!(loaded.deleted_ids, vec![99]);
}

// ── Encryption-at-rest tests (Issue #481) ────────────────────────

fn enc_test_cipher() -> Arc<dyn Cipher> {
    use crate::encryption::Aes256GcmCipher;
    use zeroize::Zeroizing;
    let mut key = Zeroizing::new([0u8; 32]);
    key[3] = 0x9C;
    Arc::new(Aes256GcmCipher::new(&key))
}

#[test]
fn test_vector_meta_encrypted_round_trip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("meta.idx");
    let cipher = enc_test_cipher();

    let config = PersistedHnswConfig {
        m: 16,
        ef_construction: 128,
        ef_search: 64,
    };
    let meta = new_vector_meta("embedding", 384, 0, config);

    save_vector_meta_with_cipher(&meta, &path, Some(&cipher)).unwrap();
    assert!(super::super::common::is_encrypted_index(
        &std::fs::read(&path).unwrap()
    ));

    let loaded = load_vector_meta_with_cipher(&path, Some(&cipher)).unwrap();
    assert_eq!(loaded.property_name, "embedding");
    assert_eq!(loaded.dimensions, 384);

    // Fails closed without a cipher; legacy plaintext still loads with one.
    assert!(load_vector_meta_with_cipher(&path, None).is_err());
    save_vector_meta(&meta, &path).unwrap();
    assert_eq!(
        load_vector_meta_with_cipher(&path, Some(&cipher))
            .unwrap()
            .dimensions,
        384
    );
}

#[test]
fn test_vector_mappings_encrypted_round_trip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("mappings.idx");
    let cipher = enc_test_cipher();

    let mut mappings = new_vector_mappings();
    mappings.count = 1;
    mappings.mappings.push(VectorMapping {
        node_id: 5,
        usearch_key: 500,
    });

    save_vector_mappings_with_cipher(&mappings, &path, Some(&cipher)).unwrap();
    assert!(super::super::common::is_encrypted_index(
        &std::fs::read(&path).unwrap()
    ));

    let loaded = load_vector_mappings_with_cipher(&path, Some(&cipher)).unwrap();
    assert_eq!(loaded.count, 1);
    assert_eq!(loaded.mappings[0].usearch_key, 500);
}

#[test]
fn test_snapshot_meta_round_trip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("snapshot.meta");

    let meta = VectorSnapshotMeta {
        snapshot_id: 42,
        snapshot_type: PersistedSnapshotType::Full,
        timestamp: 1234567890,
        vector_count: 1000,
        config: PersistedHnswConfig {
            m: 16,
            ef_construction: 128,
            ef_search: 64,
        },
        base_snapshot_id: None,
    };

    save_snapshot_meta(&meta, &path).unwrap();
    let loaded = load_snapshot_meta(&path).unwrap();

    assert_eq!(loaded.snapshot_id, 42);
    assert_eq!(loaded.vector_count, 1000);
    assert!(matches!(loaded.snapshot_type, PersistedSnapshotType::Full));
}

/// `true` if any plaintext native-usearch temp file was leaked into `dir`.
fn any_aeix_temp_present(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().flatten().any(|e| {
        e.file_name()
            .to_string_lossy()
            .starts_with(".aeix-usearch-tmp")
    })
}

#[test]
fn remove_temp_file_deletes_a_file_and_accepts_a_missing_one() {
    let dir = tempdir().unwrap();
    let file = dir.path().join(".aeix-usearch-tmp-1.usearch");
    std::fs::write(&file, b"plaintext").unwrap();
    super::remove_temp_file(&file);
    assert!(!file.exists());
    // Already gone: returns at once.
    super::remove_temp_file(&file);
}

/// Runs `remove_with_retry` with 4 attempts over scripted results and
/// returns (outcome, remove calls, sleeps in ms).
fn run_retry(results: Vec<std::io::Result<()>>) -> (super::TempRemoval, usize, Vec<u128>) {
    run_retry_with(4, results)
}

/// [`run_retry`] with a chosen number of attempts.
fn run_retry_with(
    attempts: u32,
    mut results: Vec<std::io::Result<()>>,
) -> (super::TempRemoval, usize, Vec<u128>) {
    results.reverse();
    let mut calls = 0;
    let mut sleeps = Vec::new();
    let outcome = super::remove_with_retry(
        attempts,
        || {
            calls += 1;
            results.pop().unwrap_or(Ok(()))
        },
        |d| sleeps.push(d.as_millis()),
    );
    (outcome, calls, sleeps)
}

fn busy() -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
}

#[test]
fn remove_with_retry_retries_a_busy_file_until_it_is_removed() {
    let (outcome, calls, sleeps) = run_retry(vec![busy(), busy(), Ok(())]);
    assert!(
        matches!(outcome, super::TempRemoval::Removed),
        "{outcome:?}"
    );
    assert_eq!(calls, 3);
    assert_eq!(sleeps, vec![10, 20]);
}

#[test]
fn remove_with_retry_stops_at_once_on_not_found() {
    let (outcome, calls, sleeps) = run_retry(vec![Err(std::io::Error::from(
        std::io::ErrorKind::NotFound,
    ))]);
    assert!(
        matches!(outcome, super::TempRemoval::Missing),
        "{outcome:?}"
    );
    assert_eq!(calls, 1);
    assert!(sleeps.is_empty());
}

#[test]
fn remove_with_retry_gives_up_after_every_attempt_fails() {
    let (outcome, calls, sleeps) = run_retry(vec![busy(), busy(), busy(), busy()]);
    match outcome {
        super::TempRemoval::GaveUp(e) => {
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        }
        other => panic!("expected GaveUp, got {other:?}"),
    }
    assert_eq!(calls, 4);
    // No sleep after the last attempt.
    assert_eq!(sleeps, vec![10, 20, 30]);
}

#[test]
fn remove_with_retry_makes_one_attempt_when_given_zero() {
    let (outcome, calls, sleeps) = run_retry_with(0, vec![busy(), Ok(())]);
    assert!(
        matches!(outcome, super::TempRemoval::GaveUp(_)),
        "{outcome:?}"
    );
    assert_eq!(calls, 1);
    assert!(sleeps.is_empty());
}

#[test]
fn remove_temp_file_gives_up_without_panicking() {
    // `remove_file` on a directory fails with an error other than
    // NotFound on every platform; the guard warns and leaves it.
    let dir = tempdir().unwrap();
    let not_a_file = dir.path().join("subdir");
    std::fs::create_dir(&not_a_file).unwrap();
    super::remove_temp_file(&not_a_file);
    assert!(not_a_file.is_dir());
}

#[test]
fn test_native_usearch_encrypted_round_trip_and_fail_closed() {
    use crate::core::id::NodeId;
    use crate::index::vector::{DistanceMetric, HnswConfig, HnswIndex, VectorIndex};

    let dir = tempdir().unwrap();
    let path = dir.path().join("current.usearch");
    let cipher = enc_test_cipher();

    let config = HnswConfig::new(4, DistanceMetric::Cosine);
    let index = HnswIndex::new(config.clone()).unwrap();
    index
        .add(NodeId::new(1).unwrap(), &[1.0, 0.0, 0.0, 0.0])
        .unwrap();
    index
        .add(NodeId::new(2).unwrap(), &[0.0, 1.0, 0.0, 0.0])
        .unwrap();

    let ring = super::super::common::IndexKeyring::single(cipher.clone());
    save_hnsw_index_with_keyring(&index, &path, Some(&ring)).unwrap();

    // Both the native index file and its mappings sidecar are encrypted at
    // rest (carry the AEIX header).
    assert!(
        native_file_is_encrypted(&path),
        "native index not encrypted on disk"
    );
    let sidecar = path.with_extension("usearch.mappings");
    assert!(
        native_file_is_encrypted(&sidecar),
        "mappings sidecar not encrypted on disk"
    );
    // No decrypted-plaintext temp files leaked after save.
    assert!(
        !any_aeix_temp_present(dir.path()),
        "plaintext temp file leaked after save"
    );

    // Correct key => decrypts to a temp file, loads, and the vectors survive.
    let loaded = load_hnsw_index_with_keyring(&path, config.clone(), Some(&ring)).unwrap();
    assert_eq!(loaded.len(), 2);
    assert!(
        !any_aeix_temp_present(dir.path()),
        "plaintext temp file leaked after load"
    );

    // Fails closed: encrypted on disk but no cipher supplied. The error
    // message names the missing key and leaks no plaintext / no temp file.
    let err = load_hnsw_index_with_keyring(&path, config.clone(), None).unwrap_err();
    assert!(
        format!("{err}").contains("no encryption key"),
        "expected fail-closed missing-key error, got: {err}"
    );
    assert!(
        !any_aeix_temp_present(dir.path()),
        "temp leaked on fail-closed load"
    );

    // Wrong key => authentication failure, never the original data, and the
    // decrypted-plaintext temp files are cleaned up on the error path.
    let wrong = {
        use crate::encryption::Aes256GcmCipher;
        use zeroize::Zeroizing;
        let mut k = Zeroizing::new([0u8; 32]);
        k[7] = 0x5A;
        Arc::new(Aes256GcmCipher::new(&k)) as Arc<dyn Cipher>
    };
    let wrong_ring = super::super::common::IndexKeyring::single(wrong);
    assert!(load_hnsw_index_with_keyring(&path, config, Some(&wrong_ring)).is_err());
    assert!(
        !any_aeix_temp_present(dir.path()),
        "temp leaked on wrong-key load"
    );
}
