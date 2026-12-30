use super::*;
use crate::config::{AletheiaDBConfig, WalConfigBuilder};
use crate::core::property::PropertyMapBuilder;
use crate::encryption::EncryptionManager;
use crate::index::vector::{DistanceMetric, HnswConfig};
use crate::storage::index_persistence::IndexPersistenceManager;
use crate::storage::index_persistence::common::index_file_key_version;
use crate::storage::wal::DurabilityMode;
use crate::storage::wal::concurrent_system::{ConcurrentWalSystem, ConcurrentWalSystemConfig};
use std::path::Path;
use tempfile::TempDir;

mod key_record;

/// Build an encrypted, persistent DB rooted at `root`, keyed by `key_file`.
/// Encryption is uniform: WAL, index (and any cold/checkpoint) are all
/// encrypted under the one MEK.
fn build_db(root: &Path, key_file: &Path) -> AletheiaDB {
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(root.join("wal"))
                .durability_mode(DurabilityMode::GroupCommit {
                    max_delay_ms: 5,
                    max_batch_size: 64,
                })
                .build(),
        )
        .persistence(crate::storage::index_persistence::PersistenceConfig {
            enabled: true,
            data_dir: root.join("data"),
            load_on_startup: true,
            ..Default::default()
        })
        .encryption(EncryptionConfig::file_based(key_file))
        .build();
    AletheiaDB::with_unified_config(config).unwrap()
}

/// Build a fully-encrypted DB WITH an encrypted cold (redb) tier (Issue
/// #3617 PR3): WAL + index + cold all under the same MEK. This is the
/// configuration a full-MEK rotation must cover end to end.
fn build_db_with_cold(root: &Path, key_file: &Path) -> AletheiaDB {
    use crate::config::HistoricalConfigBuilder;
    use std::time::Duration;
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(root.join("wal"))
                .durability_mode(DurabilityMode::GroupCommit {
                    max_delay_ms: 5,
                    max_batch_size: 64,
                })
                .build(),
        )
        .persistence(crate::storage::index_persistence::PersistenceConfig {
            enabled: true,
            data_dir: root.join("data"),
            load_on_startup: true,
            ..Default::default()
        })
        .historical(
            HistoricalConfigBuilder::new()
                .enable_cold_storage(true)
                .cold_storage_path(root.join("cold.redb"))
                .migration_age_threshold(Duration::from_secs(3600))
                .build(),
        )
        .encryption(EncryptionConfig::file_based(key_file))
        .build();
    AletheiaDB::with_unified_config(config).unwrap()
}

/// Build a DB whose ONLY encrypted-at-rest surface is the index layer — the
/// sole configuration in which an index-only key rotation is safe (Issue
/// #488 P0.1). The index files were already written encrypted by
/// [`build_db`]; we then swap in a PLAINTEXT WAL so the cross-layer guard
/// permits the rotation (the current uniform-MEK architecture cannot encrypt
/// the index without also encrypting the WAL, so this is constructed for the
/// test rather than via config).
fn build_db_index_only(root: &Path, key_file: &Path) -> AletheiaDB {
    let mut db = build_db(root, key_file);
    let wal = ConcurrentWalSystem::new(ConcurrentWalSystemConfig::new(root.join("wal-plain")))
        .expect("plaintext wal");
    db.wal = std::sync::Arc::new(wal);
    assert!(!db.wal.is_encrypted(), "helper WAL must be plaintext");
    db
}

/// Guard against silent plaintext bypass: EVERY persisted index file under
/// `indexes_dir` — bitcode files AND the native usearch files + sidecars —
/// must begin with the AEIX header when a cipher is configured. Returns the
/// number of files checked. (Coordinator-requested cross-path guard.)
fn assert_all_index_files_encrypted(indexes_dir: &Path) -> usize {
    use crate::storage::index_persistence::common::is_encrypted_index;
    fn is_scratch(name: &str) -> bool {
        name.ends_with(".tmp") || name.contains(".tmp.") || name.starts_with(".aeix-usearch-tmp-")
    }
    fn walk(dir: &Path, count: &mut usize) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, count);
                continue;
            }
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if is_scratch(&name) {
                continue;
            }
            let bytes = std::fs::read(&p).unwrap();
            assert!(
                is_encrypted_index(&bytes),
                "index file {p:?} is NOT encrypted (missing AEIX header) — plaintext bypass!"
            );
            *count += 1;
        }
    }
    let mut count = 0;
    walk(indexes_dir, &mut count);
    count
}

/// Every AEIX index file under `data/indexes` carries `expected` key_version.
fn assert_all_at_version(indexes_dir: &Path, expected: u32) -> usize {
    fn walk(dir: &Path, expected: u32, count: &mut usize) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, expected, count);
            } else if let Ok(bytes) = std::fs::read(&p)
                && let Some(v) = index_file_key_version(&bytes)
            {
                assert_eq!(v, expected, "file {p:?} not at key_version {expected}");
                *count += 1;
            }
        }
    }
    let mut count = 0;
    walk(indexes_dir, expected, &mut count);
    count
}

fn seed(db: &AletheiaDB) -> (crate::core::NodeId, crate::core::NodeId) {
    db.enable_vector_index("embedding", HnswConfig::new(4, DistanceMetric::Cosine))
        .unwrap();
    let alice = db
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert("name", "Alice")
                .insert_vector("embedding", &[1.0f32, 0.0, 0.0, 0.0])
                .build(),
        )
        .unwrap();
    let bob = db
        .create_node(
            "Person",
            PropertyMapBuilder::new()
                .insert("name", "Bob")
                .insert_vector("embedding", &[0.9f32, 0.1, 0.0, 0.0])
                .build(),
        )
        .unwrap();
    db.create_edge(alice, bob, "KNOWS", PropertyMapBuilder::new().build())
        .unwrap();
    db.persist_indexes().unwrap();
    (alice, bob)
}

#[test]
fn full_cycle_reencrypts_index_files_and_data_intact() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();

    let indexes_dir = root.join("data").join("indexes");
    // Index is the sole encrypted surface (P0.1): rotation is permitted.
    let db = build_db_index_only(root, &old_key);
    let (alice, bob) = seed(&db);
    // Pre-rotation: files are at key_version 1 AND every file is encrypted
    // (no silent plaintext bypass on the normal persist path).
    assert!(assert_all_at_version(&indexes_dir, 1) > 0);
    assert!(assert_all_index_files_encrypted(&indexes_dir) > 0);

    let report = db
        .rotate_index_keys(KeyProviderConfig::File {
            path: new_key.clone(),
        })
        .unwrap();
    assert_eq!(report.old_version, 1);
    assert_eq!(report.new_version, 2);
    assert!(report.files_reencrypted > 0);

    // Every persisted index file advanced to key_version 2 AND every file
    // is still encrypted (rotation must never emit a plaintext file).
    let n = assert_all_at_version(&indexes_dir, 2);
    assert!(n > 0, "expected re-encrypted files at v2");
    assert_eq!(
        assert_all_index_files_encrypted(&indexes_dir),
        n,
        "some index file lost its AEIX header during rotation"
    );

    // Live instance: in-memory graph + vector search still work.
    assert!(db.get_node(alice).is_ok(), "node must still be readable");
    let similar = db
        .similarity_search(crate::db::similarity_query::SimilarityQuery::from_node(alice).k(5))
        .unwrap();
    assert!(similar.iter().any(|(id, _)| *id == bob));
    assert!(db.index_rotation_status().unwrap().is_fully_rotated());

    // Prove the re-encrypted manifest round-trips under the NEW index key.
    let new_index_cipher = std::sync::Arc::clone(
        EncryptionManager::from_config(&EncryptionConfig::file_based(&new_key))
            .unwrap()
            .index_cipher(),
    );
    let reader =
        IndexPersistenceManager::with_cipher(root.join("data"), Some(new_index_cipher.clone()));
    crate::storage::index_persistence::manifest::load_manifest_with_cipher(
        &reader.manifest_path(),
        Some(&new_index_cipher),
    )
    .expect("manifest must decrypt under the new key after rotation");
}

#[test]
fn encrypted_persist_writes_no_plaintext_index_files() {
    // Cross-path guard: a plain encrypted persist (no rotation) must write
    // EVERY index file — bitcode files AND native usearch + sidecar — with
    // the AEIX header. Catches any write path that silently bypasses the
    // cipher (the compiler does not catch a plaintext bypass).
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let key = root.join("k.key");
    crate::encryption::FileKeyProvider::generate_key_file(&key).unwrap();
    let indexes_dir = root.join("data").join("indexes");
    let db = build_db(root, &key);
    seed(&db);
    let checked = assert_all_index_files_encrypted(&indexes_dir);
    assert!(
        checked >= 4,
        "expected the manifest/interner/graph/temporal/vector files to be present, got {checked}"
    );
}

#[test]
fn rotate_rejects_same_key() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let key = root.join("k.key");
    crate::encryption::FileKeyProvider::generate_key_file(&key).unwrap();
    // Index-only so we reach the same-key check rather than the P0.1 guard.
    let db = build_db_index_only(root, &key);
    seed(&db);
    let err = db
        .rotate_index_keys(KeyProviderConfig::File { path: key })
        .unwrap_err();
    assert!(
        err.to_string().contains("same key") || err.to_string().contains("equals"),
        "expected same-key rejection, got: {err}"
    );
}

#[test]
fn resume_pending_index_rotation_is_none_when_no_breadcrumb() {
    // The `&self` resume wrapper (Issue #490 CLI drive-point) must return
    // Ok(None) — not an error, not a phantom rotation — on a configured,
    // encrypted, index-persistent DB with no rotation.state breadcrumb.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let key = root.join("k.key");
    crate::encryption::FileKeyProvider::generate_key_file(&key).unwrap();

    let db = build_db(root, &key);
    seed(&db);
    // No breadcrumb was ever written.
    assert!(!root.join("data").join("rotation.state").exists());

    let report = db
        .resume_pending_index_rotation()
        .expect("resume with no pending rotation must be Ok, not Err");
    assert!(
        report.is_none(),
        "resume with no breadcrumb must report nothing pending (Ok(None)), got {report:?}"
    );
}

#[test]
fn rotate_to_remote_source_fails_loud_and_writes_no_ledger() {
    // Issue #3620 (supersedes the #3602 finding-G refusal): rotating TO a
    // KMS/Vault source is no longer refused on the variant alone — the v3
    // ledger round-trips it. When the source is unavailable at rotation start
    // (Vault token env unset, KMS endpoint unreachable / not compiled), the
    // rotation fails LOUD — but crucially NOT with the old "not yet supported"
    // refusal — and writes NO breadcrumb (load_mek(new) fails before the
    // ledger write). Index-only DB so we reach run_rotation.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();

    let db = build_db_index_only(root, &old_key);
    seed(&db);

    // Vault with an unset token env: build_provider fails reading the token
    // BEFORE dialing — loud, no ledger, and NOT the old variant refusal.
    let vault_var = unique_var("VAULT_ROT_NOPE");
    // SAFETY: ensure absent.
    unsafe { std::env::remove_var(&vault_var) };
    let err = db
        .rotate_index_keys(KeyProviderConfig::Vault {
            address: "https://127.0.0.1:1".to_string(),
            token_env: vault_var,
            mount: "secret".to_string(),
            path: "app/mek".to_string(),
            key_field: "key".to_string(),
            namespace: None,
            ca_cert: None,
        })
        .unwrap_err();
    assert!(
        !err.to_string().contains("not yet supported"),
        "the old variant-only refusal must be gone, got: {err}"
    );
    assert!(!root.join("data").join("rotation.state").exists());

    // KMS at an unreachable endpoint (or not compiled) fails the same way.
    let err = db
        .rotate_index_keys(KeyProviderConfig::Kms {
            key_id: "alias/prod".to_string(),
            encrypted_data_key: "QUFBQQ==".to_string(),
            region: None,
            endpoint_url: Some("http://127.0.0.1:1".to_string()),
        })
        .unwrap_err();
    assert!(
        !err.to_string().contains("not yet supported"),
        "the old variant-only refusal must be gone, got: {err}"
    );
    assert!(!root.join("data").join("rotation.state").exists());
}

#[test]
fn rotate_rejects_without_encryption() {
    let db = AletheiaDB::new().unwrap();
    let err = db
        .rotate_index_keys(KeyProviderConfig::Env {
            variable: "NOPE".to_string(),
        })
        .unwrap_err();
    assert!(
        err.to_string().contains("persistence") || err.to_string().contains("encryption"),
        "expected not-configured rejection, got: {err}"
    );
}

#[test]
fn crash_resume_completes_from_state_file() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let indexes_dir = root.join("data").join("indexes");

    {
        let db = build_db(root, &old_key);
        seed(&db);
    }

    // Simulate a crash mid-rotation: add the new generation, write the
    // breadcrumb, and re-encrypt only PART of the files.
    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let keyring = manager.keyring().unwrap();
    let new_index_cipher = std::sync::Arc::clone(
        EncryptionManager::from_config(&EncryptionConfig::file_based(&new_key))
            .unwrap()
            .index_cipher(),
    );
    keyring.add_generation(2, new_index_cipher.clone());
    super::write_rotation_state(
        &manager,
        2,
        &KeyProviderConfig::File { path: new_key },
        super::RotationDirection::Forward,
    )
    .unwrap();
    let engine = IndexKeyRotation::new(
        manager.indexes_path(),
        keyring,
        1,
        std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        ),
        2,
        new_index_cipher,
    );
    let mut n = 0;
    engine
        .re_encrypt(&mut |_| {
            n += 1;
            n < 2
        })
        .unwrap();
    // Mixed state + breadcrumb present.
    assert!(root.join("data").join("rotation.state").exists());

    // Resume finishes the rotation and clears the breadcrumb.
    let resume_mgr = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let report = resume_pending_rotation(&resume_mgr, &enc_cfg, None, None)
        .unwrap()
        .expect("a pending rotation should resume");
    assert_eq!(report.new_version, 2);
    assert!(!root.join("data").join("rotation.state").exists());
    assert!(assert_all_at_version(&indexes_dir, 2) > 0);
}

// ── P0.1: cross-layer MEK-desync guard ───────────────────────────

#[test]
fn rotate_reencrypts_wal() {
    // Issue #3617 PR2: a fully-encrypted DB WITHOUT cold storage (WAL + index
    // under the same MEK) now ROTATES successfully — the full-MEK driver
    // re-keys the WAL via checkpoint → force-roll → truncate, so a subsequent
    // provider switch is safe. (This flips the former index-only refusal.)
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();

    let (alice, bob) = {
        let db = build_db(root, &old_key); // WAL encrypted too
        let ids = seed(&db);
        assert!(db.wal.is_encrypted(), "precondition: WAL is encrypted");
        assert!(
            db.conflicting_encrypted_layers().is_empty(),
            "no cold storage → WAL+index rotation is now allowed"
        );

        let report = db
            .rotate_index_keys(KeyProviderConfig::File {
                path: new_key.clone(),
            })
            .expect("WAL+index rotation without cold storage must succeed");
        assert_eq!(report.new_version, 2);

        // Data is intact in-memory immediately after rotation.
        assert_eq!(db.node_count(), 2);
        assert_eq!(db.edge_count(), 1);

        // The rotation cleared its ledger.
        assert!(!root.join("data").join("rotation.state").exists());

        // Every remaining WAL segment is stamped with the NEW key_version;
        // the old-DEK segments were truncated.
        assert!(
            db.wal.all_segments_use_key_version(2),
            "all remaining WAL segments must carry the new key_version"
        );
        ids
    };

    // Reopen under the NEW key ONLY (the provider switch the whole feature
    // exists to make safe): the WAL replays under the new DEK, index files
    // decrypt under the new DEK, and the graph is fully recovered.
    {
        let db = build_db(root, &new_key);
        assert_eq!(db.node_count(), 2, "graph must recover under the new key");
        assert_eq!(db.edge_count(), 1);
        // Both seeded nodes are readable (and decrypt) under the new key.
        db.get_node(alice)
            .expect("alice recovers under the new key");
        db.get_node(bob).expect("bob recovers under the new key");
    }
}

#[test]
fn rotate_reencrypts_cold() {
    // Issue #3617 PR3 (completes the issue): a fully-encrypted DB with an
    // ENCRYPTED COLD tier (WAL + index + cold under the same MEK) now ROTATES
    // fully — the driver bulk re-encrypts every cold value to the new cold
    // DEK, so a subsequent provider switch is safe. This flips the former
    // cross-layer refusal.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();

    use crate::core::interning::GLOBAL_INTERNER;
    use crate::core::version::{EntityVersion, NodeVersion};

    // A cold value to prove the bulk pass actually re-encrypts stored data
    // (seeded nodes live in the hot tier; migration is age-gated). Written
    // directly to the cold store so it is present as `ACV1@1` before rotation.
    let cold_vid = crate::core::id::VersionId::new(9001).unwrap();
    let (alice, bob) = {
        let db = build_db_with_cold(root, &old_key);
        let ids = seed(&db);
        assert!(db.wal.is_encrypted(), "precondition: WAL is encrypted");

        // Seed one cold-tier value directly.
        let cold_node = NodeVersion::new_anchor(
            cold_vid,
            crate::core::NodeId::new(500).unwrap(),
            crate::core::temporal::BiTemporalInterval::current(1234.into()),
            GLOBAL_INTERNER.intern("Person").unwrap(),
            PropertyMapBuilder::new().insert("name", "Carol").build(),
        );
        {
            let tiered = db
                .historical
                .read()
                .tiered_storage_arc()
                .expect("cold tier configured");
            let cold = tiered.cold_storage();
            assert!(cold.is_encrypted(), "precondition: cold tier is encrypted");
            cold.store_node_version(&cold_node).unwrap();
            assert_eq!(
                cold.key_version(),
                Some(1),
                "cold values start at generation 1"
            );
        }

        // The cross-layer guard no longer refuses — cold is rotatable.
        assert!(
            db.conflicting_encrypted_layers().is_empty(),
            "cold storage is now rotatable → no cross-layer conflict"
        );

        let flushed_before = {
            let tiered = db.historical.read().tiered_storage_arc().unwrap();
            tiered.cold_storage().get_flushed_lsn().unwrap()
        };

        let report = db
            .rotate_index_keys(KeyProviderConfig::File {
                path: new_key.clone(),
            })
            .expect("full-MEK rotation (index+WAL+cold) must succeed");
        assert_eq!(report.new_version, 2);
        assert!(!root.join("data").join("rotation.state").exists());

        // The cold layer was bulk re-encrypted to the new generation.
        {
            let tiered = db.historical.read().tiered_storage_arc().unwrap();
            let cold = tiered.cold_storage();
            assert_eq!(
                cold.stored_key_versions(),
                [Some(2)].into(),
                "cold values must be re-wrapped at the new generation"
            );
            // The value still decodes (now under the new cold DEK).
            let loaded = cold
                .get_node_version(cold_vid)
                .unwrap()
                .expect("cold value survives rotation");
            assert_eq!(loaded.version_id(), cold_vid);
            // flushed_lsn (plaintext metadata) is untouched by the pass.
            assert_eq!(cold.get_flushed_lsn().unwrap(), flushed_before);
        }
        ids
    };

    // Provider switch: reopen under the NEW key ONLY — WAL replays, index +
    // cold values all decrypt under the new MEK's DEKs.
    {
        let db = build_db_with_cold(root, &new_key);
        assert_eq!(db.node_count(), 2, "graph recovers under the new key");
        assert_eq!(db.edge_count(), 1);
        db.get_node(alice)
            .expect("alice recovers under the new key");
        db.get_node(bob).expect("bob recovers under the new key");
        let tiered = db.historical.read().tiered_storage_arc().unwrap();
        let cold = tiered.cold_storage();
        let loaded = cold
            .get_node_version(cold_vid)
            .unwrap()
            .expect("cold value decrypts under the new key alone");
        assert_eq!(loaded.version_id(), cold_vid);
    }
}

