use crate::config::{AletheiaDBConfig, WalConfigBuilder};
use crate::db::encryption_state::{encryption_state_path, read_encryption_state};
use crate::db::rotation::{mark_wal_complete, mark_wal_retire_complete, write_disable_ledger};
use crate::encryption::config::{EncryptionConfig, KeyProviderConfig};
use crate::encryption::key_provider::FileKeyProvider;
use crate::storage::index_persistence::{IndexPersistenceManager, PersistenceConfig};
use crate::storage::wal::DurabilityMode;
use crate::{AletheiaDB, PropertyMapBuilder};
use std::path::Path;
use std::sync::Arc;

fn key_source_at(dir: &Path) -> KeyProviderConfig {
    let key_path = dir.join("mek.key");
    FileKeyProvider::generate_key_file(&key_path).expect("generate key file");
    KeyProviderConfig::File { path: key_path }
}

/// A durable, ENCRYPTED config rooted at `data_dir`, keyed by `key`.
fn encrypted_durable_config(data_dir: &Path, key: &KeyProviderConfig) -> AletheiaDBConfig {
    let key_file = match key {
        KeyProviderConfig::File { path } => path.clone(),
        _ => panic!("test helper expects a File key source"),
    };
    AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(data_dir.join("wal"))
                .durability_mode(DurabilityMode::GroupCommit {
                    max_delay_ms: 10,
                    max_batch_size: 200,
                })
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: data_dir.join("indexes"),
            load_on_startup: true,
            ..Default::default()
        })
        .encryption(EncryptionConfig::file_based(key_file))
        .build()
}

/// Like [`encrypted_durable_config`] but WITH an encrypted cold (redb) tier, so
/// the disable cold `ACV1` → bare unwrap pass is exercised.
fn encrypted_durable_config_with_cold(
    data_dir: &Path,
    key: &KeyProviderConfig,
) -> AletheiaDBConfig {
    use crate::config::HistoricalConfigBuilder;
    use std::time::Duration;
    let key_file = match key {
        KeyProviderConfig::File { path } => path.clone(),
        _ => panic!("test helper expects a File key source"),
    };
    AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(data_dir.join("wal"))
                .durability_mode(DurabilityMode::GroupCommit {
                    max_delay_ms: 10,
                    max_batch_size: 200,
                })
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: data_dir.join("indexes"),
            load_on_startup: true,
            ..Default::default()
        })
        .historical(
            HistoricalConfigBuilder::new()
                .enable_cold_storage(true)
                .cold_storage_path(data_dir.join("cold.redb"))
                .migration_age_threshold(Duration::from_secs(3600))
                .build(),
        )
        .encryption(EncryptionConfig::file_based(key_file))
        .build()
}

/// Seed a node version directly into the ENCRYPTED cold store of `db`, which
/// wraps it to `ACV1`. Returns the version-id `u64`.
fn seed_encrypted_cold_node(db: &AletheiaDB, vid_u64: u64, node_id: u64, name: &str) -> u64 {
    use crate::core::interning::GLOBAL_INTERNER;
    use crate::core::version::NodeVersion;
    let cold_vid = crate::core::id::VersionId::new(vid_u64).unwrap();
    let node = NodeVersion::new_anchor(
        cold_vid,
        crate::core::NodeId::new(node_id).unwrap(),
        crate::core::temporal::BiTemporalInterval::current(1234.into()),
        GLOBAL_INTERNER.intern("Person").unwrap(),
        PropertyMapBuilder::new().insert("name", name).build(),
    );
    let tiered = db
        .historical
        .read()
        .tiered_storage_arc()
        .expect("cold tier configured");
    let cold = tiered.cold_storage();
    assert!(cold.is_encrypted(), "seed store is encrypted");
    cold.store_node_version(&node).unwrap();
    assert!(
        cold.raw_node_value_is_acv1_for_test(vid_u64),
        "seeded cold value must be ACV1 (encrypted) before disable"
    );
    vid_u64
}

/// The index-files subdirectory the classify helper walks.
fn index_files_dir(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("indexes").join("indexes")
}

fn manager_for(data_dir: &Path) -> Arc<IndexPersistenceManager> {
    Arc::new(IndexPersistenceManager::new(data_dir.join("indexes")))
}

/// Count index files under `dir` -> (total, plaintext_count, aeix_count).
fn classify_index_files(dir: &Path) -> (usize, usize, usize) {
    use crate::storage::index_persistence::common::is_encrypted_index;
    fn walk(dir: &Path, total: &mut usize, plain: &mut usize, aeix: &mut usize) {
        if !dir.exists() {
            return;
        }
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(&p, total, plain, aeix);
                continue;
            }
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if name.ends_with(".tmp")
                || name.contains(".tmp.")
                || name.starts_with(".aeix-usearch-tmp-")
            {
                continue;
            }
            *total += 1;
            let bytes = std::fs::read(&p).unwrap();
            if is_encrypted_index(&bytes) {
                *aeix += 1;
            } else {
                *plain += 1;
            }
        }
    }
    let (mut total, mut plain, mut aeix) = (0, 0, 0);
    walk(dir, &mut total, &mut plain, &mut aeix);
    (total, plain, aeix)
}