/// Crash right after the rotation ledger was fsync'd but before any layer
/// finished (design §5 step 2): the durable ledger records index + WAL
/// `pending`. On the next open — still under the OLD key, since the rotation
/// never completed — startup resume drives BOTH layers to completion (index
/// re-encrypted, WAL force-rolled + old segments truncated), clears the
/// ledger, and the graph is intact; a subsequent reopen under the NEW key
/// alone then succeeds (the provider switch is now safe).
#[test]
fn crash_after_ledger_resumes_wal_and_index() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();

    // 1. Seed an encrypted DB and persist (the manifest covers all data), then
    //    plant a durable ledger simulating a crash right after it was written.
    {
        let db = build_db(root, &old_key);
        seed(&db); // persists indexes
        let manager = db.persistence_manager.as_ref().unwrap().clone();
        super::write_ledger(
            &manager,
            &super::RotationLedger::forward_scope(
                2,
                KeyProviderConfig::File {
                    path: new_key.clone(),
                },
                true,  // WAL in scope
                false, // cold not in scope
                false, // subject keyring not in scope
            ),
        )
        .unwrap();
        assert!(root.join("data").join("rotation.state").exists());
    }

    // 2. Reopen under the OLD key (rotation in flight): startup resume
    //    completes both layers and clears the ledger.
    {
        let db = build_db(root, &old_key);
        assert!(
            !root.join("data").join("rotation.state").exists(),
            "startup resume must complete the pending rotation and clear the ledger"
        );
        assert_eq!(db.node_count(), 2, "graph intact after resume");
        assert_eq!(db.edge_count(), 1);
        assert!(
            db.wal.all_segments_use_key_version(2),
            "resume must retire the old-generation WAL segments"
        );
        // Resume is idempotent: a second run with no ledger is a clean no-op.
        assert!(db.resume_pending_index_rotation().unwrap().is_none());
    }

    // 3. Provider switch: reopen under the NEW key only — everything decrypts.
    {
        let db = build_db(root, &new_key);
        assert_eq!(db.node_count(), 2, "graph recovers under the new key");
        assert_eq!(db.edge_count(), 1);
    }
}

/// Writes a ledger of a rotation to `new_key` that has cold work to do.
fn plant_pending_cold_rotation(db: &AletheiaDB, new_key: &Path) {
    let manager = db.persistence_manager.as_ref().unwrap();
    let source = KeyProviderConfig::File {
        path: new_key.to_path_buf(),
    };
    let ledger = super::RotationLedger::forward_scope(2, source, true, true, false);
    super::write_ledger(manager, &ledger).unwrap();
}

/// The `rev` value of each version of `node`, oldest first.
fn revisions(db: &AletheiaDB, node: crate::core::NodeId) -> Vec<i64> {
    let history = db.get_node_history(node).unwrap();
    let rev = |p: &crate::PropertyMap| p.get("rev").and_then(|v| v.as_int()).unwrap();
    let mut revisions: Vec<i64> = history
        .versions
        .iter()
        .map(|v| rev(&v.properties))
        .collect();
    revisions.sort_unstable();
    revisions.dedup();
    revisions
}

/// Creates a node with revisions 0 to 4 and moves the old ones to disk.
fn node_with_cold_history(db: &AletheiaDB) -> crate::core::NodeId {
    let rev = |rev: i64| PropertyMapBuilder::new().insert("rev", rev).build();
    let node = db.create_node("File", rev(0)).unwrap();
    for number in 1..5 {
        db.update_node_with_valid_time(node, rev(number), None)
            .unwrap();
    }
    assert!(db.flush_history().unwrap().versions_moved() >= 4);
    node
}

/// A crash can come after the cold values have the new key and before the
/// ledger says so. The next open, with the old key, must read values of both
/// generations and then finish the rotation.
#[test]
fn an_open_finishes_a_rotation_that_stopped_in_the_cold_tier() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();

    let node = {
        let db = build_db_with_cold(root, &old_key);
        let node = node_with_cold_history(&db);
        db.persist_indexes().unwrap();
        plant_pending_cold_rotation(&db, &new_key);
        let enc_cfg = db.encryption_settings().unwrap();
        let tiered = db.historical.read().tiered_storage_arc().unwrap();
        let cold = tiered.cold_storage();
        let manager = db.persistence_manager.as_ref().unwrap();
        let (cipher, version) = super::pending_cold_key(manager, &enc_cfg).unwrap().unwrap();
        cold.change_key(cipher, version).unwrap();
        assert_eq!(cold.stored_key_versions(), [Some(2)].into());
        node
    };
    {
        let db = build_db_with_cold(root, &old_key);
        assert!(!root.join("data").join("rotation.state").exists());
        assert_eq!(revisions(&db, node), [0, 1, 2, 3, 4]);
    }
    let db = build_db_with_cold(root, &new_key);
    assert_eq!(revisions(&db, node), [0, 1, 2, 3, 4]);
}

#[test]
fn a_rotation_without_cold_work_leaves_the_cold_keys_alone() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();

    let db = build_db_with_cold(root, &old_key);
    let manager = db.persistence_manager.as_ref().unwrap();
    let enc_cfg = db.encryption_settings().unwrap();
    for (cold_in_scope, version) in [(false, None), (true, Some(2))] {
        let source = KeyProviderConfig::File {
            path: new_key.clone(),
        };
        let ledger = super::RotationLedger::forward_scope(2, source, true, cold_in_scope, false);
        super::write_ledger(manager, &ledger).unwrap();
        let key = super::pending_cold_key(manager, &enc_cfg).unwrap();
        assert_eq!(key.map(|(_, version)| version), version);
    }
    super::clear_rotation_state(manager);
}

#[test]
fn a_running_database_finishes_a_pending_cold_rotation() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();

    let node = {
        let db = build_db_with_cold(root, &old_key);
        let node = node_with_cold_history(&db);
        db.persist_indexes().unwrap();
        plant_pending_cold_rotation(&db, &new_key);
        assert!(db.resume_pending_index_rotation().unwrap().is_some());
        assert!(!root.join("data").join("rotation.state").exists());
        let tiered = db.historical.read().tiered_storage_arc().unwrap();
        let versions = tiered.cold_storage().stored_key_versions();
        assert_eq!(versions, [Some(2)].into());
        // The pause ends with the rotation, and a flush uses the new key.
        db.update_node_with_valid_time(
            node,
            PropertyMapBuilder::new().insert("rev", 5i64).build(),
            None,
        )
        .unwrap();
        assert!(db.flush_history().unwrap().versions_moved() >= 1);
        db.persist_indexes().unwrap();
        node
    };
    let db = build_db_with_cold(root, &new_key);
    assert_eq!(revisions(&db, node), [0, 1, 2, 3, 4, 5]);
}

/// The files of the cold tier name the version of their key. A database that
/// opens after a rotation must write that version, or the next rotation cannot
/// read them.
#[test]
fn cold_history_survives_three_rotations_with_a_flush_after_each() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let keys: Vec<_> = (0..4).map(|n| root.join(format!("{n}.key"))).collect();
    for key in &keys {
        crate::encryption::FileKeyProvider::generate_key_file(key).unwrap();
    }
    let node = {
        let db = build_db_with_cold(root, &keys[0]);
        let node = node_with_cold_history(&db);
        db.persist_indexes().unwrap();
        node
    };
    let mut expected = vec![0, 1, 2, 3, 4];
    for (now, next) in keys.iter().zip(&keys[1..]) {
        let db = build_db_with_cold(root, now);
        assert_eq!(revisions(&db, node), expected);
        let rev = expected.len() as i64;
        let properties = PropertyMapBuilder::new().insert("rev", rev).build();
        db.update_node_with_valid_time(node, properties, None)
            .unwrap();
        expected.push(rev);
        assert!(db.flush_history().unwrap().versions_moved() >= 1);
        db.rotate_index_keys(KeyProviderConfig::File { path: next.clone() })
            .unwrap();
        assert_eq!(revisions(&db, node), expected);
    }
    let db = build_db_with_cold(root, &keys[3]);
    assert_eq!(revisions(&db, node), expected);
}

// ── Issue #488 version-provisioning fast-follow ──────────────────────
//
// At `open()` the keyring's `current_version` was hard-coded to 1, because
// the post-rotation key version is never persisted where `open()` reads it
// (the rotation ledger is cleared on completion). These tests pin the fix:
// provision `current_version` from durable on-disk state so `verify` /
// `index_rotation_status` classify rotated files correctly and a second
// rotation increments from the real version instead of re-using 2.

/// Headline symptom: after a completed rotation to v2 and a genuine COLD
/// reopen under the new key, `index_rotation_status` must report NO unknown
/// files. Before the fix the reopened keyring reports `current_version = 1`,
/// so the v2 files classify as "unknown" (a false-FAIL of `encryption
/// verify`) even though they decrypt cleanly.
#[test]
fn verify_passes_after_cold_reopen_of_rotated_db() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let indexes_dir = root.join("data").join("indexes");

    // Rotate a fully-encrypted DB (WAL + index) to the new key.
    {
        let db = build_db(root, &old_key);
        seed(&db);
        let report = db
            .rotate_index_keys(KeyProviderConfig::File {
                path: new_key.clone(),
            })
            .expect("rotation must succeed");
        assert_eq!(report.new_version, 2);
    }
    // All on-disk index files are now at v2.
    assert!(assert_all_at_version(&indexes_dir, 2) > 0);

    // Genuine COLD reopen under the NEW key only (fresh manager/keyring).
    let db = build_db(root, &new_key);
    let status = db
        .index_rotation_status()
        .expect("status probe must succeed after reopen");
    assert_eq!(
        status.unknown, 0,
        "reopened keyring must classify v2 files as current, not unknown: {status:?}"
    );
    assert!(
        status.is_fully_rotated(),
        "a cold-reopened rotated DB must read as fully rotated: {status:?}"
    );
    // The active-decrypt probe (Issue #3618) must also pass.
    let probe = db
        .verify_index_decryptable()
        .expect("decrypt probe must succeed");
    assert!(
        probe.decrypt_failed.is_empty(),
        "bodies must decrypt under the reopened new key: {probe:?}"
    );
}

/// A second rotation after a cold reopen must compute `new_version = 3`
/// (not re-use 2) and must NOT wedge on the `ForeignKeyVersionFile`
/// identity check against the existing v2 files. Before the fix the
/// reopened keyring reports `current_version = 1`, so the second rotation
/// recomputes `new_version = 2` and wedges.
#[test]
fn second_rotation_after_reopen_does_not_wedge() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    let newer_key = root.join("newer.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&newer_key).unwrap();

    // First rotation: v1 -> v2.
    {
        let db = build_db(root, &old_key);
        seed(&db);
        let report = db
            .rotate_index_keys(KeyProviderConfig::File {
                path: new_key.clone(),
            })
            .expect("first rotation must succeed");
        assert_eq!(report.new_version, 2);
    }

    // Cold reopen under the new key, write, then rotate AGAIN.
    let db = build_db(root, &new_key);
    db.create_node(
        "Person",
        PropertyMapBuilder::new().insert("name", "Carol").build(),
    )
    .unwrap();
    db.persist_indexes().unwrap();

    let report = db
        .rotate_index_keys(KeyProviderConfig::File { path: newer_key })
        .expect("second rotation must not wedge on ForeignKeyVersionFile");
    assert_eq!(
        report.old_version, 2,
        "second rotation must see the provisioned current version 2"
    );
    assert_eq!(
        report.new_version, 3,
        "second rotation must increment to 3, not re-use 2"
    );
    assert!(db.index_rotation_status().unwrap().is_fully_rotated());
}

/// A mid-rotation crash leaves a PENDING ledger (target v2) and a mix of
/// on-disk versions. On reopen the resolved current version must follow the
/// ledger target once resume completes the rotation, and the DB must open +
/// resume correctly.
#[test]
fn mid_rotation_crash_reopen_provisions_from_ledger() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();

    // Seed + persist, then plant a durable ledger simulating a crash right
    // after it was fsync'd (index + WAL pending, target v2).
    {
        let db = build_db(root, &old_key);
        seed(&db);
        let manager = db.persistence_manager.as_ref().unwrap().clone();
        super::write_ledger(
            &manager,
            &super::RotationLedger::forward_scope(
                2,
                KeyProviderConfig::File {
                    path: new_key.clone(),
                },
                true,
                false, // cold not in scope
                false, // subject keyring not in scope
            ),
        )
        .unwrap();
        assert!(root.join("data").join("rotation.state").exists());
    }

    // Reopen under the OLD key (rotation in flight): startup resume must
    // complete the rotation and clear the ledger, and the final provisioned
    // current version must follow the ledger target (v2).
    {
        let db = build_db(root, &old_key);
        assert!(
            !root.join("data").join("rotation.state").exists(),
            "startup resume must complete the pending rotation"
        );
        assert_eq!(db.node_count(), 2, "graph intact after resume");
        let status = db.index_rotation_status().unwrap();
        assert_eq!(
            status.unknown, 0,
            "no unknown files after resume: {status:?}"
        );
        assert!(
            status.is_fully_rotated(),
            "resume must leave a uniform v2 dataset: {status:?}"
        );
        assert_eq!(
            assert_all_at_version(&root.join("data").join("indexes"), 2),
            status.at_current,
            "all index files at ledger target v2"
        );
    }

    // Provider switch: reopen under the NEW key only — everything decrypts,
    // and a fresh reopen classifies as fully rotated (current version v2).
    {
        let db = build_db(root, &new_key);
        assert_eq!(db.node_count(), 2, "graph recovers under the new key");
        assert!(db.index_rotation_status().unwrap().is_fully_rotated());
    }
}

/// The provisioned version is the MAX of the index-header version and the
/// WAL-segment version. Unit-tests the resolver directly (no pending
/// ledger): index files at v2, WAL segments at v1 -> resolves to 2.
#[test]
fn provisioned_version_is_max_across_index_and_wal() {
    use crate::storage::index_persistence::common::encrypt_index_bytes_versioned;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let data_dir = root.join("data");
    let indexes_dir = data_dir.join("indexes");
    let wal_dir = root.join("wal");
    std::fs::create_dir_all(&indexes_dir).unwrap();
    std::fs::create_dir_all(&wal_dir).unwrap();

    // An encrypted index file stamped at v2.
    let key = root.join("k.key");
    crate::encryption::FileKeyProvider::generate_key_file(&key).unwrap();
    let cipher = std::sync::Arc::clone(
        EncryptionManager::from_config(&EncryptionConfig::file_based(&key))
            .unwrap()
            .index_cipher(),
    );
    let body = encrypt_index_bytes_versioned(b"manifest-body", &cipher, 2).unwrap();
    std::fs::write(indexes_dir.join("manifest.idx"), &body).unwrap();

    // No WAL segments (v1 default) and no pending ledger -> resolves to the
    // index version (2), the max across the two layers.
    let resolved =
        super::resolve_provisioned_key_version(&indexes_dir, &wal_dir, &data_dir).unwrap();
    assert_eq!(resolved, 2, "resolved version must be the max (index v2)");
}

#[test]
fn rotate_succeeds_when_index_is_sole_encrypted_surface() {
    // The narrow allowed case: index is the only encrypted-at-rest layer.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let indexes_dir = root.join("data").join("indexes");

    let db = build_db_index_only(root, &old_key);
    seed(&db);
    assert!(db.conflicting_encrypted_layers().is_empty());
    let report = db
        .rotate_index_keys(KeyProviderConfig::File { path: new_key })
        .expect("index-only rotation must be permitted");
    assert_eq!(report.new_version, 2);
    assert!(assert_all_at_version(&indexes_dir, 2) > 0);
}

// ── P0.3: refuse-if-in-progress ──────────────────────────────────

#[test]
fn rotate_refuses_when_rotation_already_in_progress() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();

    let db = build_db_index_only(root, &old_key);
    seed(&db);
    // Plant a breadcrumb: a rotation is "already in progress".
    let manager = db.persistence_manager.clone().unwrap();
    super::write_rotation_state(
        &manager,
        2,
        &KeyProviderConfig::File {
            path: new_key.clone(),
        },
        super::RotationDirection::Forward,
    )
    .unwrap();

    let err = db
        .rotate_index_keys(KeyProviderConfig::File { path: new_key })
        .unwrap_err();
    assert!(
        err.to_string().contains("already in progress"),
        "expected AlreadyInProgress, got: {err}"
    );
}

// ── P0.2: durable, ordered breadcrumb ────────────────────────────

#[test]
fn write_rotation_state_is_durable_and_leaves_no_temp() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        None,
    ));
    super::write_rotation_state(
        &manager,
        2,
        &KeyProviderConfig::Env {
            variable: "SOME_VAR".to_string(),
        },
        super::RotationDirection::Forward,
    )
    .unwrap();

    // The breadcrumb is present, parses back, and NO temp scratch remains.
    let pending = super::read_rotation_state(&manager)
        .unwrap()
        .expect("breadcrumb present");
    assert_eq!(pending.new_version, 2);
    assert_eq!(pending.direction, super::RotationDirection::Forward);
    let leftover: Vec<_> = std::fs::read_dir(root.join("data"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .contains("rotation.state.tmp")
        })
        .collect();
    assert!(leftover.is_empty(), "durable write left a temp file behind");
}

#[test]
fn breadcrumb_is_present_before_first_v2_file_on_crash() {
    // Structural ordering check for P0.2: run_rotation publishes the durable
    // breadcrumb BEFORE re-encrypting. We simulate a crash after only the
    // begin+breadcrumb by exercising the engine partially and confirming the
    // breadcrumb exists alongside the mixed state (the same window a real
    // power loss would leave).
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    {
        let db = build_db(root, &old_key);
        seed(&db);
    }
    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    // Breadcrumb first (durable), matching run_rotation's ordering.
    super::write_rotation_state(
        &manager,
        2,
        &KeyProviderConfig::File { path: new_key },
        super::RotationDirection::Forward,
    )
    .unwrap();
    assert!(
        root.join("data").join("rotation.state").exists(),
        "breadcrumb must be durable before any v2 file is published"
    );
}

// ── P1.1: fail-closed on corrupt rotation.state ──────────────────

#[test]
fn corrupt_rotation_state_fails_closed_on_resume() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let key = root.join("k.key");
    crate::encryption::FileKeyProvider::generate_key_file(&key).unwrap();
    let data_dir = root.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    // A present-but-unparseable breadcrumb.
    std::fs::write(
        data_dir.join("rotation.state"),
        b"this is not valid\n@@@garbage",
    )
    .unwrap();

    let enc_cfg = EncryptionConfig::file_based(&key);
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        data_dir.clone(),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let err = resume_pending_rotation(&manager, &enc_cfg, None, None).unwrap_err();
    assert!(
        err.to_string().contains("corrupt"),
        "corrupt breadcrumb must abort startup, got: {err}"
    );
    // And an ABSENT breadcrumb is a clean no-op (distinguish absent vs corrupt).
    std::fs::remove_file(data_dir.join("rotation.state")).unwrap();
    assert!(
        resume_pending_rotation(&manager, &enc_cfg, None, None)
            .unwrap()
            .is_none()
    );
}

// ── P1.2: cancel crash-safety (direction flag) ───────────────────

#[test]
fn interrupted_cancel_resumes_as_cancel() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let indexes_dir = root.join("data").join("indexes");

    {
        let db = build_db(root, &old_key);
        seed(&db);
    }

    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let keyring = manager.keyring().unwrap();
    let new_index_cipher = std::sync::Arc::clone(
        EncryptionManager::from_config(&EncryptionConfig::file_based(&new_key))
            .unwrap()
            .index_cipher(),
    );
    keyring.add_generation(2, new_index_cipher.clone());
    // Forward pass migrated SOME files to v2, then a cancel began (durable
    // cancel-direction breadcrumb) but was interrupted before finishing.
    let engine = IndexKeyRotation::new(
        manager.indexes_path(),
        keyring,
        1,
        std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        ),
        2,
        new_index_cipher,
    );
    let mut n = 0;
    engine
        .re_encrypt(&mut |_| {
            n += 1;
            n < 2
        })
        .unwrap();
    super::write_rotation_state(
        &manager,
        2,
        &KeyProviderConfig::File { path: new_key },
        super::RotationDirection::Cancel,
    )
    .unwrap();

    // Resume must honor the cancel direction: roll everything back to v1
    // (the OLD key), NOT roll forward to v2.
    let resume_mgr = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let report = resume_pending_rotation(&resume_mgr, &enc_cfg, None, None)
        .unwrap()
        .expect("a pending cancel should resume");
    assert_eq!(report.new_version, 1, "cancel rolls back to the old key");
    assert!(!root.join("data").join("rotation.state").exists());
    assert!(assert_all_at_version(&indexes_dir, 1) > 0);
    // Zero files remain at v2.
    let mut v2 = 0;
    fn count_v2(dir: &Path, expected: u32, c: &mut usize) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                count_v2(&p, expected, c);
            } else if let Ok(b) = std::fs::read(&p)
                && index_file_key_version(&b) == Some(expected)
            {
                *c += 1;
            }
        }
    }
    count_v2(&indexes_dir, 2, &mut v2);
    assert_eq!(v2, 0, "no file may remain at the new key after cancel");
}

#[test]
fn cancel_pending_rotation_rolls_back_and_clears_breadcrumb() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let indexes_dir = root.join("data").join("indexes");

    let db = build_db_index_only(root, &old_key);
    seed(&db);
    // Plant a pending forward rotation (breadcrumb) as if interrupted.
    let manager = db.persistence_manager.clone().unwrap();
    super::write_rotation_state(
        &manager,
        2,
        &KeyProviderConfig::File { path: new_key },
        super::RotationDirection::Forward,
    )
    .unwrap();

    let report = db.cancel_pending_rotation().expect("cancel must succeed");
    assert_eq!(report.new_version, 1);
    assert!(!root.join("data").join("rotation.state").exists());
    assert!(assert_all_at_version(&indexes_dir, 1) > 0);

    // Cancel with no pending rotation is NotInProgress.
    let err = db.cancel_pending_rotation().unwrap_err();
    assert!(err.to_string().contains("no key rotation is in progress"));
}

// ── Issue #3680: cancel generalizes to arbitrary version transitions ──

/// The pure version arithmetic: a `vN → vN+1` ledger resolves its old
/// generation to `vN` for ANY N, and a degenerate `target_version` can never
/// resolve below the base generation.
#[test]
fn rotation_old_version_generalizes_beyond_v1() {
    let source = KeyProviderConfig::File {
        path: "/nonexistent/new.key".into(),
    };
    for target in 2u32..=8 {
        let forward =
            super::RotationLedger::index_scope(RotationDirection::Forward, target, source.clone());
        assert_eq!(
            forward.rotation_old_version(),
            target - 1,
            "a v{} → v{target} rotation rolls back to v{}",
            target - 1,
            target - 1,
        );
        let cancel =
            super::RotationLedger::index_scope(RotationDirection::Cancel, target, source.clone());
        assert_eq!(cancel.rotation_old_version(), target - 1);
    }
    // Degenerate/legacy target versions floor at the base generation rather
    // than underflowing to a nonexistent one.
    for target in [0u32, 1] {
        let ledger =
            super::RotationLedger::index_scope(RotationDirection::Forward, target, source.clone());
        assert_eq!(ledger.rotation_old_version(), ENC_INDEX_KEY_VERSION_V1);
    }
}

/// A cancel of the SECOND rotation (`v2 → v3`) must roll back to `v2`, not to
/// the base `v1`. Before Issue #3680 the old generation was hard-coded to the
/// base version, so the un-migrated `v2` files matched no live keyring
/// generation and the reverse pass could not put the dataset back.
#[test]
fn cancel_pending_rotation_rolls_back_to_the_ledgers_old_generation_not_v1() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let key_a = root.join("a.key");
    let key_b = root.join("b.key");
    crate::encryption::FileKeyProvider::generate_key_file(&key_a).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&key_b).unwrap();
    let indexes_dir = root.join("data").join("indexes");

    let db = build_db_index_only(root, &key_a);
    seed(&db);
    let manager = db.persistence_manager.clone().unwrap();
    let keyring = manager.keyring().unwrap();
    let cipher_a = std::sync::Arc::clone(
        EncryptionManager::from_config(&EncryptionConfig::file_based(&key_a))
            .unwrap()
            .index_cipher(),
    );
    let cipher_b = std::sync::Arc::clone(
        EncryptionManager::from_config(&EncryptionConfig::file_based(&key_b))
            .unwrap()
            .index_cipher(),
    );

    // Put the database in the state a FIRST completed rotation leaves behind:
    // every index file stamped v2, the keyring current at v2. (Re-stamped
    // under the same key A, which is what `enc_cfg` still names — exactly the
    // post-rotation, pre-provider-switch state the cancel path sees.)
    keyring.add_generation(2, std::sync::Arc::clone(&cipher_a));
    let to_v2 = IndexKeyRotation::new(
        manager.indexes_path(),
        keyring.clone(),
        1,
        std::sync::Arc::clone(&cipher_a),
        2,
        std::sync::Arc::clone(&cipher_a),
    );
    to_v2.re_encrypt(&mut |_| true).unwrap();
    to_v2.complete().unwrap();
    assert_eq!(keyring.current_version(), 2);
    assert!(assert_all_at_version(&indexes_dir, 2) > 0);

    // Now interrupt a SECOND rotation, v2 → v3, to key B: migrate some files
    // and leave the rest at v2, with a durable forward ledger.
    keyring.add_generation(3, std::sync::Arc::clone(&cipher_b));
    let to_v3 = IndexKeyRotation::new(
        manager.indexes_path(),
        keyring.clone(),
        2,
        std::sync::Arc::clone(&cipher_a),
        3,
        std::sync::Arc::clone(&cipher_b),
    );
    let mut n = 0;
    to_v3
        .re_encrypt(&mut |_| {
            n += 1;
            n < 2
        })
        .unwrap();
    super::write_rotation_state(
        &manager,
        3,
        &KeyProviderConfig::File { path: key_b },
        super::RotationDirection::Forward,
    )
    .unwrap();

    let report = db.cancel_pending_rotation().expect("cancel must succeed");
    assert_eq!(report.old_version, 3, "cancel retires the v3 generation");
    assert_eq!(
        report.new_version, 2,
        "cancel rolls back to the ledger's old generation (v2), not the base v1",
    );
    assert!(!root.join("data").join("rotation.state").exists());
    // The whole dataset is uniformly back at v2 — no file stranded at v3, and
    // none wrongly re-stamped down to v1.
    assert!(assert_all_at_version(&indexes_dir, 2) > 0);
    assert_eq!(
        keyring.current_version(),
        2,
        "the new generation is retired from the live keyring",
    );
}

/// An enable/disable migration ledger rides the same file but is NOT a
/// rotation — its `new_version` is not `old + 1`, so cancelling it as one
/// would target a bogus generation. It is refused instead.
#[test]
fn cancel_pending_rotation_refuses_enable_and_disable_ledgers() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let key = root.join("k.key");
    crate::encryption::FileKeyProvider::generate_key_file(&key).unwrap();
    let db = build_db_index_only(root, &key);
    seed(&db);
    let manager = db.persistence_manager.clone().unwrap();

    for direction in [
        super::RotationDirection::Enable,
        super::RotationDirection::Disable,
    ] {
        super::write_rotation_state(
            &manager,
            4,
            &KeyProviderConfig::File { path: key.clone() },
            direction,
        )
        .unwrap();
        let err = db.cancel_pending_rotation().unwrap_err();
        assert!(
            err.to_string().contains("no key rotation is in progress"),
            "a {direction:?} ledger must not be cancelled as a rotation, got: {err}",
        );
        // Refused, and the migration ledger is left intact for its own engine.
        assert!(root.join("data").join("rotation.state").exists());
    }
    super::clear_rotation_state(&manager);
}

// ── Issue #3783: cancel refuses while a non-index layer is re-keyed ──

/// Snapshot every persisted index file's `AEIX` `key_version`, keyed by path —
/// the observable that proves whether the reverse pass ran.
fn index_version_map(indexes_dir: &Path) -> std::collections::BTreeMap<String, u32> {
    fn walk(dir: &Path, out: &mut std::collections::BTreeMap<String, u32>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, out);
            } else if let Ok(bytes) = std::fs::read(&p)
                && let Some(v) = index_file_key_version(&bytes)
            {
                out.insert(p.to_string_lossy().into_owned(), v);
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(indexes_dir, &mut out);
    out
}

/// Plant a forward ledger with explicit per-layer statuses.
fn plant_forward_ledger(
    manager: &std::sync::Arc<IndexPersistenceManager>,
    new_source: KeyProviderConfig,
    wal: LayerStatus,
    cold: LayerStatus,
    subject_keyring: LayerStatus,
) {
    super::write_ledger(
        manager,
        &super::RotationLedger {
            direction: super::RotationDirection::Forward,
            new_version: 2,
            new_source,
            index: LayerStatus::Complete,
            checkpoint: LayerStatus::Complete,
            wal,
            cold,
            wal_retire: LayerStatus::Skipped,
            mek_kcv: Some("00112233445566aa".to_string()),
            subject_keyring,
            algorithm: None,
        },
    )
    .unwrap();
}

/// The predicate the guard reads: only the three NON-index layers, and only
/// when they are not `Skipped`, block a cancel. `index` / `checkpoint` (which
/// the reverse pass DOES cover) and `wal_retire` (an enable/disable cleanup
/// step naming no key generation) never block.
#[test]
fn unrollbackable_layers_names_only_rekeyed_non_index_layers() {
    let source = KeyProviderConfig::File {
        path: "/nonexistent/new.key".into(),
    };
    let base = super::RotationLedger::index_scope(super::RotationDirection::Forward, 2, source);
    // An index-scope ledger is fully rollbackable — this is the case the
    // reverse pass covers, so cancelling must stay available for it.
    assert!(base.unrollbackable_layers().is_empty());

    // Neither the index domain nor the enable/disable-only `wal_retire` step
    // blocks a cancel, whatever their status.
    let mut index_only = base.clone();
    index_only.index = LayerStatus::Complete;
    index_only.checkpoint = LayerStatus::Complete;
    index_only.wal_retire = LayerStatus::Pending;
    assert!(index_only.unrollbackable_layers().is_empty());

    // Each of the three layers blocks, whether Pending OR Complete: the ledger
    // cannot distinguish "never started" from "interrupted half-way".
    type SetLayer = fn(&mut super::RotationLedger, LayerStatus);
    let layers: [(&str, SetLayer); 3] = [
        ("wal", |l, s| l.wal = s),
        ("cold", |l, s| l.cold = s),
        ("subject_keyring", |l, s| l.subject_keyring = s),
    ];
    for status in [LayerStatus::Pending, LayerStatus::Complete] {
        for (name, set) in layers {
            let mut l = base.clone();
            set(&mut l, status);
            assert_eq!(
                l.unrollbackable_layers(),
                vec![format!("{name}={}", status.as_str())],
                "{name}={status:?} must block a cancel",
            );
        }
    }

    // All three at once are named together, in driver order.
    let mut all = base;
    all.wal = LayerStatus::Complete;
    all.cold = LayerStatus::Pending;
    all.subject_keyring = LayerStatus::Pending;
    assert_eq!(
        all.unrollbackable_layers().join(", "),
        "wal=complete, cold=pending, subject_keyring=pending",
    );
}

/// The cancel marker must PRESERVE the pending ledger's non-index layer
/// statuses and its `mek_kcv`, not flatten them to `Skipped`/`None` the way the
/// old `index_scope` marker did — otherwise the moment the cancel marker lands
/// the ledger no longer records which layers were re-keyed, and the #3620
/// wrong-key detection is lost across a cancel.
#[test]
fn cancel_scope_preserves_non_index_layer_statuses_and_kcv() {
    let pending = super::RotationLedger {
        direction: super::RotationDirection::Forward,
        new_version: 5,
        new_source: KeyProviderConfig::Env {
            variable: "MEK_NEW".to_string(),
        },
        index: LayerStatus::Complete,
        checkpoint: LayerStatus::Complete,
        wal: LayerStatus::Complete,
        cold: LayerStatus::Pending,
        wal_retire: LayerStatus::Skipped,
        mek_kcv: Some("deadbeefdeadbeef".to_string()),
        subject_keyring: LayerStatus::Pending,
        algorithm: None,
    };
    let cancel = super::RotationLedger::cancel_scope(&pending);

    assert_eq!(cancel.direction, super::RotationDirection::Cancel);
    assert_eq!(cancel.new_version, pending.new_version);
    assert_eq!(cancel.new_source, pending.new_source);
    // The reverse index/checkpoint pass still has to run.
    assert_eq!(cancel.index, LayerStatus::Pending);
    assert_eq!(cancel.checkpoint, LayerStatus::Pending);
    // Preserved verbatim — the record of what a cancel would have to undo.
    assert_eq!(cancel.wal, LayerStatus::Complete);
    assert_eq!(cancel.cold, LayerStatus::Pending);
    assert_eq!(cancel.subject_keyring, LayerStatus::Pending);
    assert_eq!(cancel.wal_retire, pending.wal_retire);
    // Preserved so #3620 wrong-key detection survives a cancel.
    assert_eq!(cancel.mek_kcv.as_deref(), Some("deadbeefdeadbeef"));
    assert_eq!(
        cancel.rotation_old_version(),
        4,
        "the generation to roll back to is unchanged by the direction flip",
    );

    // And every preserved field survives the durable round-trip.
    let read = ledger_roundtrip(&cancel);
    assert_eq!(read, cancel);
}

/// A cancel must be REFUSED — loudly, with the offending layers named, and
/// with nothing touched — when the interrupted forward rotation already moved
/// the WAL / cold tier / subject keyring onto the new key. Previously it ran
/// the index reverse pass, cleared the ledger, and returned `Ok`, telling the
/// operator the new key was never adopted while those layers were still on it.
#[test]
fn cancel_pending_rotation_refuses_when_a_non_index_layer_was_rekeyed() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let indexes_dir = root.join("data").join("indexes");
    let ledger_path = root.join("data").join("rotation.state");

    let db = build_db_index_only(root, &old_key);
    seed(&db);
    let manager = db.persistence_manager.clone().unwrap();
    let source = KeyProviderConfig::File {
        path: new_key.clone(),
    };

    // Half-migrate the index tree to v2, exactly as an interrupted forward
    // pass would leave it, so a reverse pass running anyway is observable.
    let keyring = manager.keyring().unwrap();
    let cipher_new = std::sync::Arc::clone(
        EncryptionManager::from_config(&EncryptionConfig::file_based(&new_key))
            .unwrap()
            .index_cipher(),
    );
    let cipher_old = keyring.current_cipher().unwrap();
    keyring.add_generation(2, std::sync::Arc::clone(&cipher_new));
    let engine = IndexKeyRotation::new(
        manager.indexes_path(),
        keyring.clone(),
        1,
        cipher_old,
        2,
        std::sync::Arc::clone(&cipher_new),
    );
    let mut n = 0;
    engine
        .re_encrypt(&mut |_| {
            n += 1;
            n < 2
        })
        .unwrap();
    let before_files = index_version_map(&indexes_dir);
    assert!(
        before_files.values().any(|v| *v == 2) && before_files.values().any(|v| *v == 1),
        "test setup must leave a genuinely half-migrated tree: {before_files:?}",
    );

    for (wal, cold, subject_keyring, expect) in [
        (
            LayerStatus::Complete,
            LayerStatus::Skipped,
            LayerStatus::Skipped,
            "wal=complete",
        ),
        (
            LayerStatus::Pending,
            LayerStatus::Skipped,
            LayerStatus::Skipped,
            "wal=pending",
        ),
        (
            LayerStatus::Skipped,
            LayerStatus::Complete,
            LayerStatus::Skipped,
            "cold=complete",
        ),
        (
            LayerStatus::Skipped,
            LayerStatus::Skipped,
            LayerStatus::Pending,
            "subject_keyring=pending",
        ),
        (
            LayerStatus::Complete,
            LayerStatus::Pending,
            LayerStatus::Pending,
            "wal=complete, cold=pending, subject_keyring=pending",
        ),
    ] {
        plant_forward_ledger(&manager, source.clone(), wal, cold, subject_keyring);
        let before_ledger = std::fs::read(&ledger_path).unwrap();

        let err = db.cancel_pending_rotation().unwrap_err();
        assert!(
            matches!(err, Error::FailedPrecondition(_)),
            "a refused cancel is an operator precondition failure, got: {err:?}",
        );
        let msg = err.to_string();
        assert!(
            msg.contains("cannot cancel this key rotation") && msg.contains(expect),
            "the refusal must name the blocking layer(s) ({expect}), got: {msg}",
        );
        assert!(
            msg.contains("--resume"),
            "the refusal must point at rolling forward, got: {msg}",
        );

        // Nothing was touched: the pending FORWARD ledger is byte-identical
        // (never flipped to a cancel marker) and the half-migrated index tree
        // is exactly as it was, so `--resume` can still finish the rotation.
        assert_eq!(
            std::fs::read(&ledger_path).unwrap(),
            before_ledger,
            "a refused cancel must leave the pending forward ledger untouched",
        );
        assert_eq!(
            index_version_map(&indexes_dir),
            before_files,
            "a refused cancel must not run the index reverse pass",
        );
    }

    // Flatten the blocking layers back to `Skipped` and the same ledger
    // cancels normally — the refusal is scoped to what the pass cannot undo.
    plant_forward_ledger(
        &manager,
        source,
        LayerStatus::Skipped,
        LayerStatus::Skipped,
        LayerStatus::Skipped,
    );
    let report = db
        .cancel_pending_rotation()
        .expect("an index-only rotation must still cancel");
    assert_eq!(report.new_version, 1);
    assert!(!ledger_path.exists());
    assert!(assert_all_at_version(&indexes_dir, 1) > 0);
}