/// Any `.log` WAL segment whose header is encrypted (v16 keyversioned).
fn any_encrypted_wal_segment(wal_dir: &Path) -> bool {
    use crate::storage::wal::segment_reader::max_key_version_in_dir;
    // A plaintext WAL directory reports no key version; an encrypted one does.
    max_key_version_in_dir(wal_dir).is_some()
}

/// Happy path: disable strips the WAL + index encryption, flips the authority to
/// disabled, clears the ledger; the reopened database reads its data back as
/// plaintext and no encrypted files remain.
#[test]
fn disable_encryption_strips_wal_index_flips_authority_clears_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let idx_dir = index_files_dir(dir.path());
    let wal_dir = dir.path().join("wal");

    {
        let mut db =
            AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key)).unwrap();
        db.create_node("Person", PropertyMapBuilder::new().insert("n", "a").build())
            .unwrap();
        db.create_node("Person", PropertyMapBuilder::new().insert("n", "b").build())
            .unwrap();
        assert!(db.wal.is_encrypted(), "starts encrypted");

        let report = db.disable_encryption().unwrap();
        assert!(report.wal_migrated);
        assert!(report.index_migrated && report.checkpoint_migrated);
        assert!(!report.cold_migrated, "no cold tier in this config");
        assert!(!db.wal.is_encrypted(), "WAL live-plaintext after disable");

        // Authority flipped to disabled on disk.
        let state = read_encryption_state(&indexes).unwrap().unwrap();
        assert!(!state.enabled);
        assert_eq!(state.key_source, None);
        // Ledger cleared.
        assert!(!indexes.join("rotation.state").exists());
    }

    // Every persisted index file is now plaintext; no encrypted WAL remains.
    let (total, plain, aeix) = classify_index_files(&idx_dir);
    assert!(total > 0, "disable persisted an index snapshot to sweep");
    assert_eq!(
        aeix, 0,
        "no AEIX index file survives disable (whole-dir sweep)"
    );
    assert_eq!(
        plain, total,
        "every persisted index file is plaintext after disable"
    );
    assert!(
        !any_encrypted_wal_segment(&wal_dir),
        "no encrypted WAL segment survives disable"
    );

    // Reopen under the flipped authority: data survives, WAL is plaintext.
    let db = AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key)).unwrap();
    assert_eq!(db.node_count(), 2, "nodes survive reopen as plaintext");
    assert!(
        !db.wal.is_encrypted(),
        "reopen honors the disabled authority"
    );
    // The reopened plaintext instance is fully operational.
    db.create_node("Person", PropertyMapBuilder::new().insert("n", "c").build())
        .unwrap();
    assert_eq!(db.node_count(), 3);
}

/// Disabling an ephemeral (in-memory) database is refused.
#[test]
fn disable_encryption_refuses_ephemeral() {
    let mut db = AletheiaDB::new().unwrap();
    let err = db.disable_encryption().unwrap_err();
    assert!(matches!(
        err,
        crate::core::error::Error::FailedPrecondition(_)
    ));
}

/// Disabling a plaintext (never-encrypted) database is refused.
#[test]
fn disable_encryption_refuses_when_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: dir.path().join("indexes"),
            load_on_startup: true,
            ..Default::default()
        })
        .build();
    let mut db = AletheiaDB::with_unified_config(config).unwrap();
    let err = db.disable_encryption().unwrap_err();
    assert!(matches!(
        err,
        crate::core::error::Error::FailedPrecondition(_)
    ));
}

/// A1: `map_wal_uninstall_err` reclassifies ONLY the distinguishable
/// not-installed rejection to `FailedPrecondition`; a genuine WAL I/O fault is
/// passed through unchanged (INTERNAL-class), never mislabeled.
#[test]
fn map_wal_uninstall_err_distinguishes_precondition_from_io_fault() {
    use crate::core::error::{Error, StorageError};

    let not_installed = Error::Storage(StorageError::WalKeyringNotInstalled {
        reason: "no WAL keyring is installed".to_string(),
    });
    match super::map_wal_uninstall_err(not_installed) {
        Error::FailedPrecondition(msg) => {
            assert!(msg.contains("already plaintext"), "got: {msg}");
        }
        other => panic!("expected FailedPrecondition, got: {other:?}"),
    }

    let io_fault = Error::Storage(StorageError::WalError {
        reason: "failed to fsync sealed segment: disk full".to_string(),
    });
    match super::map_wal_uninstall_err(io_fault) {
        Error::Storage(StorageError::WalError { reason }) => {
            assert!(reason.contains("disk full"), "genuine I/O fault preserved");
        }
        other => panic!("I/O WalError must not be reclassified, got: {other:?}"),
    }
}