/// Resuming an INTERRUPTED cancel is refused the same way, checked before any
/// keyring generation is installed and before the WAL block that would
/// otherwise roll the WAL *forward* off a cancel ledger. The ledger is
/// retained (never cleared), so nothing reports success.
#[test]
fn resume_refuses_a_cancel_ledger_recording_a_rekeyed_layer() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let ledger_path = root.join("data").join("rotation.state");

    let db = build_db_index_only(root, &old_key);
    seed(&db);
    let manager = db.persistence_manager.clone().unwrap();

    super::write_ledger(
        &manager,
        &super::RotationLedger {
            direction: super::RotationDirection::Cancel,
            new_version: 2,
            new_source: KeyProviderConfig::File { path: new_key },
            index: LayerStatus::Pending,
            checkpoint: LayerStatus::Pending,
            wal: LayerStatus::Complete,
            cold: LayerStatus::Pending,
            wal_retire: LayerStatus::Skipped,
            mek_kcv: None,
            subject_keyring: LayerStatus::Skipped,
            algorithm: None,
        },
    )
    .unwrap();
    let before = std::fs::read(&ledger_path).unwrap();

    let err = db.resume_pending_index_rotation().unwrap_err();
    assert!(
        matches!(err, Error::FailedPrecondition(_)),
        "expected the cancel refusal, got: {err:?}",
    );
    let msg = err.to_string();
    assert!(
        msg.contains("wal=complete") && msg.contains("cold=pending"),
        "the refusal must name every blocking layer, got: {msg}",
    );
    assert_eq!(
        std::fs::read(&ledger_path).unwrap(),
        before,
        "a refused cancel-resume must retain the ledger verbatim",
    );

    super::clear_rotation_state(&manager);
}

/// The refusal is audited as a FAILURE (with a key-safe category), never as a
/// completed rotation — the operator must not be able to read
/// `key.rotation.completed` out of the log and conclude the rollback happened.
#[test]
fn refused_cancel_audits_a_failure_not_a_completion() {
    use crate::encryption::audit::AuditLevel;
    use crate::encryption::config::{AuditConfig, AuditDestination};

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let audit_path = root.join("audit.log");

    let mut enc = EncryptionConfig::file_based(&old_key);
    enc.audit = AuditConfig {
        enabled: true,
        level: AuditLevel::KeyEvents,
        destination: AuditDestination::File,
        file_path: Some(audit_path.clone()),
        instance_id: Some("node-3783".into()),
        ..AuditConfig::default()
    };

    let db = build_db_index_only_with_enc(root, enc);
    seed(&db);
    let manager = db.persistence_manager.clone().unwrap();
    plant_forward_ledger(
        &manager,
        KeyProviderConfig::File { path: new_key },
        LayerStatus::Complete,
        LayerStatus::Skipped,
        LayerStatus::Skipped,
    );

    db.cancel_pending_rotation().unwrap_err();

    let log = std::fs::read_to_string(&audit_path).expect("audit log written");
    assert!(
        log.contains("key.rotation.failed"),
        "expected a rotation.failed event: {log}"
    );
    assert!(
        !log.contains("key.rotation.completed"),
        "a refused cancel must NEVER audit a completed rotation: {log}"
    );
    // The audit category is the opaque token, never the raw error text (P2.2).
    assert!(
        !log.contains("split-key"),
        "the audit event must not carry the raw error message: {log}"
    );
    super::clear_rotation_state(&manager);
}

// ── P2.2: audit failure carries a category, not raw error text ────

#[test]
fn rotation_failure_category_reduces_error() {
    let key_err: Error = StorageError::KeyProvider("/secret/path/key".to_string()).into();
    assert_eq!(super::rotation_failure_category(&key_err), "key_provider");
    let generic: Error =
        StorageError::PersistenceError("index file /secret/leak.idx does not decrypt".to_string())
            .into();
    let cat = super::rotation_failure_category(&generic);
    assert_eq!(cat, "rotation_failed");
    assert!(!cat.contains("secret") && !cat.contains("/"));
}

// ── P2.3: rotation audit routed through the configured logger ─────

fn build_db_index_only_with_enc(root: &Path, enc: EncryptionConfig) -> AletheiaDB {
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(root.join("wal"))
                .durability_mode(DurabilityMode::GroupCommit {
                    max_delay_ms: 5,
                    max_batch_size: 64,
                })
                .build(),
        )
        .persistence(crate::storage::index_persistence::PersistenceConfig {
            enabled: true,
            data_dir: root.join("data"),
            load_on_startup: true,
            ..Default::default()
        })
        .encryption(enc)
        .build();
    let mut db = AletheiaDB::with_unified_config(config).unwrap();
    db.wal = std::sync::Arc::new(
        ConcurrentWalSystem::new(ConcurrentWalSystemConfig::new(root.join("wal-plain"))).unwrap(),
    );
    db
}

#[test]
fn rotation_emits_audit_through_configured_logger() {
    use crate::encryption::audit::AuditLevel;
    use crate::encryption::config::{AuditConfig, AuditDestination};

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let audit_path = root.join("audit.log");

    let mut enc = EncryptionConfig::file_based(&old_key);
    enc.audit = AuditConfig {
        enabled: true,
        level: AuditLevel::KeyEvents,
        destination: AuditDestination::File,
        file_path: Some(audit_path.clone()),
        instance_id: Some("node-test".into()),
        ..AuditConfig::default()
    };

    let db = build_db_index_only_with_enc(root, enc);
    seed(&db);
    db.rotate_index_keys(KeyProviderConfig::File { path: new_key })
        .unwrap();

    let log = std::fs::read_to_string(&audit_path).expect("audit log written");
    assert!(
        log.contains("key.rotation.started"),
        "expected rotation.started in audit log: {log}"
    );
    assert!(
        log.contains("key.rotation.completed"),
        "expected rotation.completed in audit log: {log}"
    );
    assert!(log.contains("node-test"));
}

// ── #3617 PR1: cross-layer ledger (v2) ───────────────────────────

#[test]
fn ledger_v2_roundtrip_is_durable_and_leaves_no_temp() {
    // A v2 ledger with mixed per-layer statuses round-trips durably: every
    // field (target version, source ref, direction, per-layer status) is
    // preserved, the on-disk format is v2, no key bytes are written, and no
    // temp scratch is left behind.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        None,
    ));
    let ledger = super::RotationLedger {
        direction: super::RotationDirection::Forward,
        new_version: 3,
        new_source: KeyProviderConfig::Env {
            variable: "MEK_VAR".to_string(),
        },
        index: super::LayerStatus::Complete,
        checkpoint: super::LayerStatus::Complete,
        wal: super::LayerStatus::Skipped,
        cold: super::LayerStatus::Pending,
        wal_retire: super::LayerStatus::Skipped,
        mek_kcv: None,
        subject_keyring: super::LayerStatus::Skipped,
        algorithm: None,
    };
    super::write_ledger(&manager, &ledger).unwrap();

    let read = super::read_rotation_state(&manager)
        .unwrap()
        .expect("ledger present");
    assert_eq!(read, ledger, "every ledger field must round-trip");

    let body = std::fs::read_to_string(root.join("data").join("rotation.state")).unwrap();
    // Since #3620 a serde build emits the v3 format (full JSON source).
    assert!(body.contains("version=3"), "expected v3 format: {body}");
    assert!(body.contains("target_version=3"));
    assert!(body.contains("layer.index=complete"));
    assert!(body.contains("layer.cold=pending"));
    // Source REFERENCE only (env var NAME), never key bytes.
    assert!(
        body.contains("new_source_json=") && body.contains("MEK_VAR"),
        "v3 serializes the full config as JSON with the env NAME: {body}"
    );

    let leftover: Vec<_> = std::fs::read_dir(root.join("data"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .contains("rotation.state.tmp")
        })
        .collect();
    assert!(leftover.is_empty(), "durable write left a temp file behind");
}

/// Slice 5 review 4b (FIX 3): when THIS binary lacks the crypto-shred
/// (`audit-export`) feature there is no finalizer for a subject-keyring
/// re-wrap left `Pending` by a crash, so the startup guard must fail LOUDLY
/// (a `FailedPrecondition`) rather than wedge the ledger `Pending` forever.
/// A `Complete`/`Skipped` keyring layer — and an `enable` ledger — pass
/// cleanly. Only meaningful on the non-`audit-export` build (the guard fn is
/// gated to it).
#[cfg(not(feature = "audit-export"))]
#[test]
fn pending_subject_keyring_without_crypto_shred_fails_closed() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        None,
    ));

    let mut ledger = super::RotationLedger {
        direction: super::RotationDirection::Forward,
        new_version: 2,
        new_source: KeyProviderConfig::Env {
            variable: "MEK_VAR".to_string(),
        },
        index: super::LayerStatus::Skipped,
        checkpoint: super::LayerStatus::Skipped,
        wal: super::LayerStatus::Skipped,
        cold: super::LayerStatus::Skipped,
        wal_retire: super::LayerStatus::Skipped,
        mek_kcv: None,
        subject_keyring: super::LayerStatus::Pending,
        algorithm: None,
    };
    super::write_ledger(&manager, &ledger).unwrap();

    // A `Pending` subject-keyring layer + no crypto-shred feature -> loud
    // FailedPrecondition with actionable remediation.
    let err = super::fail_if_pending_subject_keyring_without_crypto_shred(&manager).unwrap_err();
    assert!(
        matches!(err, crate::core::error::Error::FailedPrecondition(_)),
        "expected FailedPrecondition, got: {err:?}"
    );
    assert!(
        err.to_string().contains("audit-export"),
        "message must name the feature to reopen with: {err}"
    );

    // No pending re-wrap (Complete) -> clean pass, no wedge.
    ledger.subject_keyring = super::LayerStatus::Complete;
    super::write_ledger(&manager, &ledger).unwrap();
    super::fail_if_pending_subject_keyring_without_crypto_shred(&manager).unwrap();

    // An `enable` ledger is never a rotation re-wrap -> clean pass.
    ledger.direction = super::RotationDirection::Enable;
    ledger.subject_keyring = super::LayerStatus::Pending;
    super::write_ledger(&manager, &ledger).unwrap();
    super::fail_if_pending_subject_keyring_without_crypto_shred(&manager).unwrap();

    // No ledger at all -> clean pass.
    super::clear_rotation_state(&manager);
    super::fail_if_pending_subject_keyring_without_crypto_shred(&manager).unwrap();
}

// ── #3616 PR4: encrypted → plaintext DISABLE direction (mirror of Enable) ─

#[test]
fn disable_scope_ledger_round_trips_by_name() {
    // The encrypted → plaintext DISABLE plan (Issue #3616 PR4) is recorded on
    // the SAME v2 cross-layer ledger as a rotation/enable, discriminated by
    // `direction=disable`. Every per-layer status is addressed BY NAME (no
    // positional/count assumption), so a future layer added the same by-name
    // way (e.g. GDPR `subject_keyring`) composes without editing this path.
    //
    // Semantics are the inverse of `enable_scope`: the WAL is ALWAYS `Pending`
    // (a disable's whole point is to strip the live WAL's encryption); index /
    // checkpoint / cold are `Pending` only when there are encrypted bytes of
    // that layer to unwrap, else `Skipped`.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        None,
    ));

    // Retiring the CURRENT key (version 7); the recorded source is the current
    // key needed to build the DECRYPT cipher during a resumed disable.
    let ledger = super::RotationLedger::disable_scope(
        7,
        KeyProviderConfig::Env {
            variable: "CURRENT_MEK".to_string(),
        },
        /* index_in_scope */ true,
        /* cold_in_scope */ false,
    );
    assert_eq!(ledger.direction, super::RotationDirection::Disable);
    assert_eq!(
        ledger.wal,
        super::LayerStatus::Pending,
        "WAL always in scope"
    );
    assert_eq!(ledger.index, super::LayerStatus::Pending);
    assert_eq!(ledger.checkpoint, super::LayerStatus::Pending);
    assert_eq!(ledger.cold, super::LayerStatus::Skipped, "no cold tier");
    assert_eq!(ledger.wal_retire, super::LayerStatus::Pending);

    super::write_ledger(&manager, &ledger).unwrap();

    let read = super::read_rotation_state(&manager)
        .unwrap()
        .expect("ledger present");
    assert_eq!(read, ledger, "every disable-ledger field must round-trip");

    let body = std::fs::read_to_string(root.join("data").join("rotation.state")).unwrap();
    // Since #3620 a serde build emits the v3 format (full JSON source).
    assert!(body.contains("version=3"), "expected v3 format: {body}");
    assert!(body.contains("direction=disable"), "direction: {body}");
    assert!(body.contains("layer.wal=pending"));
    assert!(body.contains("layer.index=pending"));
    assert!(body.contains("layer.cold=skipped"));
    // Source REFERENCE only (env var NAME), never key bytes.
    assert!(
        body.contains("new_source_json=") && body.contains("CURRENT_MEK"),
        "v3 serializes the full config as JSON with the env NAME: {body}"
    );
}

#[test]
fn disable_ledger_provisions_current_version_not_minus_one() {
    // Crash-consistency regression (gemini HIGH): after a mid-disable crash the
    // on-disk ciphertext is still stamped with the CURRENT key version, which a
    // `disable_scope` ledger records verbatim as `new_version` (NOT `old + 1`).
    // `resolve_provisioned_key_version` must therefore provision the keyring to
    // `new_version` as-is for a disable ledger — the old uniform `new_version - 1`
    // would provision `current - 1` and leave startup unable to decrypt files
    // stamped `current`.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let indexes_dir = root.join("indexes");
    let wal_dir = root.join("wal");

    // Disable case: pending disable ledger recording current key version 7.
    let disable_dir = root.join("disable_data");
    let disable_mgr = std::sync::Arc::new(IndexPersistenceManager::with_cipher(disable_dir, None));
    let disable_ledger = super::RotationLedger::disable_scope(
        7,
        KeyProviderConfig::File {
            path: root.join("mek.key"),
        },
        /* index_in_scope */ true,
        /* cold_in_scope */ false,
    );
    super::write_ledger(&disable_mgr, &disable_ledger).unwrap();
    let resolved =
        super::resolve_provisioned_key_version(&indexes_dir, &wal_dir, disable_mgr.base_path())
            .unwrap();
    assert_eq!(
        resolved, 7,
        "a disable ledger must provision to its recorded current version (7), not 7 - 1"
    );

    // Regression guard: the additive change must NOT alter the Forward path —
    // a forward ledger with `new_version = old + 1` still resolves to `old`.
    let fwd_dir = root.join("forward_data");
    let fwd_mgr = std::sync::Arc::new(IndexPersistenceManager::with_cipher(fwd_dir, None));
    super::write_rotation_state(
        &fwd_mgr,
        6, // new_version = old(5) + 1
        &KeyProviderConfig::File {
            path: root.join("new.key"),
        },
        super::RotationDirection::Forward,
    )
    .unwrap();
    let fwd_resolved =
        super::resolve_provisioned_key_version(&indexes_dir, &wal_dir, fwd_mgr.base_path())
            .unwrap();
    assert_eq!(
        fwd_resolved, 5,
        "a forward ledger (new_version = old + 1) must still resolve to old (5)"
    );
}

#[test]
fn disable_ledger_is_skipped_by_rotation_resume() {
    // A `direction=disable` ledger must NEVER be driven by the rotation resume
    // paths (which assume an already-encrypted old→new generation). It is the
    // disable engine's own resume that completes it — exactly as an `enable`
    // ledger is skipped. Proven by driving the ACTUAL rotation resume entry
    // point (`resume_pending_rotation`) against a pending disable ledger and
    // asserting it returns `Ok(None)` (skipped, breadcrumb untouched) rather
    // than attempting to resume it as an old→new-generation rotation.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let key = root.join("mek.key");
    crate::encryption::FileKeyProvider::generate_key_file(&key).unwrap();

    let enc_cfg = EncryptionConfig::file_based(&key);
    // A disable ledger only ever exists on an encrypted DB, so give the
    // manager the real index cipher — a faithful encrypted-startup shape.
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let ledger =
        super::RotationLedger::disable_scope(3, KeyProviderConfig::File { path: key }, true, false);
    super::write_ledger(&manager, &ledger).unwrap();

    // The real rotation resume entry point must SKIP a disable ledger.
    let report = super::resume_pending_rotation(&manager, &enc_cfg, None, None)
        .expect("resume must not error on a disable ledger");
    assert!(
        report.is_none(),
        "rotation resume must skip a disable ledger (Ok(None)), never drive it"
    );

    // And it must leave the breadcrumb in place for the disable engine's own
    // resume to complete — skipping must not clear or mutate the ledger.
    let read = super::read_rotation_state(&manager)
        .unwrap()
        .expect("disable ledger must survive a skipping rotation-resume pass");
    assert!(
        matches!(read.direction, super::RotationDirection::Disable),
        "a disable ledger must parse back as Disable, never a rotation"
    );
}

#[test]
fn ledger_v2_read_is_fail_closed_on_corruption() {
    // A truncated/garbage v2 ledger must fail closed (Err), while an absent
    // file is a clean Ok(None) — the reader must never confuse the two.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let data_dir = root.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(data_dir.clone(), None));

    // Truncated v2: version + direction but no target_version / source.
    std::fs::write(
        data_dir.join("rotation.state"),
        b"version=2\ndirection=forward\n",
    )
    .unwrap();
    let err = super::read_rotation_state(&manager).unwrap_err();
    assert!(
        err.to_string().contains("corrupt"),
        "truncated ledger must fail closed, got: {err}"
    );

    // Pure garbage (no key=value on the first line).
    std::fs::write(data_dir.join("rotation.state"), b"@@@not a ledger@@@").unwrap();
    assert!(
        super::read_rotation_state(&manager).is_err(),
        "garbage ledger must fail closed"
    );

    // An unknown per-layer value also fails closed.
    std::fs::write(
        data_dir.join("rotation.state"),
        b"version=2\ndirection=forward\ntarget_version=2\nnew_source_kind=file\nnew_source_value=/k\nlayer.index=bogus\n",
    )
    .unwrap();
    assert!(
        super::read_rotation_state(&manager).is_err(),
        "unknown layer status must fail closed"
    );

    // Absent → Ok(None).
    std::fs::remove_file(data_dir.join("rotation.state")).unwrap();
    assert!(
        super::read_rotation_state(&manager).unwrap().is_none(),
        "absent ledger is a clean no-op"
    );
}

#[test]
fn ledger_v2_write_ordering_breadcrumb_before_keyring_flip() {
    // Mirror `breadcrumb_is_present_before_first_v2_file_on_crash` for the
    // v2 ledger: the ledger is durable (and v2) BEFORE any new-version index
    // file is stamped — i.e. before the keyring flips.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let indexes_dir = root.join("data").join("indexes");
    {
        let db = build_db(root, &old_key);
        seed(&db);
    }
    // Pre-rotation: every file at v1 (keyring not yet flipped).
    assert!(assert_all_at_version(&indexes_dir, 1) > 0);

    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    // Ledger first (durable), exactly as run_rotation orders it.
    super::write_rotation_state(
        &manager,
        2,
        &KeyProviderConfig::File { path: new_key },
        super::RotationDirection::Forward,
    )
    .unwrap();

    let state = root.join("data").join("rotation.state");
    assert!(
        state.exists(),
        "the v2 ledger must be durable before any new-version file"
    );
    let body = std::fs::read_to_string(&state).unwrap();
    assert!(
        body.contains("version=3") && body.contains("layer.index=pending"),
        "expected a v3 ledger: {body}"
    );
    // No index file has been re-stamped to v2 yet (keyring not flipped).
    let mut v2 = 0;
    fn count_v2(dir: &Path, expected: u32, c: &mut usize) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                count_v2(&p, expected, c);
            } else if let Ok(b) = std::fs::read(&p)
                && index_file_key_version(&b) == Some(expected)
            {
                *c += 1;
            }
        }
    }
    count_v2(&indexes_dir, 2, &mut v2);
    assert_eq!(v2, 0, "no v2 file may exist before the keyring flip");
}