/// C-WAL: crash AFTER the disable ledger but BEFORE any layer work — the WAL is
/// still encrypted AND the index dir is still `AEIX`. This models the REAL
/// ledger shape a durable disable writes: `wal=Pending` AND `index=Pending`.
/// Reopen must resume BOTH layers: uninstall+retire the WAL, unwrap the index to
/// plaintext, and only THEN flip the authority to disabled + clear the ledger.
#[test]
fn disable_crash_after_ledger_before_work_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let idx_dir = index_files_dir(dir.path());
    let wal_dir = dir.path().join("wal");

    {
        let db =
            AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key)).unwrap();
        db.create_node("N", PropertyMapBuilder::new().insert("n", "x").build())
            .unwrap();
        // Force an encrypted index snapshot to disk so the index dir is a genuine
        // AEIX layer the resume must unwrap.
        db.persist_indexes().unwrap();
    }
    // Precondition: index dir is AEIX, WAL is encrypted.
    let (total, _plain, aeix) = classify_index_files(&idx_dir);
    assert!(total > 0 && aeix == total, "index starts fully AEIX");
    assert!(any_encrypted_wal_segment(&wal_dir), "WAL starts encrypted");

    // Simulate the interrupted state: a fresh disable ledger (wal=Pending AND
    // index=Pending), all bytes still encrypted, authority still enabled.
    write_disable_ledger(
        &manager_for(dir.path()),
        &key,
        crate::db::rotation::ENABLE_KEY_VERSION,
        true,
        false,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    assert!(indexes.join("rotation.state").exists());

    // Reopen: resume completes BOTH the WAL strip+retire and the index unwrap.
    {
        let db =
            AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key)).unwrap();
        assert_eq!(
            db.node_count(),
            1,
            "encrypted bytes decrypted then unwrapped"
        );
        assert!(
            !db.wal.is_encrypted(),
            "resume stripped the WAL to plaintext"
        );
    }
    // Index fully plaintext, no encrypted WAL, authority disabled, ledger cleared.
    let (total2, plain2, aeix2) = classify_index_files(&idx_dir);
    assert_eq!(aeix2, 0, "resume unwrapped every AEIX index file");
    assert_eq!(plain2, total2, "index dir is fully plaintext after resume");
    assert!(
        !any_encrypted_wal_segment(&wal_dir),
        "resume retired every encrypted WAL segment"
    );
    let state = read_encryption_state(&indexes).unwrap().unwrap();
    assert!(!state.enabled, "authority flipped to disabled after unwrap");
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
}

/// C-STORAGE: crash AFTER the WAL strip+retire (wal=Complete, wal_retire=Complete)
/// but BEFORE the index unwrap and authority flip. Reopen must finish the index
/// unwrap and flip + clear. Models a crash between the WAL and index stages.
#[test]
fn disable_crash_after_wal_before_index_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let idx_dir = index_files_dir(dir.path());

    // Run a REAL disable to reach the fully-plaintext, authority-disabled state,
    // then rewind to "after WAL strip+retire, before index unwrap/authority flip".
    {
        let mut db =
            AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key)).unwrap();
        db.create_node("N", PropertyMapBuilder::new().insert("n", "x").build())
            .unwrap();
        db.disable_encryption().unwrap();
    }
    // Rewind: remove the disabled authority (so config sees the encrypted config
    // as authoritative again), and re-lay a wal=Complete + wal_retire=Complete
    // disable ledger with index still Pending. The WAL + index are ALREADY
    // plaintext on disk from the real disable, so the resume WAL block is a no-op
    // (wal_retire already Complete) and the index unwrap is an idempotent skip —
    // but the ledger shape drives resume to flip + clear.
    std::fs::remove_file(encryption_state_path(&indexes)).unwrap();
    assert!(read_encryption_state(&indexes).unwrap().is_none());
    {
        let mgr = manager_for(dir.path());
        write_disable_ledger(
            &mgr,
            &key,
            crate::db::rotation::ENABLE_KEY_VERSION,
            true,
            false,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        mark_wal_complete(&mgr).unwrap();
        mark_wal_retire_complete(&mgr).unwrap();
    }
    assert!(indexes.join("rotation.state").exists());

    // Reopen: config sees the encrypted config (no disabled authority) but a
    // pending disable ledger forces the plaintext build; resume finishes.
    {
        let db =
            AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key)).unwrap();
        assert_eq!(db.node_count(), 1);
        assert!(!db.wal.is_encrypted());
    }
    let (_total, _plain, aeix) = classify_index_files(&idx_dir);
    assert_eq!(aeix, 0, "index dir is plaintext after resume");
    let state = read_encryption_state(&indexes).unwrap().unwrap();
    assert!(!state.enabled, "authority flipped to disabled by resume");
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
}

/// C-CLEAR: crash in the flip→clear gap (authority already `disabled`, ledger
/// still present, everything already plaintext). Reopen: the rotation resume
/// paths skip the disable ledger; only `resume_pending_disable` clears it.
#[test]
fn disable_crash_after_authority_before_clear_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");

    {
        let mut db =
            AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key)).unwrap();
        db.create_node("N", PropertyMapBuilder::new().insert("n", "x").build())
            .unwrap();
        db.disable_encryption().unwrap();
    }
    // Re-lay a fully-settled disable ledger, leaving the authority DISABLED.
    {
        let mgr = manager_for(dir.path());
        write_disable_ledger(
            &mgr,
            &key,
            crate::db::rotation::ENABLE_KEY_VERSION,
            true,
            false,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        mark_wal_complete(&mgr).unwrap();
        mark_wal_retire_complete(&mgr).unwrap();
        crate::db::rotation::mark_index_complete(&mgr).unwrap();
    }
    assert!(indexes.join("rotation.state").exists());
    assert!(!read_encryption_state(&indexes).unwrap().unwrap().enabled);

    {
        let db =
            AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key)).unwrap();
        assert_eq!(db.node_count(), 1);
    }
    assert!(
        !indexes.join("rotation.state").exists(),
        "flip->clear gap resume cleared the ledger"
    );
    assert!(!read_encryption_state(&indexes).unwrap().unwrap().enabled);
}