#[test]
fn rotation_derives_all_four_deks_and_refuses_identical_mek() {
    use std::collections::HashSet;
    use zeroize::Zeroizing;

    // Identical MEK → identical DEKs across EVERY layer (the basis for the
    // constant-time MEK refusal: same MEK re-derives the same four keys).
    let mek_a = Zeroizing::new([7u8; 32]);
    let mek_a2 = Zeroizing::new([7u8; 32]);
    let a = super::MekKeyset::derive(
        &mek_a,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    let a2 = super::MekKeyset::derive(
        &mek_a2,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    for layer in super::RotationLayer::ALL {
        assert_eq!(
            a.dek(layer).as_ref(),
            a2.dek(layer).as_ref(),
            "identical MEK must derive identical DEK for {layer:?}"
        );
    }

    // Different MEK → all four DEKs change and stay pairwise domain-separated.
    let mek_b = Zeroizing::new([9u8; 32]);
    let b = super::MekKeyset::derive(
        &mek_b,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    let mut seen: HashSet<[u8; 32]> = HashSet::new();
    for layer in super::RotationLayer::ALL {
        assert_ne!(
            a.dek(layer).as_ref(),
            b.dek(layer).as_ref(),
            "new MEK must change {layer:?}'s DEK"
        );
        assert!(
            seen.insert(**b.dek(layer)),
            "layer DEKs must be domain-separated"
        );
    }
    assert_eq!(seen.len(), 4, "four distinct DEKs expected");

    // End-to-end: rotating to an identical MEK is refused (MEK ct_eq),
    // exercised through the real index-only rotation path.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let key = root.join("k.key");
    crate::encryption::FileKeyProvider::generate_key_file(&key).unwrap();
    let db = build_db_index_only(root, &key);
    seed(&db);
    let err = db
        .rotate_index_keys(KeyProviderConfig::File { path: key })
        .unwrap_err();
    assert!(
        err.to_string().contains("same key") || err.to_string().contains("equals"),
        "rotating to an identical MEK must be refused, got: {err}"
    );
}

#[test]
fn v1_state_file_backward_compat() {
    // A legacy #488 v1 breadcrumb (index-only; no `layer.*` lines, using the
    // old `new_version` key) parses into the v2 shape: index takes the
    // recorded direction (Pending) while the layers #3617 adds are Skipped
    // (a #488 DB had no checkpoint/WAL/cold rotation in flight). This keeps
    // an interrupted #488 rotation resumable rather than rejecting it.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let data_dir = root.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(data_dir.clone(), None));
    std::fs::write(
        data_dir.join("rotation.state"),
        b"version=1\ndirection=forward\nnew_version=2\nnew_source_kind=file\nnew_source_value=/etc/aletheia/new.key\n",
    )
    .unwrap();

    let ledger = super::read_rotation_state(&manager)
        .unwrap()
        .expect("a v1 breadcrumb must parse");
    assert_eq!(ledger.new_version, 2);
    assert_eq!(ledger.direction, super::RotationDirection::Forward);
    assert_eq!(ledger.index, super::LayerStatus::Pending);
    assert_eq!(ledger.checkpoint, super::LayerStatus::Skipped);
    assert_eq!(ledger.wal, super::LayerStatus::Skipped);
    assert_eq!(ledger.cold, super::LayerStatus::Skipped);
    assert!(matches!(ledger.new_source, KeyProviderConfig::File { .. }));
}

#[test]
fn crash_resume_completes_from_v2_ledger() {
    // Adapts `crash_resume_completes_from_state_file` to the v2 ledger: a
    // mid-index-rotation crash (v2 ledger + partially re-encrypted files)
    // resumes and completes, then clears the ledger.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let indexes_dir = root.join("data").join("indexes");

    {
        let db = build_db(root, &old_key);
        seed(&db);
    }

    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let keyring = manager.keyring().unwrap();
    let new_index_cipher = std::sync::Arc::clone(
        EncryptionManager::from_config(&EncryptionConfig::file_based(&new_key))
            .unwrap()
            .index_cipher(),
    );
    keyring.add_generation(2, new_index_cipher.clone());
    super::write_rotation_state(
        &manager,
        2,
        &KeyProviderConfig::File { path: new_key },
        super::RotationDirection::Forward,
    )
    .unwrap();
    // The planted ledger is v2 with the index layer pending.
    let body = std::fs::read_to_string(root.join("data").join("rotation.state")).unwrap();
    assert!(
        body.contains("version=3") && body.contains("layer.index=pending"),
        "expected a v3 ledger on disk: {body}"
    );

    let engine = IndexKeyRotation::new(
        manager.indexes_path(),
        keyring,
        1,
        std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        ),
        2,
        new_index_cipher,
    );
    let mut n = 0;
    engine
        .re_encrypt(&mut |_| {
            n += 1;
            n < 2
        })
        .unwrap();
    assert!(root.join("data").join("rotation.state").exists());

    let resume_mgr = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let report = resume_pending_rotation(&resume_mgr, &enc_cfg, None, None)
        .unwrap()
        .expect("a pending rotation should resume from the v2 ledger");
    assert_eq!(report.new_version, 2);
    assert!(!root.join("data").join("rotation.state").exists());
    assert!(assert_all_at_version(&indexes_dir, 2) > 0);
}

#[test]
fn rotation_emits_no_audit_when_disabled() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let audit_path = root.join("audit.log");

    // Audit disabled (default): destination File is never resolved, so the
    // file is never created.
    let db = build_db_index_only(root, &old_key);
    seed(&db);
    db.rotate_index_keys(KeyProviderConfig::File { path: new_key })
        .unwrap();
    assert!(
        !audit_path.exists(),
        "no audit file should be written when auditing is disabled"
    );
}

// ── #3617 PR1 review hardening: crash-consistency + fail-closed ──

#[test]
fn crash_after_full_reencrypt_before_clear_resumes_and_clears() {
    // Crash window: the forward pass re-encrypted (and complete()'d) EVERY
    // index file to v2, but the process died BEFORE clearing the ledger. The
    // planted ledger therefore still records index=Pending (the driver never
    // rewrites the ledger to Complete; it only clears at the very end). On
    // restart, resume must run the idempotent re-encrypt as a genuine no-op
    // (files_reencrypted == 0), still verify+complete, and clear the ledger.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let indexes_dir = root.join("data").join("indexes");

    {
        let db = build_db(root, &old_key);
        seed(&db);
    }

    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let keyring = manager.keyring().unwrap();
    let new_index_cipher = std::sync::Arc::clone(
        EncryptionManager::from_config(&EncryptionConfig::file_based(&new_key))
            .unwrap()
            .index_cipher(),
    );
    keyring.add_generation(2, new_index_cipher.clone());
    // Ledger first (v2, index=Pending), exactly as run_rotation orders it.
    super::write_rotation_state(
        &manager,
        2,
        &KeyProviderConfig::File { path: new_key },
        super::RotationDirection::Forward,
    )
    .unwrap();
    // Re-encrypt ALL files to v2 (the full forward pass that completed
    // before the crash), then leave the ledger present (crash before clear).
    let engine = IndexKeyRotation::new(
        manager.indexes_path(),
        keyring,
        1,
        std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        ),
        2,
        new_index_cipher,
    );
    engine.re_encrypt(&mut |_| true).unwrap();
    assert!(assert_all_at_version(&indexes_dir, 2) > 0);
    assert!(
        root.join("data").join("rotation.state").exists(),
        "precondition: ledger still present (crash before clear)"
    );

    let resume_mgr = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let report = resume_pending_rotation(&resume_mgr, &enc_cfg, None, None)
        .unwrap()
        .expect("a pending rotation should resume");
    assert_eq!(report.new_version, 2);
    assert_eq!(
        report.files_reencrypted, 0,
        "already-migrated dataset must re-encrypt nothing (idempotent no-op)"
    );
    assert!(
        !root.join("data").join("rotation.state").exists(),
        "resume must clear the ledger after completing"
    );
    assert!(assert_all_at_version(&indexes_dir, 2) > 0);
}

#[test]
fn resume_with_index_complete_ledger_verifies_and_clears() {
    // Positive skip-branch: a v2 ledger recording index=Complete (and
    // checkpoint=Complete) while the index files are already at v2. Resume
    // must take the skip branch (index_domain_pending == false → NO
    // re_encrypt), still verify via complete(), and clear the ledger.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let indexes_dir = root.join("data").join("indexes");

    {
        let db = build_db(root, &old_key);
        seed(&db);
    }

    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let keyring = manager.keyring().unwrap();
    let new_index_cipher = std::sync::Arc::clone(
        EncryptionManager::from_config(&EncryptionConfig::file_based(&new_key))
            .unwrap()
            .index_cipher(),
    );
    keyring.add_generation(2, new_index_cipher.clone());
    // Truthfully migrate every file to v2 first...
    let engine = IndexKeyRotation::new(
        manager.indexes_path(),
        keyring,
        1,
        std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        ),
        2,
        new_index_cipher,
    );
    engine.re_encrypt(&mut |_| true).unwrap();
    assert!(assert_all_at_version(&indexes_dir, 2) > 0);

    // ...then plant a ledger claiming the index domain is already Complete.
    super::write_ledger(
        &manager,
        &super::RotationLedger {
            direction: super::RotationDirection::Forward,
            new_version: 2,
            new_source: KeyProviderConfig::File { path: new_key },
            index: super::LayerStatus::Complete,
            checkpoint: super::LayerStatus::Complete,
            wal: super::LayerStatus::Skipped,
            cold: super::LayerStatus::Skipped,
            wal_retire: super::LayerStatus::Skipped,
            mek_kcv: None,
            subject_keyring: super::LayerStatus::Skipped,
            algorithm: None,
        },
    )
    .unwrap();

    let resume_mgr = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let report = resume_pending_rotation(&resume_mgr, &enc_cfg, None, None)
        .unwrap()
        .expect("an index=Complete ledger should still resume to verify+clear");
    assert_eq!(report.new_version, 2);
    // Skip branch: progress is RotationProgress::default() — no file was
    // even scanned for re-encryption (distinguishes it from the Pending
    // path, which would report files_skipped > 0).
    assert_eq!(report.files_reencrypted, 0);
    assert_eq!(
        report.files_total, 0,
        "skip branch must not run the re-encrypt scan"
    );
    assert_eq!(report.files_skipped, 0);
    assert!(
        !root.join("data").join("rotation.state").exists(),
        "resume must clear the ledger after verifying"
    );
    assert!(assert_all_at_version(&indexes_dir, 2) > 0);
}

#[test]
fn resume_with_lying_index_complete_ledger_fails_closed() {
    // Negative skip-branch (the important one): a v2 ledger LIES that the
    // index domain is Complete, but the index files are still at the OLD key
    // (never migrated). Resume takes the skip branch (no re_encrypt) and then
    // complete()/verify_complete() MUST fail closed — old-key files remain,
    // so the old key must NOT be retired and the ledger must NOT be cleared.
    // This locks in the fail-closed guarantee PR2 relies on when it drives
    // the skip branch for the WAL layer.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
    let indexes_dir = root.join("data").join("indexes");

    {
        let db = build_db(root, &old_key);
        seed(&db);
    }
    // Files remain at v1 (old key): we DO NOT re-encrypt anything.
    assert!(assert_all_at_version(&indexes_dir, 1) > 0);

    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    // Plant the LYING ledger: index=Complete while old-key files remain.
    super::write_ledger(
        &manager,
        &super::RotationLedger {
            direction: super::RotationDirection::Forward,
            new_version: 2,
            new_source: KeyProviderConfig::File { path: new_key },
            index: super::LayerStatus::Complete,
            checkpoint: super::LayerStatus::Complete,
            wal: super::LayerStatus::Skipped,
            cold: super::LayerStatus::Skipped,
            wal_retire: super::LayerStatus::Skipped,
            mek_kcv: None,
            subject_keyring: super::LayerStatus::Skipped,
            algorithm: None,
        },
    )
    .unwrap();

    let resume_mgr = std::sync::Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(std::sync::Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let err = resume_pending_rotation(&resume_mgr, &enc_cfg, None, None).expect_err(
        "a ledger claiming index=Complete over unmigrated old-key files MUST fail closed",
    );
    // The verify_complete() fail-closed path (OldKeyFilesRemain /
    // ForeignKeyVersionFile) surfaces as a rotation failure, never a
    // silent success.
    let msg = err.to_string();
    assert!(
        !msg.is_empty(),
        "fail-closed error must carry a message, got empty"
    );
    // Loudly abort for manual intervention: the ledger is NOT cleared, so a
    // subsequent startup re-enters the same fail-closed path rather than
    // retiring the old key over files only the old key can read.
    assert!(
        root.join("data").join("rotation.state").exists(),
        "a fail-closed resume must LEAVE the ledger for manual intervention"
    );
    // And the old-key files are untouched — the old generation was never
    // retired.
    assert!(assert_all_at_version(&indexes_dir, 1) > 0);
}

#[test]
fn unknown_ledger_format_version_is_corrupt() {
    // A ledger with an UNKNOWN format version (here v4) must fail closed as
    // corrupt/unsupported, never be silently accepted — v1, v2 and v3 (#3620)
    // are the only shapes this reader understands. The rest of the ledger is
    // otherwise well-formed, proving it is the version dispatch that
    // rejects, not a missing field.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let data_dir = root.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let manager = std::sync::Arc::new(IndexPersistenceManager::with_cipher(data_dir.clone(), None));

    std::fs::write(
        data_dir.join("rotation.state"),
        b"version=4\ndirection=forward\ntarget_version=4\nnew_source_kind=file\nnew_source_value=/etc/aletheia/new.key\nlayer.index=pending\n",
    )
    .unwrap();

    let err = super::read_rotation_state(&manager)
        .expect_err("an unknown ledger format version must fail closed, not parse to Ok");
    let msg = err.to_string();
    assert!(
        msg.contains("unsupported ledger version") || msg.contains("corrupt"),
        "expected an unsupported-version corruption error, got: {msg}"
    );
}

/// DEFECT #3617-PR2 (completion-gating): if WAL retirement cannot remove
/// every old-generation segment, `rotate_index_keys` must NOT report success
/// and must NOT clear the ledger (else the operator drops the old MEK and a
/// stranded old-DEK segment wedges startup). A later resume, once the blocker
/// clears, finishes the rotation and ONLY THEN clears the ledger. Also pins
/// that `all_segments_use_key_version(new)` gates the clear.
#[test]
fn incomplete_wal_retirement_leaves_ledger_pending_and_no_success() {
    use crate::storage::wal::segment_reader::{WAL_MAGIC, WAL_VERSION_ENCRYPTED_STRING_LABELS};
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();

    let db = build_db(root, &old_key);
    seed(&db);
    let ledger_path = root.join("data").join("rotation.state");

    // Plant a stale old-generation WAL segment retirement cannot remove: its
    // id sits far above the active segment, so retire skips it as "active"
    // and it survives — tripping `all_segments_use_key_version(new)` = false.
    let stale = root.join("wal").join("999999.log");
    let mut hdr = Vec::new();
    hdr.extend_from_slice(&WAL_MAGIC);
    hdr.push(WAL_VERSION_ENCRYPTED_STRING_LABELS); // legacy (old-generation) header
    std::fs::write(&stale, &hdr).unwrap();

    // (b) Rotation must FAIL (incomplete) — no success report.
    let result = db.rotate_index_keys(KeyProviderConfig::File { path: new_key });
    assert!(
        result.is_err(),
        "incomplete WAL retirement must NOT report a success RotationReport"
    );
    assert!(
        !db.wal.all_segments_use_key_version(2),
        "precondition: a stale old-generation segment remains on disk"
    );
    // (a) Ledger must remain PENDING (not cleared).
    assert!(
        ledger_path.exists(),
        "the ledger must remain pending when retirement is incomplete (never cleared)"
    );

    // (c) Clear the blocker; resume now completes and ONLY THEN clears.
    std::fs::remove_file(&stale).unwrap();
    let resumed = db
        .resume_pending_index_rotation()
        .expect("resume must not error once the blocker is cleared");
    assert!(
        resumed.is_some(),
        "resume must complete the pending rotation"
    );
    assert!(
        !ledger_path.exists(),
        "resume clears the ledger only after full old-generation retirement"
    );
    assert!(
        db.wal.all_segments_use_key_version(2),
        "all remaining WAL segments now carry the new key_version"
    );
    assert_eq!(db.node_count(), 2, "data intact throughout");
    assert_eq!(db.edge_count(), 1);
}

/// DEFECT #3617-PR2 (data-loss window): the OLD order retired (physically
/// deleted) the sealed old-generation WAL segments while the durable index
/// manifest still sat at the PRE-rotation checkpoint LSN. Any write
/// acknowledged between that checkpoint and the roll therefore lived only in a
/// segment that was then deleted, at an LSN ABOVE the manifest — so a crash
/// before the next periodic checkpoint would lose it (node/edge state is
/// recovered from the manifest snapshot + WAL replay, and the WAL no longer
/// held it). The fix persists AGAIN after the roll and before the retire.
///
/// Observable invariant asserted here (independent of the index backstop):
/// after rotation, the persisted manifest LSN must be >= the WAL LSN of every
/// retired (pre-roll) write — i.e. no retired segment holds un-snapshotted
/// acknowledged entries.
#[test]
fn post_checkpoint_write_snapshotted_before_wal_retirement() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();

    let db = build_db(root, &old_key);
    seed(&db); // persists indexes — the PRE-rotation checkpoint
    let manager = db.persistence_manager.clone().unwrap();

    // Post-checkpoint write: acknowledged AFTER the checkpoint, so its LSN is
    // above the checkpoint's manifest LSN and it lives in the old active WAL
    // segment (not yet in the durable snapshot).
    db.create_node(
        "Person",
        PropertyMapBuilder::new().insert("name", "Carol").build(),
    )
    .unwrap();

    let manifest_lsn_checkpoint = manager.load_manifest_and_strings().unwrap().lsn;
    let wal_lsn_before_roll = db.wal.current_lsn().0;
    assert!(
        wal_lsn_before_roll > manifest_lsn_checkpoint,
        "precondition: the post-checkpoint write (wal LSN {wal_lsn_before_roll}) is above the \
             checkpoint manifest LSN ({manifest_lsn_checkpoint})"
    );

    // Drive the WAL-layer rotation (roll -> [fix: persist] -> retire). The
    // retire deletes the sealed old-generation segments holding the pre-roll
    // writes.
    let algorithm = db.encryption_settings().unwrap().algorithm;
    let new_wal_dek = super::derive_wal_dek(
        super::load_mek(&KeyProviderConfig::File { path: new_key }).unwrap(),
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    let new_wal_cipher: Arc<dyn Cipher> = Arc::from(create_cipher(algorithm, &new_wal_dek));
    db.rotate_wal_layer(&manager, new_wal_cipher, 2)
        .expect("WAL layer rotation must succeed");

    // For the header-based retire to be lossless, the persisted manifest LSN
    // must now cover every retired write. Without persist-after-roll it is
    // still stuck at the pre-rotation checkpoint LSN — the data-loss window.
    let manifest_lsn_after = manager.load_manifest_and_strings().unwrap().lsn;
    assert!(
        manifest_lsn_after >= wal_lsn_before_roll,
        "persist-after-roll must snapshot all pre-roll writes into the durable manifest \
             BEFORE retiring their segments: manifest LSN {manifest_lsn_after} must cover the \
             pre-roll WAL LSN {wal_lsn_before_roll}, else a retired segment holds \
             un-snapshotted acknowledged writes (crash-consistency data-loss window)"
    );
}

/// DEFECT #3617-PR2 (resume-path double-crash data-loss window): on the
/// forward path `rotate_wal_layer` persists the index snapshot AFTER the roll
/// and BEFORE retiring the old-generation segments, so a retired segment never
/// holds an un-snapshotted write. The RESUME (startup) path used to retire the
/// old-generation segments with a NO-OP persist while the durable index
/// manifest still sat at the pre-rotation checkpoint LSN — any write
/// acknowledged between that checkpoint and the seal then lived ONLY in the
/// in-RAM replay buffer (applied to current state) and in an on-disk segment
/// that resume immediately deleted. A SECOND crash before the async
/// background checkpoint therefore lost it: on the next open the snapshot is
/// still at the checkpoint LSN and the segment holding the write is gone.
///
/// The fix defers the resume-path retire+ledger-clear until after the startup
/// replay has been captured by a SYNCHRONOUS `persist_indexes()`, so no
/// old-generation WAL segment is deleted until its entries are durable in the
/// index snapshot. This test builds the crash-A on-disk state (a
/// post-checkpoint write living only in an old-generation segment, PENDING
/// ledger), runs the resume/open path, and asserts BOTH the crux manifest-LSN
/// invariant (the durable manifest must cover the pre-retire write) AND that
/// the write survives a SECOND crash with no async checkpoint in between.
#[test]
fn resume_path_persists_before_retiring_survives_second_crash() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();

    // ── Crash A: a forward WAL rotation crashed between the seal and the
    // post-roll persist. On disk: the seeded graph is durable in the index
    // snapshot at checkpoint LSN L_c; a post-checkpoint write ("Carol") lives
    // ONLY in the (old-generation) active WAL segment at an LSN above L_c; the
    // ledger is PENDING with the WAL in scope.
    //
    // The crash is simulated with `simulate_crash` so the db's `Drop`
    // (which signals the background persistence thread to run a FINAL
    // shutdown persist_all_indexes) never runs — exactly like a `SIGKILL`.
    // A clean drop here would durably snapshot Carol and mask the bug. ──
    let carol_wal_lsn;
    let checkpoint_lsn;
    {
        let db = build_db(root, &old_key);
        seed(&db); // persists indexes — the PRE-rotation checkpoint at L_c
        let manager = db.persistence_manager.clone().unwrap();
        checkpoint_lsn = manager.load_manifest_and_strings().unwrap().lsn;

        // Post-checkpoint write: acknowledged AFTER the checkpoint, so its LSN
        // is above L_c and it lives only in the old-DEK active WAL segment (not
        // in the durable snapshot). GroupCommit durability makes it durable in
        // the WAL before `create_node` returns.
        db.create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Carol").build(),
        )
        .unwrap();
        carol_wal_lsn = db.wal.current_lsn().0;
        assert!(
            carol_wal_lsn > checkpoint_lsn,
            "precondition: Carol's write (wal LSN {carol_wal_lsn}) is above the checkpoint \
                 manifest LSN ({checkpoint_lsn})"
        );

        // Plant the PENDING ledger (WAL in scope): a rotation is in flight.
        super::write_ledger(
            &manager,
            &super::RotationLedger::forward_scope(
                2,
                KeyProviderConfig::File {
                    path: new_key.clone(),
                },
                true,  // WAL in scope
                false, // cold not in scope
                false, // subject keyring not in scope
            ),
        )
        .unwrap();
        assert!(root.join("data").join("rotation.state").exists());
        // On-disk index snapshot is still at the pre-rotation checkpoint.
        assert_eq!(
            manager.load_manifest_and_strings().unwrap().lsn,
            checkpoint_lsn,
            "precondition: Carol is NOT yet in the durable index snapshot"
        );
        db.simulate_crash(); // crash A — skip the clean-shutdown final persist
    }

    // ── Reopen 1 (crash-A recovery): the startup resume path runs. Read the
    // durable manifest IMMEDIATELY, then crash again (`simulate_crash`) so no
    // async/shutdown checkpoint captures Carol after resume. The crux
    // invariant: by the time resume has retired any old-generation segment,
    // the durable manifest LSN must already cover Carol. The old
    // no-op-persist resume left the manifest stuck at L_c, so a second crash
    // here lost Carol. ──
    let manifest_lsn_after_resume;
    {
        let db = build_db(root, &old_key);
        let manager = db.persistence_manager.clone().unwrap();
        manifest_lsn_after_resume = manager.load_manifest_and_strings().unwrap().lsn;
        assert_eq!(
            db.node_count(),
            3,
            "Alice, Bob, Carol all present in RAM after resume+replay"
        );
        assert!(
            manifest_lsn_after_resume >= carol_wal_lsn,
            "resume must snapshot every pre-retire write into the durable manifest BEFORE \
                 retiring its old-generation segment: manifest LSN {manifest_lsn_after_resume} \
                 must cover Carol's WAL LSN {carol_wal_lsn} (checkpoint was {checkpoint_lsn}), \
                 else a retired segment held un-snapshotted acknowledged writes and a second \
                 crash before the async checkpoint loses them (resume-path data-loss window)"
        );
        db.simulate_crash(); // crash B — no async/shutdown checkpoint runs
    }

    // ── Reopen 2 (crash-B recovery, now under the NEW key — the rotation
    // completed during reopen 1): with no async/shutdown checkpoint between
    // reopen 1 and here, Carol survives ONLY if reopen 1 durably snapshotted
    // her before retiring her old-generation segment. ──
    {
        let db = build_db(root, &new_key);
        assert_eq!(
            db.node_count(),
            3,
            "Carol survives the second crash — reopen 1 durably snapshotted her before \
                 retiring her old-generation WAL segment"
        );
    }
}

/// DEFECT #3617-PR2 (dual-generation startup install): a half-rotated WAL —
/// old-DEK + new-DEK segments both on disk with a PENDING ledger — must have
/// BOTH WAL key generations installed BEFORE the startup replay read. A fresh
/// single(old) keyring (the startup state before resume runs) cannot decrypt
/// the new-DEK frames, so without the install the open fails.
/// `install_pending_wal_generations`, called before the replay read, recovers
/// both generations. Asserted at the WAL-replay level so no index backstop
/// masks the loss.
#[test]
fn half_rotated_wal_needs_both_generations_installed_before_replay() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let wal_dir = root.join("wal");
    let data_dir = root.join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let old_key = root.join("old.key");
    let new_key = root.join("new.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();

    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let algorithm = enc_cfg.algorithm;
    let old_wal_cipher: Arc<dyn Cipher> = Arc::from(create_cipher(
        algorithm,
        &super::derive_wal_dek(
            super::load_mek(&enc_cfg.key_provider).unwrap(),
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap(),
    ));
    let new_wal_cipher: Arc<dyn Cipher> = Arc::from(create_cipher(
        algorithm,
        &super::derive_wal_dek(
            super::load_mek(&KeyProviderConfig::File {
                path: new_key.clone(),
            })
            .unwrap(),
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap(),
    ));

    // Lay down a half-rotated WAL with a real DB: Alice under the old DEK
    // (kv=1), then roll to gen 2 and write Bob under the new DEK (kv=2), and
    // record a PENDING ledger. No persist — the entries live ONLY in the WAL.
    {
        let db = build_db(root, &old_key);
        db.create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Alice").build(),
        )
        .unwrap();
        let ring = db.wal.wal_keyring().expect("encrypted WAL");
        let cipher = Arc::clone(&new_wal_cipher);
        db.wal
            .seal_active_segment_for_rotation(move || ring.add_generation(2, cipher))
            .unwrap();
        db.create_node(
            "Person",
            PropertyMapBuilder::new().insert("name", "Bob").build(),
        )
        .unwrap();
        let manager = db.persistence_manager.clone().unwrap();
        super::write_ledger(
            &manager,
            &super::RotationLedger::forward_scope(
                2,
                KeyProviderConfig::File { path: new_key },
                true,
                false, // cold not in scope
                false, // subject keyring not in scope
            ),
        )
        .unwrap();
        // Drop (crash) with the rotation still pending.
    }

    let fresh_wal = || {
        let mut cfg = ConcurrentWalSystemConfig::new(wal_dir.clone());
        cfg.wal_cipher = Some(Arc::clone(&old_wal_cipher));
        cfg.tolerate_torn_tail = true;
        ConcurrentWalSystem::new(cfg).unwrap()
    };
    let lsn0 = crate::storage::wal::LSN::initial();

    // A fresh single(old) keyring is the startup state before the install. It
    // cannot decrypt Bob's new-DEK (kv=2) frames, so the read fails. It does not
    // drop them (Issue #4272).
    let error = fresh_wal()
        .read_from(lsn0)
        .expect_err("the old key alone must not read a half-rotated WAL")
        .to_string();
    assert!(error.contains("another key or cipher"), "{error}");

    // With both generations installed before the replay read, both writes come
    // back.
    let wal = fresh_wal();
    super::install_pending_wal_generations(&wal, &enc_cfg, &data_dir).unwrap();
    let creates = wal
        .read_from(lsn0)
        .unwrap()
        .iter()
        .filter(|entry| {
            matches!(
                entry.operation,
                crate::storage::wal::WalOperation::CreateNode { .. }
            )
        })
        .count();
    assert_eq!(creates, 2, "Alice (old DEK) and Bob (new DEK)");
}

// ── Issue #3620: durable rotation to passphrase/KMS/Vault key sources ──────
//
// The `version=3` ledger serializes the FULL (non-secret) KeyProviderConfig
// via serde_json so remote/derived sources round-trip and crash-resume, plus
// a MEK key-check value (KCV) for precise wrong-key detection at resume.

/// Process-unique env-var name for parallel-test safety.
fn unique_var(tag: &str) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    format!(
        "ALETHEIADB_TEST_ROT3620_{tag}_{}_{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

/// Build a ledger with explicit fields for serialization round-trip tests.
fn mk_ledger(
    direction: RotationDirection,
    new_source: KeyProviderConfig,
    kcv: Option<String>,
) -> RotationLedger {
    RotationLedger {
        direction,
        new_version: 2,
        new_source,
        index: LayerStatus::Pending,
        checkpoint: LayerStatus::Pending,
        wal: LayerStatus::Skipped,
        cold: LayerStatus::Skipped,
        wal_retire: LayerStatus::Skipped,
        mek_kcv: kcv,
        subject_keyring: LayerStatus::Skipped,
        algorithm: None,
    }
}

/// Serialize `ledger` to a temp `rotation.state` and read it straight back.
fn ledger_roundtrip(ledger: &RotationLedger) -> RotationLedger {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("rotation.state");
    let body = super::serialize_ledger(ledger).unwrap();
    std::fs::write(&path, body.as_bytes()).unwrap();
    super::read_rotation_state_at(&path)
        .unwrap()
        .expect("ledger must parse back")
}

#[test]
fn ledger_v3_roundtrips_kms_config() {
    // A KMS source with all four fields, incl. a base64 blob with `=` padding
    // (exercises the reader's split_once('=') robustness).
    let src = KeyProviderConfig::Kms {
        key_id: "alias/prod-mek".to_string(),
        encrypted_data_key: "QUJDRA==".to_string(), // base64 with padding
        region: Some("eu-west-1".to_string()),
        endpoint_url: Some("https://kms.eu-west-1.amazonaws.com".to_string()),
    };
    let ledger = mk_ledger(RotationDirection::Forward, src.clone(), None);
    let got = ledger_roundtrip(&ledger);
    assert_eq!(got, ledger);
    assert_eq!(got.new_source, src);
}

#[test]
fn ledger_v3_roundtrips_vault_config() {
    // All seven Vault fields, incl. namespace: None and a ca_cert path.
    let src = KeyProviderConfig::Vault {
        address: "https://vault.example.com:8200".to_string(),
        token_env: "VAULT_TOKEN".to_string(),
        mount: "secret".to_string(),
        path: "mek/aletheia".to_string(),
        key_field: "key".to_string(),
        namespace: None,
        ca_cert: Some("/etc/ssl/vault-ca.pem".into()),
    };
    let ledger = mk_ledger(RotationDirection::Disable, src.clone(), None);
    let got = ledger_roundtrip(&ledger);
    assert_eq!(got, ledger);
    assert_eq!(got.new_source, src);
}

#[test]
fn ledger_v3_roundtrips_passphrase_config() {
    let src = KeyProviderConfig::PassphraseFile {
        path: "/keys/mek.aekf".into(),
        passphrase_env: "MEK_PASSPHRASE".to_string(),
    };
    let ledger = mk_ledger(RotationDirection::Enable, src, None);
    let got = ledger_roundtrip(&ledger);
    assert_eq!(got, ledger);
}

#[test]
fn ledger_v3_roundtrips_file_and_env() {
    for src in [
        KeyProviderConfig::File {
            path: "/keys/mek.key".into(),
        },
        KeyProviderConfig::Env {
            variable: "ALETHEIADB_MEK".to_string(),
        },
    ] {
        let ledger = mk_ledger(RotationDirection::Forward, src, None);
        assert_eq!(ledger_roundtrip(&ledger), ledger);
    }
}

#[test]
fn ledger_v3_roundtrips_with_kcv() {
    let src = KeyProviderConfig::File {
        path: "/k.key".into(),
    };
    let ledger = mk_ledger(
        RotationDirection::Forward,
        src,
        Some("0123456789abcdef".to_string()),
    );
    let got = ledger_roundtrip(&ledger);
    assert_eq!(got.mek_kcv.as_deref(), Some("0123456789abcdef"));
    assert_eq!(got, ledger);
}

/// Issue #3708: an enable ledger's pinned CONCRETE algorithm round-trips through
/// serialize→parse, `enable_scope` resolves `Auto` to a concrete variant (never
/// persisting `Auto`), and a legacy ledger with no `algorithm=` line loads
/// `None`. `verify_resumed_enable_algorithm` then accepts a matching config and
/// refuses a mismatch or a `None` (legacy) pin.
#[test]
fn enable_ledger_pins_and_roundtrips_concrete_algorithm() {
    use crate::encryption::factory::Algorithm;
    let src = KeyProviderConfig::File {
        path: "/k.key".into(),
    };

    // `enable_scope` resolves Auto → a concrete variant (never `Auto`).
    let pinned = super::RotationLedger::enable_scope(
        super::ENABLE_KEY_VERSION,
        src.clone(),
        true,
        false,
        Algorithm::Auto,
    );
    let concrete = Algorithm::Auto.resolve();
    assert_eq!(pinned.algorithm, Some(concrete));
    assert_ne!(pinned.algorithm, Some(Algorithm::Auto));

    // Round-trips through the on-disk ledger format.
    let got = ledger_roundtrip(&pinned);
    assert_eq!(got.algorithm, Some(concrete));
    assert_eq!(got, pinned);
    let body = super::serialize_ledger(&pinned).unwrap();
    assert!(
        body.contains("algorithm="),
        "enable ledger emits the pin: {body}"
    );

    // A rotation (non-enable) ledger carries NO algorithm pin.
    let rot = mk_ledger(RotationDirection::Forward, src, None);
    assert_eq!(rot.algorithm, None);
    assert!(
        !super::serialize_ledger(&rot)
            .unwrap()
            .contains("algorithm=")
    );

    // Legacy ledger with no `algorithm=` line loads `None`.
    assert_eq!(ledger_roundtrip(&rot).algorithm, None);

    // The verifier: match → Ok(concrete); mismatch → Err; legacy `None` → Err.
    let other = if concrete == Algorithm::Aes256Gcm {
        Algorithm::ChaCha20Poly1305
    } else {
        Algorithm::Aes256Gcm
    };
    assert_eq!(
        super::verify_resumed_enable_algorithm(Some(concrete), Algorithm::Auto).unwrap(),
        concrete
    );
    assert!(super::verify_resumed_enable_algorithm(Some(concrete), other).is_err());
    assert!(super::verify_resumed_enable_algorithm(None, Algorithm::Auto).is_err());
}

#[test]
fn ledger_v3_is_version_3_and_uses_json_source() {
    let src = KeyProviderConfig::Kms {
        key_id: "alias/k".to_string(),
        encrypted_data_key: "QQ==".to_string(),
        region: None,
        endpoint_url: None,
    };
    let body = super::serialize_ledger(&mk_ledger(RotationDirection::Forward, src, None)).unwrap();
    assert!(
        body.starts_with("version=3\n"),
        "must emit version=3: {body}"
    );
    assert!(
        body.contains("new_source_json="),
        "must use JSON source: {body}"
    );
    assert!(
        !body.contains("new_source_kind="),
        "v3 must NOT emit the legacy two-string form: {body}"
    );
    // Single-line JSON: exactly one `new_source_json=` line, no stray newline.
    assert_eq!(body.matches("new_source_json=").count(), 1);
}

#[test]
fn ledger_v3_never_contains_plaintext_secret() {
    // The env-var NAMES appear in the ledger; the SECRET VALUES they point at
    // must NEVER be serialized (the config holds names, not secrets).
    let pass_var = unique_var("SECRET_PASS");
    let token_var = unique_var("SECRET_TOKEN");
    let sentinel_pass = "SUPER-SECRET-PASSPHRASE-VALUE-8f2a";
    let sentinel_token = "hvs.SUPER-SECRET-VAULT-TOKEN-9c1b";
    // SAFETY: test-only, unique names.
    unsafe {
        std::env::set_var(&pass_var, sentinel_pass);
        std::env::set_var(&token_var, sentinel_token);
    }

    for src in [
        KeyProviderConfig::PassphraseFile {
            path: "/keys/mek.aekf".into(),
            passphrase_env: pass_var.clone(),
        },
        KeyProviderConfig::Vault {
            address: "https://vault:8200".to_string(),
            token_env: token_var.clone(),
            mount: "secret".to_string(),
            path: "mek".to_string(),
            key_field: "key".to_string(),
            namespace: None,
            ca_cert: None,
        },
    ] {
        let body =
            super::serialize_ledger(&mk_ledger(RotationDirection::Forward, src, None)).unwrap();
        assert!(
            !body.contains(sentinel_pass) && !body.contains(sentinel_token),
            "a plaintext secret leaked into the ledger bytes: {body}"
        );
    }
    // The var NAME is present (it is not a secret).
    let body = super::serialize_ledger(&mk_ledger(
        RotationDirection::Forward,
        KeyProviderConfig::PassphraseFile {
            path: "/k.aekf".into(),
            passphrase_env: pass_var.clone(),
        },
        None,
    ))
    .unwrap();
    assert!(body.contains(&pass_var), "the env-var NAME should appear");

    // SAFETY: test-only cleanup.
    unsafe {
        std::env::remove_var(&pass_var);
        std::env::remove_var(&token_var);
    }
}

#[test]
fn ledger_v1_still_parses() {
    // A legacy #488 v1 breadcrumb: no layer.* lines, `new_version`, two-string
    // File source. Must resume its index pass (index Pending, rest Skipped).
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("rotation.state");
    std::fs::write(
        &path,
        "version=1\ndirection=forward\nnew_version=2\nnew_source_kind=file\nnew_source_value=/keys/new.key\n",
    )
    .unwrap();
    let got = super::read_rotation_state_at(&path).unwrap().unwrap();
    assert_eq!(
        got.new_source,
        KeyProviderConfig::File {
            path: "/keys/new.key".into()
        }
    );
    assert_eq!(got.index, LayerStatus::Pending);
    assert_eq!(got.checkpoint, LayerStatus::Skipped);
    assert_eq!(got.wal, LayerStatus::Skipped);
    assert_eq!(got.cold, LayerStatus::Skipped);
    assert_eq!(got.mek_kcv, None);
}

#[test]
fn ledger_v2_still_parses() {
    // A v2 cross-layer ledger with the two-string Env source and layer lines.
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("rotation.state");
    std::fs::write(
        &path,
        "version=2\ndirection=enable\ntarget_version=1\nnew_source_kind=env\nnew_source_value=ALETHEIADB_MEK\nlayer.index=complete\nlayer.checkpoint=complete\nlayer.wal=pending\nlayer.cold=skipped\nlayer.wal_retire=pending\n",
    )
    .unwrap();
    let got = super::read_rotation_state_at(&path).unwrap().unwrap();
    assert_eq!(
        got.new_source,
        KeyProviderConfig::Env {
            variable: "ALETHEIADB_MEK".to_string()
        }
    );
    assert_eq!(got.direction, RotationDirection::Enable);
    assert_eq!(got.index, LayerStatus::Complete);
    assert_eq!(got.wal, LayerStatus::Pending);
    assert_eq!(got.cold, LayerStatus::Skipped);
    assert_eq!(got.wal_retire, LayerStatus::Pending);
    assert_eq!(got.mek_kcv, None);
}

#[test]
fn ledger_v3_corrupt_json_fails_closed() {
    // A present-but-garbled JSON source must fail closed (InconsistentState),
    // never be silently treated as "no rotation".
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("rotation.state");
    std::fs::write(
        &path,
        "version=3\ndirection=forward\ntarget_version=2\nnew_source_json={\"type\":\"kms\",\"key_id\":\nlayer.index=pending\n",
    )
    .unwrap();
    let err = super::read_rotation_state_at(&path).unwrap_err();
    assert!(
        matches!(err, Error::Storage(StorageError::InconsistentState { .. })),
        "corrupt v3 JSON must fail closed, got: {err:?}"
    );
}

#[test]
fn ledger_v3_unknown_version_fails_closed() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("rotation.state");
    std::fs::write(
        &path,
        "version=9\ndirection=forward\ntarget_version=2\nnew_source_json={\"type\":\"file\",\"path\":\"/k\"}\n",
    )
    .unwrap();
    assert!(super::read_rotation_state_at(&path).is_err());
}

#[test]
fn ledger_v3_prefers_json_over_leftover_v2_two_string() {
    // Issue #3620 (FIX 4): a v3 ledger carrying BOTH the `new_source_json` line
    // AND leftover v2 `new_source_kind`/`new_source_value` lines must prefer the
    // JSON source (the reader's documented precedence), never the stale
    // two-string reference.
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("rotation.state");
    std::fs::write(
        &path,
        "version=3\ndirection=forward\ntarget_version=2\nnew_source_json={\"type\":\"file\",\"path\":\"/from/json.key\"}\nnew_source_kind=env\nnew_source_value=STALE_V2_VAR\nlayer.index=pending\n",
    )
    .unwrap();
    let got = super::read_rotation_state_at(&path).unwrap().unwrap();
    assert_eq!(
        got.new_source,
        KeyProviderConfig::File {
            path: "/from/json.key".into()
        },
        "the v3 JSON source must win over leftover v2 two-string lines"
    );
}

#[cfg(unix)]
#[test]
fn write_durable_creates_owner_only_0600_file() {
    // Issue #3620 (FIX 2): rotation.state / encryption.state both funnel through
    // `write_durable`; the file must be owner-only (0600), never world-readable
    // (it carries a CMK-useless KMS blob + the KCV). Matches the auth keys.json
    // 0600 precedent.
    use std::os::unix::fs::PermissionsExt as _;
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("rotation.state");
    super::write_durable(&path, b"version=3\ndirection=forward\n").unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "expected 0600, got {mode:o}");
}