/// Issue #3620 (FIX 1): an interrupted DISABLE resume whose passphrase source
/// secret CHANGED out-of-band between start and resume must be caught by the
/// KCV check with a PRECISE error — instead of degrading to the cryptic
/// downstream AEAD failure when the index `AEIX` → plaintext unwrap tries the
/// wrong (key-B) key. The ledger must be RETAINED so a later open() with the
/// ORIGINAL secret resumes.
///
/// Construction: a real disable strips WAL + index to plaintext; we then
/// re-wrap the index to `AEIX` under MEK-A and re-lay a disable ledger
/// (wal_retire=Complete so the WAL stays plaintext at rest, index=Pending,
/// current_source=passphrase with KCV(MEK-A)); finally the AEKF is swapped to
/// wrap MEK-B under the same passphrase. Pre-fix the resume index unwrap fails
/// with a raw AEAD/decrypt error (NOT mentioning KCV); the fix makes it a
/// precise KCV error caught BEFORE the unwrap pass.
#[test]
fn disable_resume_passphrase_secret_changed_refused_by_kcv() {
    use crate::encryption::factory::Algorithm;
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let idx_dir = index_files_dir(dir.path());

    let pp_path = dir.path().join("mek.aekf");
    crate::encryption::generate_passphrase_key_file(&pp_path, "pass-A", true).unwrap();
    let var = format!("ALETHEIADB_TEST_DISABLE_KCV_{}", std::process::id());
    // SAFETY: test-only, unique var.
    unsafe { std::env::set_var(&var, "pass-A") };
    let pp_source = KeyProviderConfig::PassphraseFile {
        path: pp_path.clone(),
        passphrase_env: var.clone(),
    };
    // An encrypted passphrase config pinned to a CONCRETE algorithm so the
    // manual re-wrap and the resume unwrap agree on the cipher.
    let data_dir = dir.path().to_path_buf();
    let cfg = || {
        AletheiaDBConfig::builder()
            .wal(
                WalConfigBuilder::new()
                    .wal_dir(data_dir.join("wal"))
                    .durability_mode(DurabilityMode::GroupCommit {
                        max_delay_ms: 10,
                        max_batch_size: 200,
                    })
                    .build(),
            )
            .persistence(PersistenceConfig {
                enabled: true,
                data_dir: data_dir.join("indexes"),
                load_on_startup: true,
                ..Default::default()
            })
            .encryption(EncryptionConfig {
                enabled: true,
                algorithm: Algorithm::Aes256Gcm,
                key_provider: pp_source.clone(),
                ..Default::default()
            })
            .build()
    };

    // Encrypted DB, then a real disable → WAL + index become plaintext at rest.
    {
        let mut db = AletheiaDB::with_unified_config(cfg()).unwrap();
        db.create_node("N", PropertyMapBuilder::new().insert("k", "v").build())
            .unwrap();
        db.persist_indexes().unwrap();
        db.disable_encryption().unwrap();
    }
    // Re-wrap the (now plaintext) index files to AEIX under MEK-A, so the
    // resume unwrap has real ciphertext to (fail to) decrypt.
    let mgr = manager_for(dir.path());
    crate::db::rotation::wrap_enable_index_files(
        &mgr,
        &pp_source,
        Algorithm::Aes256Gcm,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    let (_t, _p, aeix_before) = classify_index_files(&idx_dir);
    assert!(aeix_before > 0, "index re-wrapped to AEIX under MEK-A");

    // Remove the disabled authority so the pending ledger drives the resume,
    // and re-lay a disable ledger (KCV stamped from MEK-A) with the WAL fully
    // retired (plaintext at rest) and the index unwrap still Pending.
    std::fs::remove_file(encryption_state_path(&indexes)).unwrap();
    write_disable_ledger(
        &mgr,
        &pp_source,
        crate::db::rotation::ENABLE_KEY_VERSION,
        true,
        false,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    mark_wal_complete(&mgr).unwrap();
    mark_wal_retire_complete(&mgr).unwrap();
    assert!(indexes.join("rotation.state").exists());

    // Out-of-band: swap the AEKF to wrap a DIFFERENT MEK-B under the same
    // passphrase. The recorded source now yields MEK-B (KCV mismatch).
    crate::encryption::generate_passphrase_key_file(&pp_path, "pass-A", true).unwrap();

    // Reopen: resume_pending_disable must refuse at the KCV check.
    let result = AletheiaDB::with_unified_config(cfg());
    // SAFETY: test-only cleanup.
    unsafe { std::env::remove_var(&var) };

    let Err(err) = result else {
        panic!("resume must refuse a changed source secret (returned Ok)");
    };
    let msg = format!("{err}");
    assert!(
        msg.contains("KCV") && msg.to_lowercase().contains("does not match"),
        "expected a precise KCV-mismatch error (not a raw AEAD failure), got: {msg}"
    );
    assert!(
        indexes.join("rotation.state").exists(),
        "ledger must be RETAINED after a KCV mismatch (resumable with the original secret)"
    );
}

/// COLD driver round-trip: an encrypted cold value is unwrapped to bare by the
/// disable driver, and a reopen (plaintext cold) reads the identical record.
#[test]
fn disable_cold_acv1_to_bare_roundtrip() {
    use crate::core::version::EntityVersion;
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let cold_vid = 9101u64;

    {
        let mut db =
            AletheiaDB::with_unified_config(encrypted_durable_config_with_cold(dir.path(), &key))
                .unwrap();
        db.create_node("Hot", PropertyMapBuilder::new().insert("h", "1").build())
            .unwrap();
        seed_encrypted_cold_node(&db, cold_vid, 500, "Carol");
        db.persist_indexes().unwrap();

        let report = db.disable_encryption().unwrap();
        assert!(report.cold_migrated, "cold tier in scope → migrated");

        // On-disk cold value is now BARE (no ACV1 wrapper).
        let tiered = db.historical.read().tiered_storage_arc().unwrap();
        assert!(
            !tiered
                .cold_storage()
                .raw_node_value_is_acv1_for_test(cold_vid),
            "cold value unwrapped to bare after disable"
        );
    }

    // Reopen under the flipped (disabled) authority: the cold store is built
    // plaintext, the bare value reads back as the identical record.
    {
        let db =
            AletheiaDB::with_unified_config(encrypted_durable_config_with_cold(dir.path(), &key))
                .unwrap();
        assert!(
            !db.wal.is_encrypted(),
            "reopen honors the disabled authority"
        );
        let tiered = db.historical.read().tiered_storage_arc().unwrap();
        let cold = tiered.cold_storage();
        assert!(!cold.is_encrypted(), "cold tier built plaintext on reopen");
        assert!(
            !cold.raw_node_value_is_acv1_for_test(cold_vid),
            "cold value stays bare across reopen"
        );
        let loaded = cold
            .get_node_version(crate::core::id::VersionId::new(cold_vid).unwrap())
            .unwrap()
            .expect("bare cold value reads on reopen");
        assert_eq!(loaded.version_id().as_u64(), cold_vid);
    }
    let state = read_encryption_state(&indexes).unwrap().unwrap();
    assert!(!state.enabled);
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
}

/// C-COLD crash: crash right after the disable ledger (cold in scope) with every
/// layer — WAL, index, AND cold — still encrypted. Reopen must resume ALL layers:
/// strip+retire the WAL, unwrap the index, unwrap the cold `ACV1` values (via
/// `resume_pending_disable_cold`, after the cold store is wired under the decrypt
/// DEK), then flip the authority to disabled + clear the ledger.
#[test]
fn disable_cold_crash_after_ledger_resumes() {
    use crate::core::version::EntityVersion;
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let cold_vid = 9202u64;

    {
        let db =
            AletheiaDB::with_unified_config(encrypted_durable_config_with_cold(dir.path(), &key))
                .unwrap();
        db.create_node("Hot", PropertyMapBuilder::new().insert("h", "1").build())
            .unwrap();
        seed_encrypted_cold_node(&db, cold_vid, 500, "Carol");
        db.persist_indexes().unwrap();
    }
    // Simulate a crash right after the ledger was written: WAL + index + cold all
    // Pending, all bytes still encrypted, authority still enabled.
    write_disable_ledger(
        &manager_for(dir.path()),
        &key,
        crate::db::rotation::ENABLE_KEY_VERSION,
        true, // index in scope
        true, // cold in scope
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    assert!(indexes.join("rotation.state").exists());

    // Reopen #1 (resume): completes WAL + index inline, defers cold to after the
    // cold store is wired, then unwraps cold + flips + clears the ledger. The
    // on-disk cold value is now BARE (checked via the raw read, which does not
    // decrypt). NB: cold VALUE reads on this resuming session would fail — the
    // cold store still carries the decrypt keyring (see the cold-resume sharp
    // edge on `resume_pending_disable_cold`) — so we only assert the durable
    // (raw + authority + ledger) state here.
    {
        let db =
            AletheiaDB::with_unified_config(encrypted_durable_config_with_cold(dir.path(), &key))
                .unwrap();
        assert!(!db.wal.is_encrypted(), "resume stripped the WAL");
        let tiered = db.historical.read().tiered_storage_arc().unwrap();
        assert!(
            !tiered
                .cold_storage()
                .raw_node_value_is_acv1_for_test(cold_vid),
            "resume unwrapped the cold value to bare on disk"
        );
    }
    let state = read_encryption_state(&indexes).unwrap().unwrap();
    assert!(
        !state.enabled,
        "authority flipped to disabled after cold unwrap"
    );
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");

    // Reopen #2 (clean, authority=disabled → plaintext cold): the bare cold value
    // now reads back as the identical record — the one-extra-reopen the cold
    // resume contract documents.
    {
        let db =
            AletheiaDB::with_unified_config(encrypted_durable_config_with_cold(dir.path(), &key))
                .unwrap();
        let tiered = db.historical.read().tiered_storage_arc().unwrap();
        let cold = tiered.cold_storage();
        assert!(
            !cold.is_encrypted(),
            "cold tier built plaintext on clean reopen"
        );
        let loaded = cold
            .get_node_version(crate::core::id::VersionId::new(cold_vid).unwrap())
            .unwrap()
            .expect("bare cold value reads on clean reopen");
        assert_eq!(loaded.version_id().as_u64(), cold_vid);
    }
}

/// Persisting through a QUIESCED post-disable handle is fail-closed and does NOT
/// corrupt the freshly-unwrapped plaintext snapshot (mirror of the enable guard).
#[test]
fn persist_on_quiesced_post_disable_handle_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let mut db =
        AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key)).unwrap();
    db.create_node("N", PropertyMapBuilder::new().build())
        .unwrap();
    db.disable_encryption().unwrap();
    // WAL is now plaintext but this handle's index manager still carries the
    // encrypted keyring — a persist would write AEIX over plaintext. Refused.
    let err = db.persist_indexes().unwrap_err();
    assert!(
        matches!(err, crate::core::error::Error::FailedPrecondition(_)),
        "persist on a post-disable quiesced handle must be fail-closed, got: {err:?}"
    );
}

/// FIX 1 (Issue #3616 PR4 review): a disable that FAILS at the cold-unwrap step
/// leaves the handle QUIESCED with WAL plaintext + index-manager keyring `Some` +
/// index files ALREADY plaintext on disk + authority STILL `enabled` (never
/// flipped) + a pending `direction=disable` ledger. On that errored handle a
/// persist gated on the authority ALONE reads `enabled` and would WRONGLY rewrite
/// `AEIX` over the plaintext snapshot. The guard must ALSO fail-close on the
/// pending disable ledger — this test proves it does.
#[test]
fn persist_on_failed_disable_authority_still_enabled_is_refused() {
    use crate::db::encryption_state::{EncryptionState, write_encryption_state_durable};
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let idx_dir = index_files_dir(dir.path());

    let mut db =
        AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key)).unwrap();
    db.create_node("N", PropertyMapBuilder::new().insert("n", "x").build())
        .unwrap();

    // A real disable unwraps the index to PLAINTEXT on disk and leaves this handle
    // quiesced (WAL plaintext live, manager keyring still `Some`). This is the
    // simplest faithful way to reach a plaintext-index-on-disk + keyring-`Some`
    // handle; we then rewind the durable state to the errored PRE-flip shape.
    db.disable_encryption().unwrap();
    let (total, plain, aeix) = classify_index_files(&idx_dir);
    assert!(
        total > 0 && aeix == 0 && plain == total,
        "index is fully plaintext on disk after the real disable"
    );

    // Rewind to the errored PRE-flip state: authority STILL `enabled` (exactly as
    // it is when the cold-unwrap step fails before the commit-point flip) and a
    // pending disable ledger with cold still Pending. Writing `enabled` DEFEATS the
    // old authority-only clause (`is_some_and(|s| !s.enabled)` is false), so ONLY
    // the new disable-ledger clause can fail-close here.
    write_encryption_state_durable(&indexes, &EncryptionState::enabled(key.clone())).unwrap();
    assert!(
        read_encryption_state(&indexes).unwrap().unwrap().enabled,
        "authority is enabled again (the errored pre-flip shape)"
    );
    write_disable_ledger(
        &manager_for(dir.path()),
        &key,
        crate::db::rotation::ENABLE_KEY_VERSION,
        true, // index in scope
        true, // cold in scope, still Pending (mirrors a cold-unwrap failure)
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    assert!(
        indexes.join("rotation.state").exists(),
        "disable ledger present"
    );

    // Persist through the errored handle is REFUSED (fail-closed on the disable
    // ledger, despite the authority reading `enabled`).
    let err = db.persist_indexes().unwrap_err();
    assert!(
        matches!(err, crate::core::error::Error::FailedPrecondition(_)),
        "persist on a failed-disable handle (authority still enabled + pending \
             disable ledger) must be fail-closed, got: {err:?}"
    );

    // And it wrote NO `AEIX` over the plaintext snapshot.
    let (total2, plain2, aeix2) = classify_index_files(&idx_dir);
    assert_eq!(aeix2, 0, "refused persist wrote no AEIX index file");
    assert_eq!(plain2, total2, "index dir stays fully plaintext");
    assert!(total2 >= total, "no index file was lost");
}