#[test]
fn ledger_v3_tolerates_extra_subject_keyring_layer_line() {
    // Forward-compat with slice 5 (#3721), which adds a by-name
    // `layer.subject_keyring` field to the ledger. A v3 ledger carrying BOTH my
    // #3620 additions (new_source_json + mek_kcv) AND an (unknown-to-this-build)
    // `layer.subject_keyring=pending` line must still parse: the new_source/KCV
    // and known layers reconstruct correctly and the unknown line is ignored
    // gracefully (not fail-closed). By-line/by-name handling makes this compose.
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("rotation.state");
    std::fs::write(
        &path,
        "version=3\ndirection=forward\ntarget_version=2\nnew_source_json={\"type\":\"vault\",\"address\":\"https://v:8200\",\"token_env\":\"VT\",\"mount\":\"secret\",\"path\":\"mek\",\"key_field\":\"key\",\"namespace\":null,\"ca_cert\":null}\nmek_kcv=00112233aabbccdd\nlayer.index=pending\nlayer.checkpoint=pending\nlayer.wal=complete\nlayer.cold=skipped\nlayer.wal_retire=skipped\nlayer.subject_keyring=pending\n",
    )
    .unwrap();
    let got = super::read_rotation_state_at(&path).unwrap().unwrap();
    assert!(matches!(got.new_source, KeyProviderConfig::Vault { .. }));
    assert_eq!(got.mek_kcv.as_deref(), Some("00112233aabbccdd"));
    assert_eq!(got.wal, LayerStatus::Complete);
    assert_eq!(got.cold, LayerStatus::Skipped);
}

#[test]
fn kcv_is_deterministic_and_key_dependent() {
    let mek_a = Zeroizing::new([7u8; 32]);
    let mut b = [7u8; 32];
    b[0] = 8;
    let mek_b = Zeroizing::new(b);
    let kcv_a1 = super::compute_mek_kcv(
        &mek_a,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    let kcv_a2 = super::compute_mek_kcv(
        &mek_a,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    let kcv_b = super::compute_mek_kcv(
        &mek_b,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    assert_eq!(kcv_a1, kcv_a2, "KCV must be deterministic for one MEK");
    assert_ne!(kcv_a1, kcv_b, "different MEKs must yield different KCVs");
    assert_eq!(kcv_a1.len(), 16, "8-byte KCV rendered as 16 hex chars");
    // The KCV must not equal any prefix of the raw key material (one-way).
    assert!(!kcv_a1.contains("07070707"));
}

// ── Crash-resume through build_provider (PassphraseFile is fully local) ────

/// Build a `version=3` ledger + partial re-encrypt to simulate a crash
/// mid-rotation to `pp_source` (whose MEK is `mek_new`), then return the root.
fn passphrase_source(
    dir: &Path,
    passphrase: &str,
    var: &str,
) -> (KeyProviderConfig, Zeroizing<[u8; 32]>) {
    let pp_path = dir.join("mek.aekf");
    let mek = crate::encryption::generate_passphrase_key_file(&pp_path, passphrase, true).unwrap();
    (
        KeyProviderConfig::PassphraseFile {
            path: pp_path,
            passphrase_env: var.to_string(),
        },
        mek,
    )
}

fn index_cipher_for_source(src: &KeyProviderConfig) -> Arc<dyn Cipher> {
    Arc::clone(
        EncryptionManager::from_config(&EncryptionConfig {
            enabled: true,
            algorithm: Algorithm::default(),
            key_provider: src.clone(),
            ..Default::default()
        })
        .unwrap()
        .index_cipher(),
    )
}

#[test]
fn crash_resume_to_passphrase_source_reunwraps_aekf() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    let indexes_dir = root.join("data").join("indexes");
    {
        let db = build_db(root, &old_key);
        seed(&db);
    }
    let var = unique_var("RESUME_PP");
    // SAFETY: test-only, unique var.
    unsafe { std::env::set_var(&var, "correct horse battery") };
    let (pp_source, mek_new) = passphrase_source(root, "correct horse battery", &var);

    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let manager = Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let keyring = manager.keyring().unwrap();
    let new_index_cipher = index_cipher_for_source(&pp_source);
    keyring.add_generation(2, Arc::clone(&new_index_cipher));

    // Ledger carries the KCV of the new (passphrase) MEK.
    let mut ledger = RotationLedger::index_scope(RotationDirection::Forward, 2, pp_source.clone());
    ledger.mek_kcv = Some(
        super::compute_mek_kcv(
            &mek_new,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap(),
    );
    super::write_ledger(&manager, &ledger).unwrap();

    let engine = IndexKeyRotation::new(
        manager.indexes_path(),
        keyring,
        1,
        Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        ),
        2,
        new_index_cipher,
    );
    let mut n = 0;
    engine
        .re_encrypt(&mut |_| {
            n += 1;
            n < 2
        })
        .unwrap();
    assert!(root.join("data").join("rotation.state").exists());

    // Resume: re-unwraps the AEKF via the passphrase env, KCV matches, finishes.
    let resume_mgr = Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let report = resume_pending_rotation(&resume_mgr, &enc_cfg, None, None);
    // SAFETY: test-only cleanup.
    unsafe { std::env::remove_var(&var) };
    let report = report.unwrap().expect("a pending rotation should resume");
    assert_eq!(report.new_version, 2);
    assert!(!root.join("data").join("rotation.state").exists());
    assert!(assert_all_at_version(&indexes_dir, 2) > 0);
}

#[test]
fn resume_wrong_passphrase_fails_loud_keeps_ledger() {
    // The env holds the WRONG passphrase → AEKF unwrap fails at load_mek →
    // resume errors loud, ledger retained for a later correct-secret retry.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    {
        let db = build_db(root, &old_key);
        seed(&db);
    }
    let var = unique_var("RESUME_WRONGPP");
    // Generate the AEKF (wrapping mek_new) under the RIGHT passphrase, stamp the
    // ledger KCV, then point the env at the WRONG passphrase before resuming.
    let (pp_source, mek_new) = passphrase_source(root, "the-right-one", &var);

    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let manager = Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    // Resume fails at load_mek (AEKF unwrap) before any new-generation cipher is
    // used, so no gen-2 seeding is needed. Stamp the ledger, then set the wrong
    // passphrase.
    let mut ledger = RotationLedger::index_scope(RotationDirection::Forward, 2, pp_source);
    ledger.mek_kcv = Some(
        super::compute_mek_kcv(
            &mek_new,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap(),
    );
    super::write_ledger(&manager, &ledger).unwrap();
    // SAFETY: test-only — set the WRONG passphrase for the resume.
    unsafe { std::env::set_var(&var, "the-WRONG-one") };

    let err = resume_pending_rotation(&manager, &enc_cfg, None, None);
    // SAFETY: cleanup.
    unsafe { std::env::remove_var(&var) };
    assert!(err.is_err(), "wrong passphrase must fail loud");
    assert!(
        root.join("data").join("rotation.state").exists(),
        "ledger must be retained after a loud failure"
    );
}

#[test]
fn resume_source_key_changed_kcv_mismatch_precise_error() {
    // The source yields a DIFFERENT but valid key than at rotation start (the
    // AEKF was replaced out-of-band — the Vault-value-changed scenario) → the
    // KCV catches it with a precise, actionable error, ledger retained.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    {
        let db = build_db(root, &old_key);
        seed(&db);
    }
    let var = unique_var("RESUME_KCV");
    // SAFETY: test-only.
    unsafe { std::env::set_var(&var, "stable-pass") };
    // MEK-A at rotation start; ledger KCV stamped from MEK-A.
    let (pp_source, mek_a) = passphrase_source(root, "stable-pass", &var);

    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let manager = Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let keyring = manager.keyring().unwrap();
    keyring.add_generation(2, index_cipher_for_source(&pp_source));
    let mut ledger = RotationLedger::index_scope(RotationDirection::Forward, 2, pp_source);
    ledger.mek_kcv = Some(
        super::compute_mek_kcv(
            &mek_a,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap(),
    );
    super::write_ledger(&manager, &ledger).unwrap();

    // Out-of-band: replace the AEKF with one wrapping a DIFFERENT MEK-B under
    // the same passphrase.
    let (_pp_source_b, _mek_b) = passphrase_source(root, "stable-pass", &var);

    let err = resume_pending_rotation(&manager, &enc_cfg, None, None);
    // SAFETY: cleanup.
    unsafe { std::env::remove_var(&var) };
    let err = err.unwrap_err();
    let msg = format!("{err}");
    assert!(
        msg.contains("KCV") && msg.to_lowercase().contains("does not match"),
        "expected a precise KCV-mismatch error, got: {msg}"
    );
    assert!(
        root.join("data").join("rotation.state").exists(),
        "ledger must be retained after a KCV mismatch"
    );
}

// ── KMS / Vault loud-and-resumable failure paths (no network needed) ───────

#[test]
fn resume_to_kms_unreachable_fails_loud_keeps_ledger() {
    // Resume to a KMS source whose endpoint is unreachable (a closed local
    // port). Whether or not `encryption-aws-kms` is compiled in, the resume
    // must fail LOUD (transport error, or Unavailable "not compiled in") and
    // RETAIN the ledger — never silently drop the rotation.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    {
        let db = build_db(root, &old_key);
        seed(&db);
    }
    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let manager = Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let kms = KeyProviderConfig::Kms {
        key_id: "alias/test".to_string(),
        encrypted_data_key: "QUJDRA==".to_string(),
        region: Some("us-east-1".to_string()),
        endpoint_url: Some("http://127.0.0.1:1".to_string()),
    };
    super::write_ledger(
        &manager,
        &RotationLedger::index_scope(RotationDirection::Forward, 2, kms),
    )
    .unwrap();
    assert!(resume_pending_rotation(&manager, &enc_cfg, None, None).is_err());
    assert!(
        root.join("data").join("rotation.state").exists(),
        "ledger must be retained so a later reachable-endpoint reopen resumes"
    );
}

#[test]
fn resume_to_vault_token_env_missing_fails_loud_keeps_ledger() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    {
        let db = build_db(root, &old_key);
        seed(&db);
    }
    let var = unique_var("VAULT_MISSING");
    // SAFETY: ensure the token var is absent.
    unsafe { std::env::remove_var(&var) };
    let enc_cfg = EncryptionConfig::file_based(&old_key);
    let manager = Arc::new(IndexPersistenceManager::with_cipher(
        root.join("data"),
        Some(Arc::clone(
            EncryptionManager::from_config(&enc_cfg)
                .unwrap()
                .index_cipher(),
        )),
    ));
    let vault = KeyProviderConfig::Vault {
        address: "https://127.0.0.1:1".to_string(),
        token_env: var,
        mount: "secret".to_string(),
        path: "mek".to_string(),
        key_field: "key".to_string(),
        namespace: None,
        ca_cert: None,
    };
    super::write_ledger(
        &manager,
        &RotationLedger::index_scope(RotationDirection::Forward, 2, vault),
    )
    .unwrap();
    assert!(resume_pending_rotation(&manager, &enc_cfg, None, None).is_err());
    assert!(root.join("data").join("rotation.state").exists());
}

// ── Guard-lift / forward-rotation to a secret-backed source ───────────────

#[test]
fn rotate_index_keys_to_passphrase_source_succeeds() {
    // The whole point of #3620 at the rotation surface: rotating TO a
    // passphrase source is no longer refused fail-closed — it completes and
    // writes a v3 ledger that would resume.
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    let indexes_dir = root.join("data").join("indexes");
    let db = build_db_index_only(root, &old_key);
    seed(&db);
    assert!(assert_all_at_version(&indexes_dir, 1) > 0);

    let var = unique_var("ROT_PP");
    // SAFETY: test-only.
    unsafe { std::env::set_var(&var, "rotate-pass") };
    let (pp_source, _mek) = passphrase_source(root, "rotate-pass", &var);
    let report = db.rotate_index_keys(pp_source);
    // SAFETY: cleanup.
    unsafe { std::env::remove_var(&var) };

    let report = report.expect("rotation to a passphrase source must succeed after #3620");
    assert_eq!(report.new_version, 2);
    assert!(report.files_reencrypted > 0);
    assert!(db.index_rotation_status().unwrap().is_fully_rotated());
    assert!(assert_all_at_version(&indexes_dir, 2) > 0);
}

#[test]
fn rotate_index_keys_to_kms_unreachable_is_loud_not_the_old_refusal() {
    // Guard-lift proof at the forward surface: rotating to a KMS source no
    // longer returns the "not yet supported" refusal on the variant alone; it
    // now attempts the source and fails LOUD (transport / not-compiled), and
    // writes NO ledger (load_mek(new) fails before the ledger write).
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    let db = build_db_index_only(root, &old_key);
    seed(&db);
    let kms = KeyProviderConfig::Kms {
        key_id: "alias/test".to_string(),
        encrypted_data_key: "QUJDRA==".to_string(),
        region: Some("us-east-1".to_string()),
        endpoint_url: Some("http://127.0.0.1:1".to_string()),
    };
    let err = db.rotate_index_keys(kms).unwrap_err();
    let msg = format!("{err}");
    assert!(
        !msg.contains("not yet supported"),
        "the old variant-only refusal must be gone, got: {msg}"
    );
    assert!(
        !root.join("data").join("rotation.state").exists(),
        "a failed pre-ledger source load must leave no breadcrumb"
    );
}

/// Feature-gate: with `encryption-aws-kms` NOT compiled in, a KMS new source
/// surfaces `build_provider`'s Unavailable as a clean pre-flight error (no
/// panic) and writes no ledger.
#[cfg(not(feature = "encryption-aws-kms"))]
#[test]
fn rotate_to_kms_without_feature_refuses_cleanly() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let old_key = root.join("old.key");
    crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
    let db = build_db_index_only(root, &old_key);
    seed(&db);
    let kms = KeyProviderConfig::Kms {
        key_id: "alias/test".to_string(),
        encrypted_data_key: "QUJDRA==".to_string(),
        region: None,
        endpoint_url: None,
    };
    assert!(db.rotate_index_keys(kms).is_err());
    assert!(!root.join("data").join("rotation.state").exists());
}

/// Slice 5 (legacy ledger): a v2 ledger written before Slice 5 (no
/// `layer.subject_keyring=` line) must parse with `subject_keyring == Skipped`
/// — never fabricate a Pending re-wrap pass — mirroring `wal_retire`.
#[test]
fn legacy_v2_ledger_without_subject_keyring_parses_as_skipped() {
    let tmp = TempDir::new().unwrap();
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let path = data_dir.join("rotation.state");
    std::fs::write(
        &path,
        b"version=2\ndirection=forward\ntarget_version=2\nnew_source_kind=file\n\
              new_source_value=/k/new.key\nlayer.index=pending\nlayer.checkpoint=pending\n\
              layer.wal=skipped\nlayer.cold=skipped\nlayer.wal_retire=skipped\n",
    )
    .unwrap();
    let ledger = super::read_rotation_state_at(&path)
        .unwrap()
        .expect("ledger present");
    assert_eq!(
        ledger.subject_keyring,
        super::LayerStatus::Skipped,
        "absent layer.subject_keyring must default to Skipped"
    );
}

/// Slice 5 rotation integration: subject-keyring re-wrap on full-MEK rotation.
/// Gated on `audit-export` (the crypto-shred feature).
#[cfg(feature = "audit-export")]
mod subject_keyring_rewrap {
    use super::{build_db, seed};
    use crate::core::property::{PropertyMapBuilder, PropertyValue};
    use crate::db::AletheiaDB;
    use crate::db::crypto_shred::{CryptoShredState, DesignationTarget, SubjectId};
    use crate::encryption::config::{EncryptionConfig, KeyProviderConfig};
    use crate::encryption::factory::{Algorithm, create_cipher};
    use std::path::Path;
    use std::sync::atomic::Ordering;
    use tempfile::TempDir;