/// T1 (Issue #3616 PR4 review): end-to-end disable over a DB with EDGES and a
/// VECTOR INDEX — the likeliest real-world data-loss surface, since adjacency
/// bytes and usearch bytes must round-trip through the encrypted→plaintext
/// migration. A reopen must read back every node, every edge, a traversal, AND
/// `find_similar` as plaintext, with no `AEIX` index file or encrypted WAL segment
/// surviving.
#[test]
fn disable_preserves_edges_and_vector_index_end_to_end() {
    use crate::db::similarity_query::SimilarityQuery;
    use crate::index::vector::{DistanceMetric, HnswConfig};
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let idx_dir = index_files_dir(dir.path());
    let wal_dir = dir.path().join("wal");

    // Clearly separated directions so cosine ordering is unambiguous: n1 is near
    // n0, n2 is orthogonal to n0.
    let emb_n0 = vec![1.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let emb_n1 = vec![0.95f32, 0.05, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let emb_n2 = vec![0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0];

    let (n0, n1, n2);
    {
        let mut db =
            AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key)).unwrap();
        assert!(db.wal.is_encrypted(), "starts encrypted");

        db.vector_index("embedding")
            .hnsw(HnswConfig::new(8, DistanceMetric::Cosine))
            .enable()
            .unwrap();

        n0 = db
            .create_node(
                "Doc",
                PropertyMapBuilder::new()
                    .insert("t", "rust")
                    .insert_vector("embedding", &emb_n0)
                    .build(),
            )
            .unwrap();
        n1 = db
            .create_node(
                "Doc",
                PropertyMapBuilder::new()
                    .insert("t", "python")
                    .insert_vector("embedding", &emb_n1)
                    .build(),
            )
            .unwrap();
        n2 = db
            .create_node(
                "Doc",
                PropertyMapBuilder::new()
                    .insert("t", "go")
                    .insert_vector("embedding", &emb_n2)
                    .build(),
            )
            .unwrap();

        db.create_edge(
            n0,
            n1,
            "LINKS",
            PropertyMapBuilder::new().insert("w", "1").build(),
        )
        .unwrap();
        db.create_edge(n1, n2, "LINKS", PropertyMapBuilder::new().build())
            .unwrap();

        assert_eq!(db.node_count(), 3);
        assert_eq!(db.edge_count(), 2);
        assert!(
            !db.similarity_search(SimilarityQuery::from_node(n0).k(2))
                .unwrap()
                .is_empty(),
            "vector search works before disable (baseline)"
        );

        let report = db.disable_encryption().unwrap();
        assert!(report.wal_migrated && report.index_migrated);
        assert!(!db.wal.is_encrypted(), "WAL live-plaintext after disable");
    }

    // No `AEIX` index file, no encrypted WAL segment survives.
    let (total, plain, aeix) = classify_index_files(&idx_dir);
    assert!(total > 0, "disable persisted an index snapshot");
    assert_eq!(aeix, 0, "no AEIX index file survives disable");
    assert_eq!(plain, total, "every index file is plaintext");
    assert!(
        !any_encrypted_wal_segment(&wal_dir),
        "no encrypted WAL segment survives disable"
    );

    // Reopen under the flipped authority: graph + vector index survive as plaintext.
    let db = AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key)).unwrap();
    assert!(
        !db.wal.is_encrypted(),
        "reopen honors the disabled authority"
    );
    assert_eq!(db.node_count(), 3, "nodes survive reopen");
    assert_eq!(db.edge_count(), 2, "edges survive reopen");

    // Traversal (adjacency) survives the round-trip.
    let out0 = db.get_outgoing_edges(n0);
    assert_eq!(out0.len(), 1, "n0 keeps its single outgoing edge");
    let e = db.get_edge(out0[0]).unwrap();
    assert_eq!(e.source, n0, "edge source preserved");
    assert_eq!(e.target, n1, "edge target preserved");
    assert_eq!(
        db.get_outgoing_edges(n1).len(),
        1,
        "n1 keeps its single outgoing edge"
    );

    // Vector index restored + `find_similar` works as plaintext, with the correct
    // nearest neighbor (proving the usearch bytes round-tripped, not just that the
    // index exists).
    assert!(
        db.is_vector_index_enabled_for("embedding"),
        "vector index restored on reopen"
    );
    let similar = db
        .similarity_search(SimilarityQuery::from_node(n0).k(2))
        .unwrap();
    assert!(
        !similar.is_empty(),
        "similarity_search works after disable + reopen"
    );
    // `from_node` excludes the query node, so the top hit is the true nearest
    // neighbor — proving the usearch bytes round-tripped, not just that the index
    // exists.
    assert_eq!(
        similar[0].0, n1,
        "nearest neighbor preserved through the plaintext round-trip"
    );
}