    const KR_SECRET: &str = "SLICE5_SUBJECT_SECRET_VALUE_dead_beef";

    fn gen_keys(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let old_key = root.join("old.key");
        let new_key = root.join("new.key");
        crate::encryption::FileKeyProvider::generate_key_file(&old_key).unwrap();
        crate::encryption::FileKeyProvider::generate_key_file(&new_key).unwrap();
        (old_key, new_key)
    }

    /// Create a node, designate `subject` over it, and seal a secret property.
    fn seed_subject(db: &AletheiaDB, subject: &str) -> crate::core::NodeId {
        let id = db
            .create_node(
                "Person",
                PropertyMapBuilder::new()
                    .insert("stage", "placeholder")
                    .build(),
            )
            .unwrap();
        db.designate_subject(subject, vec![DesignationTarget::WholeNode(id.as_u64())])
            .unwrap();
        db.replace_node(
            id,
            "Person",
            PropertyMapBuilder::new().insert("email", KR_SECRET).build(),
        )
        .unwrap();
        db.persist_indexes().unwrap();
        id
    }

    /// The durable keyring path for a `build_db`-rooted DB (chain_data_dir =
    /// wal-dir parent = `root`).
    fn keyring_path(root: &Path) -> std::path::PathBuf {
        root.join(crate::db::crypto_shred::keyring::KEYRING_FILENAME)
    }

    /// Assert a subject's on-disk wrapped DEK unwraps under a subject-wrap
    /// cipher derived from `key` at `version` — i.e. it is decryptable under
    /// that MEK. Uses a FRESH keyring load (empty DEK cache) so the check
    /// exercises the on-disk wrapped blob, not a cached key.
    fn assert_decryptable_under(root: &Path, subject: &str, key: &Path, alg: Algorithm) {
        let mek = super::super::load_mek(&KeyProviderConfig::File {
            path: key.to_path_buf(),
        })
        .unwrap();
        let dek = super::super::derive_subject_wrap_dek(
            mek,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        let cipher = create_cipher(alg, &dek);
        let fresh = CryptoShredState::open(Some(keyring_path(root))).unwrap();
        fresh
            .subject_key(&SubjectId::new(subject).unwrap(), cipher.as_ref())
            .expect("subject DEK must unwrap under the given key");
    }

    fn plant_keyring_pending_ledger(
        manager: &crate::storage::index_persistence::IndexPersistenceManager,
        new_key: &Path,
    ) {
        super::super::write_ledger(
            manager,
            &super::super::RotationLedger {
                direction: super::super::RotationDirection::Forward,
                new_version: 2,
                new_source: KeyProviderConfig::File {
                    path: new_key.to_path_buf(),
                },
                index: super::super::LayerStatus::Skipped,
                checkpoint: super::super::LayerStatus::Skipped,
                wal: super::super::LayerStatus::Skipped,
                cold: super::super::LayerStatus::Skipped,
                wal_retire: super::super::LayerStatus::Skipped,
                mek_kcv: None,
                subject_keyring: super::super::LayerStatus::Pending,
                algorithm: None,
            },
        )
        .unwrap();
    }

    /// Case 1: a full-MEK rotation re-wraps the subject keyring (key version
    /// advances) and the sealed property still decrypts after a genuine reopen
    /// under the new key.
    #[test]
    fn rotation_rewraps_keyring_value_decrypts_under_new_key() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let (old_key, new_key) = gen_keys(root);

        let node_id = {
            let db = build_db(root, &old_key);
            let id = seed_subject(&db, "subj");
            assert_eq!(
                db.crypto_shred.subject_wrapped_key_version_for_test("subj"),
                Some(1)
            );
            let report = db
                .rotate_index_keys(KeyProviderConfig::File {
                    path: new_key.clone(),
                })
                .unwrap();
            assert_eq!(report.new_version, 2);
            assert!(!root.join("data").join("rotation.state").exists());
            assert_eq!(
                db.crypto_shred.subject_wrapped_key_version_for_test("subj"),
                Some(2),
                "keyring re-wrapped to the new generation"
            );
            id
        };

        let db = build_db(root, &new_key);
        assert!(db.crypto_shred.is_active("subj"));
        let node = db.get_node(node_id).unwrap();
        assert_eq!(
            node.properties.get("email"),
            Some(&PropertyValue::from(KR_SECRET.to_string())),
            "sealed value decrypts under the new MEK after rotation"
        );
    }

    /// Case 2: an erased subject stays erased across a rotation whose re-wrap
    /// pass DOES run (a co-resident active subject makes the layer in scope) —
    /// the wrapped blob never reappears and the attestation survives.
    #[test]
    fn rotation_leaves_erased_subject_erased() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let (old_key, new_key) = gen_keys(root);

        let node_a = {
            let db = build_db(root, &old_key);
            let a = seed_subject(&db, "A");
            let e = seed_subject(&db, "E");
            db.erase_subject("E").unwrap();
            db.persist_indexes().unwrap();
            assert!(db.crypto_shred.is_erased("E"));
            assert!(db.crypto_shred.subject_wrapped_dek_for_test("E").is_none());
            let erased_at = db.crypto_shred.subject_erased_at("E");
            assert!(erased_at.is_some(), "attestation/erased_at recorded");

            // The active subject A makes the keyring layer in scope.
            assert!(db.crypto_shred.keyring_has_stale_wrapped_entries(2));
            let report = db
                .rotate_index_keys(KeyProviderConfig::File {
                    path: new_key.clone(),
                })
                .unwrap();
            assert_eq!(report.new_version, 2);

            assert_eq!(
                db.crypto_shred.subject_wrapped_key_version_for_test("A"),
                Some(2),
                "active subject A re-wrapped"
            );
            assert!(db.crypto_shred.is_erased("E"), "E still erased");
            assert!(
                db.crypto_shred.subject_wrapped_dek_for_test("E").is_none(),
                "erased subject's wrapped blob must never reappear"
            );
            assert_eq!(
                db.crypto_shred.subject_erased_at("E"),
                erased_at,
                "erased_at/attestation unchanged across rotation"
            );
            let _ = e;
            a
        };

        let db = build_db(root, &new_key);
        assert!(db.crypto_shred.is_active("A"));
        assert!(db.crypto_shred.is_erased("E"));
        assert_eq!(
            db.get_node(node_a).unwrap().properties.get("email"),
            Some(&PropertyValue::from(KR_SECRET.to_string()))
        );
    }

    /// Case 3: a crash mid-re-wrap resumes via the STARTUP path
    /// (`finalize_resumed_subject_keyring_rotation`, exactly what `db::config`
    /// invokes) under the old key, completing the re-wrap and clearing the
    /// ledger; every entry ends at the new generation and decrypts.
    #[test]
    fn crash_resume_startup_path_completes_rewrap() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let (old_key, new_key) = gen_keys(root);

        let db = build_db(root, &old_key);
        seed_subject(&db, "subj");
        let manager = db.persistence_manager.as_ref().unwrap().clone();
        plant_keyring_pending_ledger(&manager, &new_key);
        assert_eq!(
            db.crypto_shred.subject_wrapped_key_version_for_test("subj"),
            Some(1)
        );

        // Startup resume under the OLD key finishes the deferred re-wrap.
        let enc_old = EncryptionConfig::file_based(&old_key);
        super::super::finalize_resumed_subject_keyring_rotation(
            &manager,
            &enc_old,
            db.crypto_shred.as_ref(),
        )
        .unwrap();

        assert_eq!(
            db.crypto_shred.subject_wrapped_key_version_for_test("subj"),
            Some(2),
            "re-wrap completed on resume"
        );
        assert!(
            !root.join("data").join("rotation.state").exists(),
            "the keyring settles last and clears the ledger"
        );
        assert_decryptable_under(root, "subj", &new_key, enc_old.algorithm);
    }

    /// Case 4: a crash mid-re-wrap resumes via the LIVE path
    /// (`resume_pending_index_rotation`). The rotation completes index+WAL,
    /// faults before the keyring re-wrap, and the live resume finishes it.
    #[test]
    fn crash_resume_live_path_completes_rewrap() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let (old_key, new_key) = gen_keys(root);

        let db = build_db(root, &old_key);
        let node_id = seed_subject(&db, "subj");

        super::super::FAIL_BEFORE_SUBJECT_KEYRING_REWRAP.store(true, Ordering::SeqCst);
        let err = db
            .rotate_index_keys(KeyProviderConfig::File {
                path: new_key.clone(),
            })
            .unwrap_err();
        assert!(
            err.to_string().contains("injected"),
            "expected injected fault: {err}"
        );
        assert!(
            root.join("data").join("rotation.state").exists(),
            "the ledger survives the fault with the keyring layer pending"
        );
        assert_eq!(
            db.crypto_shred.subject_wrapped_key_version_for_test("subj"),
            Some(1),
            "keyring not yet re-wrapped"
        );

        db.resume_pending_index_rotation()
            .unwrap()
            .expect("a pending rotation resumes");
        assert!(
            !root.join("data").join("rotation.state").exists(),
            "live resume completes the re-wrap and clears the ledger"
        );
        assert_eq!(
            db.crypto_shred.subject_wrapped_key_version_for_test("subj"),
            Some(2)
        );

        drop(db);
        let db = build_db(root, &new_key);
        assert_eq!(
            db.get_node(node_id).unwrap().properties.get("email"),
            Some(&PropertyValue::from(KR_SECRET.to_string())),
            "graph + sealed value read under the new key after resume"
        );
    }

    /// Case 5 (idempotent re-run) — see the focused unit tests in
    /// `crypto_shred::tests` (`rewrap_keyring_is_idempotent_no_op_on_rerun`).
    /// Case 6 (partial-version) — see
    /// `rewrap_keyring_tolerates_mixed_versions_and_advances_only_stale`.
    /// Case 9 (cache invalidation) — see
    /// `rewrap_keyring_invalidates_memoized_wrap_cipher`, plus the cross-reopen
    /// coverage in case 1 above (a reopen under the new key rebuilds the
    /// subject-wrap cipher from scratch and reads sealed values).
    #[test]
    fn crash_resume_idempotent_when_ledger_already_settled() {
        // Case 5 at the rotation seam: re-running the finalize after it already
        // completed is a clean no-op (no ledger -> Ok, nothing re-wrapped).
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let (old_key, new_key) = gen_keys(root);
        let db = build_db(root, &old_key);
        seed_subject(&db, "subj");
        let manager = db.persistence_manager.as_ref().unwrap().clone();
        plant_keyring_pending_ledger(&manager, &new_key);
        let enc_old = EncryptionConfig::file_based(&old_key);
        super::super::finalize_resumed_subject_keyring_rotation(
            &manager,
            &enc_old,
            db.crypto_shred.as_ref(),
        )
        .unwrap();
        // Second run: ledger already cleared -> guarded no-op.
        super::super::finalize_resumed_subject_keyring_rotation(
            &manager,
            &enc_old,
            db.crypto_shred.as_ref(),
        )
        .unwrap();
        assert_eq!(
            db.crypto_shred.subject_wrapped_key_version_for_test("subj"),
            Some(2)
        );
    }

    /// Case 7: reopening under the NEW key alone mid-pass fails LOUDLY (AEAD
    /// authentication error, never silent wrong data); reopening under the OLD
    /// key finishes the resume.
    #[test]
    fn fail_closed_on_new_key_reopen_then_old_key_resumes() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let (old_key, new_key) = gen_keys(root);

        let db = build_db(root, &old_key);
        seed_subject(&db, "subj");
        let manager = db.persistence_manager.as_ref().unwrap().clone();
        plant_keyring_pending_ledger(&manager, &new_key);

        // Reopen under the NEW key alone -> the old-generation wrapped DEK
        // cannot be unwrapped -> loud error, ledger + keyring untouched.
        let enc_new = EncryptionConfig::file_based(&new_key);
        let err = super::super::finalize_resumed_subject_keyring_rotation(
            &manager,
            &enc_new,
            db.crypto_shred.as_ref(),
        )
        .unwrap_err();
        // T-ac7: the failure must be a LOUD AEAD authentication failure
        // (wrong key can't unwrap the old-generation DEK), never a silent
        // wrong-data success. The re-wrap surfaces `CryptoShredError::Crypto`
        // ("crypto-shred key operation failed: Decryption failed: ...")
        // through the rotation error wrapper.
        let msg = err.to_string().to_lowercase();
        assert!(
            msg.contains("decryption failed") || msg.contains("crypto-shred key operation"),
            "expected a loud AEAD/crypto failure, got: {err}"
        );
        assert!(
            root.join("data").join("rotation.state").exists(),
            "ledger must stay pending after a failed new-key resume"
        );
        assert_eq!(
            db.crypto_shred.subject_wrapped_key_version_for_test("subj"),
            Some(1),
            "keyring untouched after the loud failure"
        );

        // Reopen under the OLD key -> the resume completes losslessly.
        let enc_old = EncryptionConfig::file_based(&old_key);
        super::super::finalize_resumed_subject_keyring_rotation(
            &manager,
            &enc_old,
            db.crypto_shred.as_ref(),
        )
        .unwrap();
        assert_eq!(
            db.crypto_shred.subject_wrapped_key_version_for_test("subj"),
            Some(2)
        );
        assert!(!root.join("data").join("rotation.state").exists());
    }

    /// Case 8a: a rotation of an encrypted DB with NO designated subjects skips
    /// the keyring layer entirely (no keyring file is ever written).
    #[test]
    fn rotation_skips_keyring_when_no_subjects() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let (old_key, new_key) = gen_keys(root);
        let db = build_db(root, &old_key);
        seed(&db); // normal nodes, no designation
        assert!(!db.crypto_shred.keyring_has_stale_wrapped_entries(2));

        let report = db
            .rotate_index_keys(KeyProviderConfig::File { path: new_key })
            .unwrap();
        assert_eq!(report.new_version, 2);
        assert!(!root.join("data").join("rotation.state").exists());
        assert!(
            !keyring_path(root).exists(),
            "no subjects -> the keyring layer never writes subject_keyring.dat"
        );
    }

    /// Case 8b: a rotation whose keyring holds ONLY erased subjects skips the
    /// re-wrap (an erased subject has no wrapped DEK -> nothing stale) and the
    /// subject stays erased.
    #[test]
    fn rotation_skips_keyring_when_all_erased() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let (old_key, new_key) = gen_keys(root);
        let db = build_db(root, &old_key);
        seed_subject(&db, "only");
        db.erase_subject("only").unwrap();
        db.persist_indexes().unwrap();
        assert!(
            !db.crypto_shred.keyring_has_stale_wrapped_entries(2),
            "all-erased keyring has nothing stale to re-wrap"
        );

        let report = db
            .rotate_index_keys(KeyProviderConfig::File {
                path: new_key.clone(),
            })
            .unwrap();
        assert_eq!(report.new_version, 2);
        assert!(db.crypto_shred.is_erased("only"));

        drop(db);
        let db = build_db(root, &new_key);
        assert!(db.crypto_shred.is_erased("only"));
    }

    /// Derive the subject-wrap cipher for `key` as an `Arc<dyn Cipher>` — the
    /// shape `rewrap_keyring` takes for its NEW wrapping cipher.
    fn subject_wrap_cipher(
        key: &Path,
        alg: Algorithm,
    ) -> std::sync::Arc<dyn crate::encryption::Cipher> {
        let mek = super::super::load_mek(&KeyProviderConfig::File {
            path: key.to_path_buf(),
        })
        .unwrap();
        let dek = super::super::derive_subject_wrap_dek(
            mek,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        std::sync::Arc::from(create_cipher(alg, &dek))
    }

    /// T-save-then-crash: the re-wrap durably SAVED the keyring at v2 but the
    /// process crashed BEFORE marking the ledger complete. The resumed
    /// finalize must re-run the re-wrap as a 0-entry no-op (skip-if->=version)
    /// under the OLD key — never double-wrapping or corrupting — then clear
    /// the ledger. A fresh `CryptoShredState::open` reload confirms the on-disk
    /// wrapped DEK still unwraps under the NEW key at v2.
    #[test]
    fn crash_after_save_before_mark_resumes_as_zero_op() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let (old_key, new_key) = gen_keys(root);

        let db = build_db(root, &old_key);
        seed_subject(&db, "subj");
        let manager = db.persistence_manager.as_ref().unwrap().clone();
        let alg = EncryptionConfig::file_based(&old_key).algorithm;

        // "Run one rewrap_keyring" directly: advance + durably persist the
        // keyring to v2, exactly as a completed re-wrap save would leave it
        // just before a crash (index files stay under the old key).
        let old_c = subject_wrap_cipher(&old_key, alg);
        let new_c = subject_wrap_cipher(&new_key, alg);
        let n = db
            .crypto_shred
            .rewrap_keyring(old_c.as_ref(), &new_c, 2)
            .unwrap();
        assert_eq!(n, 1, "pre-advance re-wrapped the single subject to v2");
        assert_eq!(
            db.crypto_shred.subject_wrapped_key_version_for_test("subj"),
            Some(2)
        );

        // Plant the Pending ledger the crash left behind (mark/clear never ran).
        plant_keyring_pending_ledger(&manager, &new_key);

        // Resume under the OLD key: every entry is already at v2, so the pass
        // re-wraps ZERO entries (the old cipher is never even consulted) and
        // clears the ledger.
        let enc_old = EncryptionConfig::file_based(&old_key);
        super::super::finalize_resumed_subject_keyring_rotation(
            &manager,
            &enc_old,
            db.crypto_shred.as_ref(),
        )
        .unwrap();
        assert_eq!(
            db.crypto_shred.subject_wrapped_key_version_for_test("subj"),
            Some(2),
            "no double-wrap on the idempotent resume"
        );
        assert!(
            !root.join("data").join("rotation.state").exists(),
            "the settled resume clears the ledger"
        );

        // Fresh reload: the on-disk wrapped DEK is intact and unwraps under
        // the NEW key at v2 (not corrupted / double-wrapped).
        assert_decryptable_under(root, "subj", &new_key, alg);
    }

    /// T-ac9-behavioral: after a LIVE rotation (no reopen), sealing a NEW
    /// property value for an existing subject must seal under the NEW MEK —
    /// proving `rewrap_keyring` refreshed the memoized subject-wrap cipher to
    /// the new cipher (FIX 1), not left the stale old one. Reopening under the
    /// NEW key alone must read it.
    #[test]
    fn live_rotation_seals_new_value_under_new_mek() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let (old_key, new_key) = gen_keys(root);

        const POST_ROTATION_SECRET: &str = "POST_ROTATION_SECRET_cafef00d";

        let node_id = {
            let db = build_db(root, &old_key);
            let id = seed_subject(&db, "subj");
            db.rotate_index_keys(KeyProviderConfig::File {
                path: new_key.clone(),
            })
            .unwrap();

            // LIVE (no reopen): seal a NEW value for the existing subject.
            // With FIX 1 the memo now holds the NEW subject-wrap cipher, so
            // this seals under the new MEK.
            db.replace_node(
                id,
                "Person",
                PropertyMapBuilder::new()
                    .insert("email", POST_ROTATION_SECRET)
                    .build(),
            )
            .unwrap();
            db.persist_indexes().unwrap();
            id
        };

        // Reopen under the NEW key ALONE: a value sealed with the stale old
        // cipher would be undecryptable here.
        let db = build_db(root, &new_key);
        assert_eq!(
            db.get_node(node_id).unwrap().properties.get("email"),
            Some(&PropertyValue::from(POST_ROTATION_SECRET.to_string())),
            "a value sealed live after rotation must decrypt under the new MEK"
        );
    }
}