/// T2 (Issue #3616 PR4 review): `disable_encryption` refuses a secret-backed key
/// source (Passphrase/KMS/Vault) up front — the ledger can only persist a
/// non-secret File/Env reference, so a resumed disable could not rebuild the
/// decrypt cipher. The refusal must be a `FailedPrecondition` that writes NO
/// ledger (it precedes `write_disable_ledger`).
#[test]
fn disable_from_passphrase_source_succeeds() {
    // Issue #3620: a DB encrypted under a passphrase (secret-backed) source
    // can now be DISABLED — the durable `version=3` ledger records the full
    // config so a resumed disable can rebuild the decrypt cipher via
    // `build_provider().get_mek()`. (The origin #3602 finding-G refusal is
    // lifted.)
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let pp_path = dir.path().join("mek.aekf");
    crate::encryption::generate_passphrase_key_file(&pp_path, "correct horse", false).unwrap();
    let var = format!("ALETHEIADB_TEST_DISABLE_PP_{}", std::process::id());
    // SAFETY: test-only, unique var name prevents races.
    unsafe { std::env::set_var(&var, "correct horse") };

    let pp_source = KeyProviderConfig::PassphraseFile {
        path: pp_path,
        passphrase_env: var.clone(),
    };
    let cfg = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .durability_mode(DurabilityMode::GroupCommit {
                    max_delay_ms: 10,
                    max_batch_size: 200,
                })
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: indexes.clone(),
            load_on_startup: true,
            ..Default::default()
        })
        .encryption(EncryptionConfig {
            enabled: true,
            algorithm: crate::encryption::factory::Algorithm::default(),
            key_provider: pp_source,
            ..Default::default()
        })
        .build();

    let result = (|| {
        let mut db = AletheiaDB::with_unified_config(cfg)?;
        db.create_node("N", PropertyMapBuilder::new().insert("n", "x").build())?;
        db.persist_indexes()?;
        db.disable_encryption()?;
        crate::core::error::Result::Ok(())
    })();
    // SAFETY: test-only cleanup.
    unsafe { std::env::remove_var(&var) };

    result.expect("disabling a passphrase-encrypted DB must succeed after #3620");
    assert!(
        read_encryption_state(&indexes)
            .unwrap()
            .map(|s| !s.enabled)
            .unwrap_or(true),
        "the durable authority must record the DB as no longer encrypted"
    );
}

/// T3 (Issue #3616 PR4 review): the loud
/// [`fail_if_pending_disable_cold_without_tier`] guard. A pending disable ledger
/// records a `cold=Pending` layer, but a reopen configures NO cold tier — this
/// would otherwise wedge (authority never flips, no diagnostic). The reopen must
/// instead fail with an actionable `FailedPrecondition`.
#[test]
fn disable_pending_cold_without_tier_fails_loudly_not_wedged() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");

    {
        let db =
            AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key)).unwrap();
        db.create_node("N", PropertyMapBuilder::new().insert("n", "x").build())
            .unwrap();
        db.persist_indexes().unwrap();
    }
    // Lay a disable ledger recording a cold layer as Pending (cold_in_scope=true),
    // simulating an interrupted disable of a cold-tier DB.
    write_disable_ledger(
        &manager_for(dir.path()),
        &key,
        crate::db::rotation::ENABLE_KEY_VERSION,
        true, // index in scope
        true, // cold in scope → Pending
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    assert!(indexes.join("rotation.state").exists());

    // Reopen WITHOUT a cold tier configured: the guard converts the silent-wedge
    // case into an actionable FailedPrecondition.
    let err = AletheiaDB::with_unified_config(encrypted_durable_config(dir.path(), &key))
        .expect_err("reopen with a pending cold-disable ledger but no cold tier must fail");
    match err {
        crate::core::error::Error::FailedPrecondition(msg) => {
            assert!(
                msg.contains("cold tier"),
                "error names the missing cold tier, got: {msg}"
            );
        }
        other => panic!("expected FailedPrecondition, got: {other:?}"),
    }
}
