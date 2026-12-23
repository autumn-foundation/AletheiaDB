use super::enable_test_hooks;
use crate::config::{AletheiaDBConfig, WalConfigBuilder};
use crate::db::encryption_state::{encryption_state_path, read_encryption_state};
use crate::db::rotation::write_enable_ledger;
use crate::encryption::config::KeyProviderConfig;
use crate::encryption::key_provider::FileKeyProvider;
use crate::storage::index_persistence::{IndexPersistenceManager, PersistenceConfig};
use crate::storage::wal::DurabilityMode;
use crate::{AletheiaDB, PropertyMapBuilder};
use std::path::Path;
use std::sync::Arc;

fn plaintext_durable_config(data_dir: &Path) -> AletheiaDBConfig {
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
        .build()
}

/// Like [`plaintext_durable_config`] but with a CONCRETE (non-`Auto`)
/// `encryption.algorithm` while `enabled=false` — the natural "pre-configure the
/// algorithm, then turn it on" operator workflow (Issue #3616 PR3 algorithm pin).
fn plaintext_durable_config_with_algorithm(
    data_dir: &Path,
    algorithm: crate::encryption::factory::Algorithm,
) -> AletheiaDBConfig {
    let mut cfg = plaintext_durable_config(data_dir);
    cfg.encryption = crate::encryption::config::EncryptionConfig {
        enabled: false,
        algorithm,
        ..Default::default()
    };
    cfg
}

fn key_source_at(dir: &Path) -> KeyProviderConfig {
    let key_path = dir.join("mek.key");
    FileKeyProvider::generate_key_file(&key_path).expect("generate key file");
    KeyProviderConfig::File { path: key_path }
}

/// A manager rooted at the same `indexes` dir the durable config uses (its
/// `persistence.data_dir` == the manager `base_path`).
fn manager_for(data_dir: &Path) -> Arc<IndexPersistenceManager> {
    Arc::new(IndexPersistenceManager::new(data_dir.join("indexes")))
}

/// Like [`plaintext_durable_config`] but WITH a plaintext cold (redb) tier, so
/// the enable cold bare→ACV1 wrap pass is exercised.
fn plaintext_durable_config_with_cold(data_dir: &Path) -> AletheiaDBConfig {
    use crate::config::HistoricalConfigBuilder;
    use std::time::Duration;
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
        .build()
}

/// The `indexes/` dir under the manager base path (where the actual index
/// files live; the control-plane `rotation.state`/`encryption.state` sit one
/// level up in the base dir).
fn index_files_dir(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("indexes").join("indexes")
}

/// Count the index files under `dir`, returning (total, plaintext_count,
/// aeix_count) — walking recursively and skipping atomic-write scratch files.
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

/// Seed a bare (plaintext, unwrapped) node version directly into the cold
/// store of `db`, returning its version-id `u64`.
fn seed_bare_cold_node(db: &AletheiaDB, vid_u64: u64, node_id: u64, name: &str) -> u64 {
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
    assert!(!cold.is_encrypted(), "seed store is plaintext");
    cold.store_node_version(&node).unwrap();
    assert!(
        !cold.raw_node_value_is_acv1_for_test(vid_u64),
        "seeded cold value must be bare (not ACV1) before enable"
    );
    vid_u64
}

fn node_count_after_reopen(data_dir: &Path) -> usize {
    let db = AletheiaDB::with_unified_config(plaintext_durable_config(data_dir)).unwrap();
    db.node_count()
}

/// Happy path: enable encrypts the WAL, flips the authority, and clears the
/// ledger; the reopened database reads back its data and the WAL is encrypted.
#[test]
fn enable_encryption_encrypts_wal_flips_authority_clears_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");

    {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node("Person", PropertyMapBuilder::new().insert("n", "a").build())
            .unwrap();
        assert!(!db.wal.is_encrypted(), "starts plaintext");

        let report = db.enable_encryption(key.clone()).unwrap();
        assert!(report.wal_migrated);
        assert!(report.index_migrated && report.checkpoint_migrated);
        assert!(!report.cold_migrated, "no cold tier in this config");
        assert!(db.wal.is_encrypted(), "WAL live-encrypted after enable");

        // Authority flipped on disk.
        let state = read_encryption_state(&indexes).unwrap().unwrap();
        assert!(state.enabled);
        assert_eq!(state.key_source, Some(key.clone()));
        // Ledger cleared.
        assert!(!indexes.join("rotation.state").exists());
    }

    // Reopen under the flipped authority: data survives, WAL is encrypted.
    let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    assert_eq!(db.node_count(), 1, "node survives reopen via encrypted WAL");
    assert!(db.wal.is_encrypted(), "reopen honors the durable authority");
    drop(db);

    // Whole-directory sweep: complementing the per-file round-trip magic asserts
    // elsewhere, sweep the ENTIRE index data dir and assert NOT ONE persisted
    // index file (bitcode manifest/interner/graph/temporal/temporal_adjacency/
    // vector-meta + native usearch files) still begins with plaintext bytes —
    // every one carries the `AEIX` header. This is the guard against a future
    // NEW persist path that uses the plaintext writer instead of the cipher-aware
    // one: such a path compiles fine and silently writes PLAINTEXT, and only a
    // full-dir scan (not a targeted round-trip on the files we happen to know
    // about) catches it.
    let idx_dir = index_files_dir(dir.path());
    let (total, plain, aeix) = classify_index_files(&idx_dir);
    assert!(
        total > 0,
        "enable + reopen persisted an encrypted index snapshot to sweep"
    );
    assert_eq!(
        plain, 0,
        "no plaintext index file survives enable (whole-dir sweep)"
    );
    assert_eq!(
        aeix, total,
        "every persisted index file is AEIX after enable"
    );
}

/// `persist_on_shutdown: false` covers only the close. Enable stops the worker
/// too, and encrypts the snapshot that stop writes, so it still persists.
#[test]
fn enable_encryption_persists_with_shutdown_persist_off() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let mut config = plaintext_durable_config(dir.path());
    config.persistence.persist_on_shutdown = false;

    let mut db = AletheiaDB::with_unified_config(config).unwrap();
    db.create_node("Person", PropertyMapBuilder::new().insert("n", "a").build())
        .unwrap();
    db.enable_encryption(key).unwrap();

    let (total, plain, aeix) = classify_index_files(&index_files_dir(dir.path()));
    assert!(total > 0, "enable persisted an index snapshot");
    assert_eq!((plain, aeix), (0, total));
    drop(db);

    assert_eq!(node_count_after_reopen(dir.path()), 1);
}

/// T5 (Issue #3708): writes through the SAME live handle after enable — a
/// `create_edge` plus further node writes — commit through the now-encrypted
/// WAL + installed index keyring, persist as `AEIX` (never plaintext), and
/// survive a reopen. `enable_encryption` takes `&mut self`, so a write can
/// never *race* the migration on the same handle (the borrow checker forbids
/// it); this proves the post-migration write path is correct and durable with
/// no reopen.
#[test]
fn live_writes_after_enable_persist_encrypted_and_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let idx_dir = index_files_dir(dir.path());

    {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        let a = db
            .create_node("Person", PropertyMapBuilder::new().insert("n", "a").build())
            .unwrap();
        let b = db
            .create_node("Person", PropertyMapBuilder::new().insert("n", "b").build())
            .unwrap();
        db.persist_indexes().unwrap();

        db.enable_encryption(key.clone()).unwrap();

        // Live edge + node writes on the encrypted handle (no reopen).
        db.create_edge(a, b, "KNOWS", PropertyMapBuilder::new().build())
            .unwrap();
        db.create_node("Person", PropertyMapBuilder::new().insert("n", "c").build())
            .unwrap();
        db.persist_indexes().expect("live persist succeeds");

        // Every persisted index file is AEIX (the live write path never wrote
        // plaintext over the encrypted snapshot).
        let (total, plain, aeix) = classify_index_files(&idx_dir);
        assert!(total > 0);
        assert_eq!(plain, 0, "no plaintext index file from the live write path");
        assert_eq!(aeix, total);
    }

    // Reopen: the edge + all three nodes survive, WAL still encrypted.
    let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    assert_eq!(db.node_count(), 3, "live post-enable writes survive reopen");
    assert!(db.wal.is_encrypted());
}

/// Enabling an ephemeral (in-memory) database is refused.
#[test]
fn enable_encryption_refuses_ephemeral() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let mut db = AletheiaDB::new().unwrap();
    let err = db.enable_encryption(key).unwrap_err();
    assert!(matches!(
        err,
        crate::core::error::Error::FailedPrecondition(_)
    ));
}

/// Enabling twice is refused (already-encrypted precondition).
#[test]
fn enable_encryption_refuses_when_already_encrypted() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    db.enable_encryption(key.clone()).unwrap();
    let err = db.enable_encryption(key).unwrap_err();
    assert!(matches!(
        err,
        crate::core::error::Error::FailedPrecondition(_)
    ));
}

/// Issue #3620: a passphrase (secret-backed) key source is NO LONGER refused
/// up front — the durable `version=3` ledger round-trips it. Enabling to a
/// valid passphrase source succeeds (the guard the origin #3602 finding G
/// introduced is lifted here); the durable authority records the DB encrypted.
#[test]
fn enable_encryption_to_passphrase_source_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    // A real passphrase-wrapped (`AEKF`) key file + its passphrase in a
    // uniquely-named env var (parallel-test safe).
    let pp_path = dir.path().join("mek.aekf");
    crate::encryption::generate_passphrase_key_file(&pp_path, "correct horse", false).unwrap();
    let var = format!("ALETHEIADB_TEST_ENABLE_PP_{}", std::process::id());
    // SAFETY: test-only, unique var name prevents races.
    unsafe { std::env::set_var(&var, "correct horse") };

    let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    let result = db.enable_encryption(KeyProviderConfig::PassphraseFile {
        path: pp_path,
        passphrase_env: var.clone(),
    });
    // SAFETY: test-only cleanup.
    unsafe { std::env::remove_var(&var) };

    result.expect("enabling to a passphrase source must succeed after #3620");
    assert!(
        read_encryption_state(&dir.path().join("indexes"))
            .unwrap()
            .map(|s| s.enabled)
            .unwrap_or(false),
        "the durable authority must record the DB as encrypted"
    );
}

/// Issue #3620: with the up-front variant refusal lifted, enabling to a
/// passphrase source whose secret is UNAVAILABLE fails LOUD (a provider error
/// naming the missing env var) — never the old "not supported (file/env only)"
/// precondition, and never a silent success.
#[test]
fn enable_encryption_to_passphrase_missing_secret_fails_loud() {
    let dir = tempfile::tempdir().unwrap();
    let var = format!("ALETHEIADB_TEST_ENABLE_PP_MISSING_{}", std::process::id());
    // SAFETY: test-only cleanup ensures the var is absent.
    unsafe { std::env::remove_var(&var) };
    let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    let err = db
        .enable_encryption(KeyProviderConfig::PassphraseFile {
            path: dir.path().join("mek.aekf"),
            passphrase_env: var,
        })
        .unwrap_err();
    let msg = format!("{err}");
    assert!(
        !msg.contains("only file/env references"),
        "the old File/Env-only refusal must be gone, got: {msg}"
    );
}

/// Issue #3620 (FIX 1): an interrupted ENABLE resume whose passphrase source
/// secret CHANGED out-of-band between start and resume must be REFUSED by the
/// KCV check — never silently wrapping the still-plaintext index files under
/// the new (key-B) key and flipping key-B in as authority. The ledger must be
/// RETAINED so a later open() with the ORIGINAL secret resumes losslessly.
///
/// Construction: a plaintext DB with a persisted (plaintext) index snapshot;
/// an enable ledger stamped with the KCV of MEK-A (index=Pending); then the
/// AEKF is swapped out-of-band to wrap a DIFFERENT MEK-B under the same
/// passphrase. Pre-fix the reopen SUCCEEDS (it wraps the plaintext index under
/// MEK-B and reads it back consistently — silent split-key corruption); the
/// fix makes the reopen fail with a precise KCV error. (We keep the index
/// fully plaintext rather than a real mid-wrap mix so that the pre-fix reopen
/// *succeeds* — the property being proven — instead of erroring later on an
/// undecryptable key-A file.)
#[test]
fn enable_resume_passphrase_secret_changed_refused_by_kcv() {
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let idx_dir = index_files_dir(dir.path());

    // Plaintext DB with a persisted plaintext index snapshot.
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node("N", PropertyMapBuilder::new().insert("k", "v").build())
            .unwrap();
        db.persist_indexes().unwrap();
    }
    let (total0, plain0, aeix0) = classify_index_files(&idx_dir);
    assert!(
        total0 > 0 && aeix0 == 0 && plain0 == total0,
        "index starts plaintext"
    );

    // Passphrase source wrapping MEK-A; its passphrase in a unique env var.
    let pp_path = dir.path().join("mek.aekf");
    crate::encryption::generate_passphrase_key_file(&pp_path, "pass-A", true).unwrap();
    let var = format!("ALETHEIADB_TEST_ENABLE_KCV_{}", std::process::id());
    // SAFETY: test-only, unique var.
    unsafe { std::env::set_var(&var, "pass-A") };
    let pp_source = KeyProviderConfig::PassphraseFile {
        path: pp_path.clone(),
        passphrase_env: var.clone(),
    };

    // Lay a pending-enable ledger (index=Pending). Its KCV is stamped from
    // MEK-A (the AEKF currently on disk).
    write_enable_ledger(
        &manager_for(dir.path()),
        &pp_source,
        true,
        false,
        crate::encryption::factory::Algorithm::Auto,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    assert!(indexes.join("rotation.state").exists());

    // Out-of-band: replace the AEKF with one wrapping a DIFFERENT MEK-B under
    // the same passphrase. The source now yields MEK-B (KCV mismatch).
    crate::encryption::generate_passphrase_key_file(&pp_path, "pass-A", true).unwrap();

    // Reopen: resume_pending_enable must REFUSE at the KCV check.
    let result = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path()));
    // SAFETY: test-only cleanup.
    unsafe { std::env::remove_var(&var) };

    let Err(err) = result else {
        panic!("resume must refuse a changed source secret (returned Ok)");
    };
    let msg = format!("{err}");
    assert!(
        msg.contains("KCV") && msg.to_lowercase().contains("does not match"),
        "expected a precise KCV-mismatch error, got: {msg}"
    );
    assert!(
        indexes.join("rotation.state").exists(),
        "ledger must be RETAINED after a KCV mismatch (resumable with the original secret)"
    );
    // No key-B wrap applied: the index dir is still fully plaintext, and the
    // authority was NOT flipped to the wrong key.
    let (total1, plain1, aeix1) = classify_index_files(&idx_dir);
    assert_eq!(
        (total1, plain1, aeix1),
        (total0, plain0, aeix0),
        "no index file may be wrapped under the wrong (key-B) key"
    );
    assert!(
        read_encryption_state(&indexes).unwrap().is_none(),
        "authority must NOT be flipped on a refused resume"
    );
}

/// A1: `map_wal_install_err` reclassifies ONLY the distinguishable
/// double-install rejection to `FailedPrecondition`; a genuine WAL I/O fault
/// (a plain `WalError`) is passed through unchanged and is NEVER mislabeled as
/// the non-retriable "already encrypted" precondition.
#[test]
fn map_wal_install_err_distinguishes_double_install_from_io_fault() {
    use crate::core::error::{Error, StorageError};

    // The seam's double-install rejection → FailedPrecondition ("already encrypted").
    let double_install = Error::Storage(StorageError::WalKeyringAlreadyInstalled {
        reason: "a WAL keyring is already installed".to_string(),
    });
    let mapped = super::map_wal_install_err(double_install);
    match mapped {
        Error::FailedPrecondition(msg) => {
            assert!(
                msg.contains("already encrypted"),
                "double-install maps to the already-encrypted precondition, got: {msg}"
            );
        }
        other => panic!("expected FailedPrecondition, got: {other:?}"),
    }

    // A genuine WAL I/O / seal fault must fall through UNCHANGED (INTERNAL-class),
    // never becoming a false "already encrypted" precondition.
    let io_fault = Error::Storage(StorageError::WalError {
        reason: "failed to fsync sealed segment: disk full".to_string(),
    });
    let mapped = super::map_wal_install_err(io_fault);
    match mapped {
        Error::Storage(StorageError::WalError { reason }) => {
            assert!(reason.contains("disk full"), "genuine I/O fault preserved");
        }
        other => panic!("I/O WalError must not be reclassified, got: {other:?}"),
    }
}

/// T15 (Issue #3708): `map_index_install_err` reclassifies ONLY the
/// distinguishable double-install rejection to `FailedPrecondition`; a genuine
/// fault is passed through UNCHANGED (INTERNAL-class), never mislabeled as the
/// non-retriable "already installed" precondition. Mirrors the WAL unit test.
#[test]
fn map_index_install_err_distinguishes_double_install_from_io_fault() {
    use crate::core::error::{Error, StorageError};

    let double = Error::Storage(StorageError::IndexKeyringAlreadyInstalled {
        reason: "an index keyring is already installed".to_string(),
    });
    match super::map_index_install_err(double) {
        Error::FailedPrecondition(msg) => assert!(
            msg.contains("already installed"),
            "double-install maps to the already-installed precondition, got: {msg}"
        ),
        other => panic!("expected FailedPrecondition, got: {other:?}"),
    }

    let genuine = Error::Storage(StorageError::InconsistentState {
        reason: "a genuine index fault".to_string(),
    });
    match super::map_index_install_err(genuine) {
        Error::Storage(StorageError::InconsistentState { reason }) => {
            assert!(reason.contains("genuine"), "genuine fault preserved");
        }
        other => panic!("genuine fault must pass through unchanged, got: {other:?}"),
    }
}

/// T15 (Issue #3708): the cold-tier mirror of the above — `map_cold_install_err`
/// reclassifies ONLY `ColdKeyringAlreadyInstalled`; a genuine fault passes
/// through unchanged.
#[test]
fn map_cold_install_err_distinguishes_double_install_from_io_fault() {
    use crate::core::error::{Error, StorageError};

    let double = Error::Storage(StorageError::ColdKeyringAlreadyInstalled {
        reason: "a cold keyring is already installed".to_string(),
    });
    match super::map_cold_install_err(double) {
        Error::FailedPrecondition(msg) => assert!(
            msg.contains("already installed"),
            "double-install maps to the already-installed precondition, got: {msg}"
        ),
        other => panic!("expected FailedPrecondition, got: {other:?}"),
    }

    let genuine = Error::Storage(StorageError::InconsistentState {
        reason: "a genuine cold fault".to_string(),
    });
    match super::map_cold_install_err(genuine) {
        Error::Storage(StorageError::InconsistentState { reason }) => {
            assert!(reason.contains("genuine"), "genuine fault preserved");
        }
        other => panic!("genuine fault must pass through unchanged, got: {other:?}"),
    }
}

/// T14 / P7 (Issue #3708): re-invoking the live index install on a handle whose
/// keyring is already `Some` is an IDEMPOTENT continue — the driver helper
/// treats the seam's `IndexKeyringAlreadyInstalled` rejection as "already done",
/// not a hard error, so a partial-in-process retry converges without a
/// double-wrap. The raw seam still surfaces the distinguished rejection (proof
/// the helper swallows exactly that signal, not a real fault).
#[test]
fn double_install_is_idempotent_on_reinvoke() {
    use crate::encryption::factory::Algorithm;
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let manager = manager_for(dir.path());
    let algorithm = Algorithm::default();

    // First live install: None -> Some.
    super::install_enable_index_keyring(
        &manager,
        crate::db::rotation::build_enable_index_cipher(
            &key,
            algorithm,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap(),
    )
    .expect("first install succeeds");
    assert!(manager.keyring().is_some());

    // Re-invoke: idempotent continue (no hard error).
    super::install_enable_index_keyring(
        &manager,
        crate::db::rotation::build_enable_index_cipher(
            &key,
            algorithm,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap(),
    )
    .expect("re-invoke of the live install is idempotent, not an error");

    // The raw seam still rejects the double-install with the distinguished error.
    let raw = manager.install_index_keyring(
        crate::storage::index_persistence::common::IndexKeyring::single(
            crate::db::rotation::build_enable_index_cipher(
                &key,
                algorithm,
                crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
            )
            .unwrap(),
        ),
    );
    assert!(
        matches!(
            raw,
            Err(crate::core::error::Error::Storage(
                crate::core::error::StorageError::IndexKeyringAlreadyInstalled { .. }
            ))
        ),
        "the raw seam surfaces the distinguished double-install rejection"
    );
}

/// C0: a crash BEFORE the ledger is written (no ledger, no authority) reopens
/// as a plain plaintext database — resume is a true no-op.
#[test]
fn enable_crash_before_ledger_reopens_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node("N", PropertyMapBuilder::new().build())
            .unwrap();
    }
    // No ledger, no authority → plaintext reopen, data intact.
    assert!(
        read_encryption_state(&dir.path().join("indexes"))
            .unwrap()
            .is_none()
    );
    assert_eq!(node_count_after_reopen(dir.path()), 1);
}

/// C1: crash AFTER the ledger but BEFORE the WAL roll — the WAL is still
/// plaintext AND the index dir is still plaintext. This models the REAL ledger
/// shape a durable enable writes: `wal=Pending` **and** `index=Pending`
/// simultaneously (a durable enable always records `index_in_scope=true`, config
/// line 242). Reopen must resume BOTH layers: install+roll the WAL, wrap the
/// still-plaintext index dir to `AEIX`, and only THEN flip the authority + clear
/// the ledger — never flipping over a plaintext index under an "encrypted"
/// authority.
#[test]
fn enable_crash_after_ledger_before_wal_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let idx_dir = index_files_dir(dir.path());
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node("N", PropertyMapBuilder::new().build())
            .unwrap();
        // Force a plaintext index snapshot to disk so the index dir is a genuine
        // plaintext layer the resume must wrap.
        db.persist_indexes().unwrap();
    }
    // Precondition: index dir is plaintext (no AEIX yet), WAL untouched.
    let (total, plain, aeix) = classify_index_files(&idx_dir);
    assert!(total > 0, "expected a persisted plaintext index snapshot");
    assert_eq!(aeix, 0, "index starts fully plaintext");
    assert_eq!(plain, total);

    // Simulate the interrupted state with the REAL shape: wal=Pending AND
    // index=Pending (index_in_scope=true), WAL + index bytes still plaintext.
    write_enable_ledger(
        &manager_for(dir.path()),
        &key,
        true,
        false,
        crate::encryption::factory::Algorithm::Auto,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    assert!(indexes.join("rotation.state").exists());

    // Reopen: resume completes BOTH the WAL roll and the index wrap.
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        assert_eq!(db.node_count(), 1);
        assert!(db.wal.is_encrypted(), "resume rolled the WAL to encrypted");
    }
    // The still-plaintext index dir was wrapped to AEIX by the combined-pending
    // resume (authority is only flipped AFTER the index is fully wrapped).
    let (total2, plain2, aeix2) = classify_index_files(&idx_dir);
    assert_eq!(plain2, 0, "resume wrapped every plaintext index file");
    assert!(
        aeix2 > 0 && aeix2 == total2,
        "index dir is fully AEIX after resume"
    );
    let state = read_encryption_state(&indexes).unwrap().unwrap();
    assert!(state.enabled, "authority flipped only after index wrapped");
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
}

/// C3 (the crux): crash AFTER the WAL roll (wal=Complete, WAL encrypted on
/// disk) but BEFORE the authority flip. The startup replay read would fail
/// without a keyring — the pre-read hook must install it from the ledger, then
/// resume flips the authority and clears the ledger. Encrypted bytes are never
/// mis-read as plaintext.
#[test]
fn enable_crash_after_wal_before_authority_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node("N", PropertyMapBuilder::new().build())
            .unwrap();
        // Full enable: WAL now encrypted on disk, authority flipped, ledger cleared.
        db.enable_encryption(key.clone()).unwrap();
    }
    // Rewind to "after WAL roll, before authority flip": remove the authority
    // and re-lay a wal=Complete enable ledger.
    std::fs::remove_file(encryption_state_path(&indexes)).unwrap();
    assert!(read_encryption_state(&indexes).unwrap().is_none());
    {
        let mgr = manager_for(dir.path());
        // Real durable shape: index_in_scope=true (index=Pending); the index is
        // already AEIX on disk from block-1, so the resume wrap is an idempotent
        // skip, but the ledger shape matches what a durable enable actually writes.
        write_enable_ledger(
            &mgr,
            &key,
            true,
            false,
            crate::encryption::factory::Algorithm::Auto,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        // Force wal=Complete to mirror the real crash point.
        crate::db::rotation::mark_wal_complete(&mgr).unwrap();
    }

    // Reopen: config sees no authority (plaintext), but the encrypted WAL must
    // still decrypt via the pre-read hook, and resume must flip + clear.
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        assert_eq!(db.node_count(), 1, "encrypted WAL decrypted, not mis-read");
        assert!(db.wal.is_encrypted());
    }
    let state = read_encryption_state(&indexes).unwrap().unwrap();
    assert!(state.enabled, "authority flipped by resume");
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
}

/// C4: crash in the flip→clear gap (authority already `enabled`, ledger still
/// present). Reopen: the rotation resume paths skip the enable ledger; only
/// `resume_pending_enable` clears it.
#[test]
fn enable_crash_after_authority_before_clear_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node("N", PropertyMapBuilder::new().build())
            .unwrap();
        db.enable_encryption(key.clone()).unwrap();
    }
    // Re-lay a settled (wal=Complete, index=Pending) ledger matching the real
    // durable shape (index_in_scope=true), leaving the authority ENABLED.
    {
        let mgr = manager_for(dir.path());
        write_enable_ledger(
            &mgr,
            &key,
            true,
            false,
            crate::encryption::factory::Algorithm::Auto,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        crate::db::rotation::mark_wal_complete(&mgr).unwrap();
    }
    assert!(indexes.join("rotation.state").exists());
    assert!(read_encryption_state(&indexes).unwrap().unwrap().enabled);

    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        assert_eq!(db.node_count(), 1);
    }
    assert!(
        !indexes.join("rotation.state").exists(),
        "flip->clear gap resume cleared the ledger"
    );
    assert!(read_encryption_state(&indexes).unwrap().unwrap().enabled);
}

/// Option-A ordering, observed DIRECTLY on the LIVE enable driver (Issue #3708
/// GAP-1). Unlike `enable_crash_after_authority_before_clear_resumes` (which
/// hand-lays the durable flip→clear-gap state and only proves the *resume*
/// converges), this test drives the real `enable_encryption` path and injects a
/// crash at the exact seam BETWEEN the durable authority flip and the ledger
/// clear (via the thread-local `enable_test_hooks` seam). It then asserts the
/// ON-DISK state is exactly (authority == enabled, ledger still PRESENT) —
/// proving the flip is durably ordered before the clear on the live path — and
/// that a subsequent resume is a clean no-op that only clears the ledger
/// (re-wrapping no tier), leaving authority=enabled and no ledger.
///
/// Red→green guard: if the migrate ordering is neutered so the clear runs
/// before the flip, the crash at this seam leaves the ledger already cleared
/// (and/or the authority not yet flipped), so the (enabled + present) assertions
/// below fail.
#[test]
fn authority_flip_precedes_ledger_clear() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let idx_dir = index_files_dir(dir.path());

    // Drive the LIVE enable and inject a crash in the flip→clear window. The
    // arming is thread-local + one-shot, so it perturbs only this call.
    let result = {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node("N", PropertyMapBuilder::new().build())
            .unwrap();
        enable_test_hooks::arm_crash_after_authority_before_clear();
        let r = db.enable_encryption(key.clone());
        // Belt-and-suspenders (the seam already disarms itself when it fires).
        enable_test_hooks::disarm_crash_after_authority_before_clear();
        r
        // `db` dropped here: the errored enable restored the persist worker,
        // so Drop joins it and the on-disk state settles.
    };
    assert!(
        result.is_err(),
        "injected flip→clear crash aborts the live enable"
    );

    // ON-DISK proof of Option A on the LIVE path: the durable authority is
    // ALREADY enabled while the rotation ledger is STILL present — the flip is
    // durably ordered BEFORE the clear.
    assert!(
        read_encryption_state(&indexes)
            .unwrap()
            .map(|s| s.enabled)
            .unwrap_or(false),
        "authority durably flipped to enabled before the ledger clear"
    );
    let mgr = manager_for(dir.path());
    let view = crate::db::rotation::read_enable_ledger(&mgr)
        .unwrap()
        .expect("rotation ledger still present at the flip→clear crash point");
    // Every layer was already Complete at the crash point, so the resume below
    // structurally takes NONE of the wrap branches — it re-wraps nothing.
    assert!(
        view.wal_complete
            && view.index_complete
            && !view.index_pending
            && !view.checkpoint_pending
            && !view.wal_retire_pending
            && !view.cold_pending,
        "all at-rest layers Complete at the flip→clear crash point (resume re-wraps nothing)"
    );
    // Index is already fully AEIX at the crash point.
    let (total_before, plain_before, aeix_before) = classify_index_files(&idx_dir);
    assert!(
        total_before > 0 && plain_before == 0 && aeix_before == total_before,
        "index dir fully AEIX at the crash point (no plaintext to re-wrap)"
    );

    // Resume on reopen: a clean no-op that just clears the ledger and leaves the
    // authority enabled — re-wrapping no tier, data intact.
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        assert_eq!(db.node_count(), 1, "data intact after flip→clear resume");
        assert!(db.wal.is_encrypted(), "WAL stays encrypted after resume");
    }
    assert!(
        read_encryption_state(&indexes).unwrap().unwrap().enabled,
        "authority stays enabled after resume"
    );
    assert!(
        !indexes.join("rotation.state").exists(),
        "resume cleared the ledger"
    );
    // Still fully AEIX after resume: the resume introduced no plaintext (it did
    // not re-wrap, and could not have un-wrapped) — the tier is untouched.
    let (total_after, plain_after, aeix_after) = classify_index_files(&idx_dir);
    assert!(
        total_after > 0 && plain_after == 0 && aeix_after == total_after,
        "index dir still fully AEIX after resume (no tier re-wrapped)"
    );
}

/// C6: on disk a completed enable is authority-flipped, ledger-cleared, WAL
/// encrypted regardless of the in-process worker. Since Issue #3708 the live
/// enable respawns the worker in-process (Step 5), so after the call the handle's
/// worker IS running and Drop joins it; this test then proves a fresh reopen
/// still comes up fully operational from that on-disk state.
#[test]
fn enable_crash_between_migrate_and_respawn_reopens_clean() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node("N", PropertyMapBuilder::new().build())
            .unwrap();
        db.enable_encryption(key).unwrap();
        // Drop after the in-process Step-5 respawn (Issue #3708): Drop joins the
        // running worker; the durable state is a completed enable either way.
    }
    // Reopen = fresh worker: writes work, data intact.
    let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    assert_eq!(db.node_count(), 1);
    assert!(db.wal.is_encrypted());
    db.create_node("M", PropertyMapBuilder::new().build())
        .unwrap();
    assert_eq!(db.node_count(), 2);
}

/// Index plaintext→AEIX round-trip: persist plaintext index files, enable, and
/// assert every on-disk index file is `AEIX` (not plaintext); reopen and read
/// the data back identically. Encrypted bytes are never mis-read as plaintext.
#[test]
fn enable_index_plaintext_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let idx_dir = index_files_dir(dir.path());

    {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node(
            "Person",
            PropertyMapBuilder::new().insert("n", "alice").build(),
        )
        .unwrap();
        db.create_node(
            "Person",
            PropertyMapBuilder::new().insert("n", "bob").build(),
        )
        .unwrap();
        // Force a plaintext index snapshot to disk.
        db.persist_indexes().unwrap();
        let (total, plain, aeix) = classify_index_files(&idx_dir);
        assert!(total > 0, "expected persisted index files on disk");
        assert_eq!(aeix, 0, "index files start plaintext");
        assert_eq!(plain, total);

        let report = db.enable_encryption(key.clone()).unwrap();
        assert!(report.index_migrated && report.checkpoint_migrated);

        // Every index file is now AEIX; none left plaintext.
        let (total2, plain2, aeix2) = classify_index_files(&idx_dir);
        assert_eq!(total2, total, "no file added/lost by the wrap pass");
        assert_eq!(plain2, 0, "no plaintext index file survives the wrap");
        assert_eq!(aeix2, total, "every index file is AEIX after enable");
    }

    // Reopen under the flipped authority: the AEIX index snapshot decrypts, the
    // data survives, and the files on disk are still AEIX (not re-plaintexted).
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        assert_eq!(db.node_count(), 2, "nodes survive reopen via AEIX index");
        assert!(db.wal.is_encrypted());
    }
    let (_, plain3, aeix3) = classify_index_files(&idx_dir);
    assert!(
        aeix3 > 0 && plain3 == 0,
        "index dir remains AEIX after reopen"
    );
}

/// T1/T16 (Issue #3708 hot-live driver): the post-enable handle is LIVE, not
/// quiesced. Because the live driver installs the index keyring in-process
/// (`None → Some`), the `admin.rs` fail-closed guard no longer fires, so an
/// explicit `persist_indexes()` on the SAME handle SUCCEEDS and writes `AEIX`
/// — never plaintext over the encrypted snapshot. This inverts the old
/// reopen-centric fail-closed contract: no reopen is required.
#[test]
fn persist_on_live_post_enable_handle_succeeds_and_preserves_aeix() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let idx_dir = index_files_dir(dir.path());

    let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    db.create_node(
        "Person",
        PropertyMapBuilder::new().insert("n", "alice").build(),
    )
    .unwrap();
    db.persist_indexes().unwrap();

    db.enable_encryption(key.clone()).unwrap();
    // Post-enable: every index file is AEIX.
    let (total, plain, aeix) = classify_index_files(&idx_dir);
    assert!(total > 0);
    assert_eq!(plain, 0, "index files are AEIX after enable");
    assert_eq!(aeix, total);

    // The live install closed the fail-closed window: an explicit persist
    // through the SAME handle now SUCCEEDS (no reopen) and stays AEIX.
    db.persist_indexes()
        .expect("persist_indexes must succeed on a live post-enable handle");

    // The snapshot is still every-file-AEIX, zero plaintext (the live persist
    // wrote AEIX through the installed keyring, not plaintext).
    let (total2, plain2, aeix2) = classify_index_files(&idx_dir);
    assert_eq!(total2, total, "no file added/removed by the live persist");
    assert_eq!(
        plain2, 0,
        "no plaintext index file was written over the AEIX snapshot"
    );
    assert_eq!(aeix2, total);

    drop(db);
    // Reopen: data intact, snapshot still AEIX (never corrupted).
    let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    assert_eq!(
        db.node_count(),
        1,
        "data survives; snapshot was not corrupted"
    );
    assert!(db.wal.is_encrypted());
    let (_, plain3, aeix3) = classify_index_files(&idx_dir);
    assert!(
        aeix3 > 0 && plain3 == 0,
        "index dir remains AEIX after reopen"
    );
}

/// T1 (Issue #3708): after `enable_encryption` returns, the SAME handle is
/// fully live-encrypted with **no reopen required**. The live driver installs
/// the index keyring in-process (`manager.keyring().is_some()`) and the WAL is
/// encrypted, so the handle keeps serving reads and writes immediately.
#[test]
fn enable_is_live_no_reopen_required() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    db.create_node("Person", PropertyMapBuilder::new().insert("n", "a").build())
        .unwrap();
    db.persist_indexes().unwrap();

    db.enable_encryption(key.clone()).unwrap();

    // Live: the index manager keyring flipped None -> Some in-process.
    let manager = db
        .persistence_manager
        .clone()
        .expect("durable manager present");
    assert!(
        manager.keyring().is_some(),
        "index keyring installed live (None -> Some) — no reopen required"
    );
    assert!(db.wal.is_encrypted(), "WAL live-encrypted after enable");

    // The same handle keeps serving reads AND writes with no reopen.
    assert_eq!(db.node_count(), 1);
    db.create_node("Person", PropertyMapBuilder::new().insert("n", "b").build())
        .unwrap();
    assert_eq!(
        db.node_count(),
        2,
        "writes continue on the same live handle"
    );
    // And an explicit persist succeeds (the fail-closed guard does not fire).
    db.persist_indexes()
        .expect("persist succeeds on the live handle");
}

/// T16 (Issue #3708): the background persistence worker is RESTARTED in-process
/// after enable (a true no-reopen completion). A post-enable mutation followed
/// by an explicit persist writes ONLY `AEIX` files, and the worker handle is
/// present + running.
#[test]
fn restarted_worker_persists_encrypted_after_enable() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let idx_dir = index_files_dir(dir.path());
    let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    db.create_node("Person", PropertyMapBuilder::new().insert("n", "a").build())
        .unwrap();
    db.persist_indexes().unwrap();

    db.enable_encryption(key.clone()).unwrap();

    // The worker was respawned in-process (handle present, not stopped).
    assert!(
        db.persistence_thread_handle.is_some(),
        "the persistence worker is restarted in-process after enable"
    );
    assert!(
        !db.persistence_thread_stopped
            .load(std::sync::atomic::Ordering::Acquire),
        "the restarted worker is running (stopped flag cleared)"
    );

    // A post-enable mutation + explicit persist through the SAME live handle.
    db.create_node("Person", PropertyMapBuilder::new().insert("n", "b").build())
        .unwrap();
    db.persist_indexes().expect("live persist succeeds");

    // Whole-dir sweep: every persisted index file is AEIX, none plaintext.
    let (total, plain, aeix) = classify_index_files(&idx_dir);
    assert!(total > 0);
    assert_eq!(
        plain, 0,
        "no plaintext index file written by the restarted worker / live handle"
    );
    assert_eq!(aeix, total);
}

/// Checkpoint files ride the index DEK/format, so an index snapshot (the
/// durable manifest + index files — the checkpoint of current state) written
/// plaintext is wrapped by the same pass and remains readable after
/// enable+reopen. Proven by loading from the snapshot alone (WAL truncated to
/// nothing to replay would still yield the data from the encrypted snapshot).
#[test]
fn enable_checkpoint_plaintext_readable_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let idx_dir = index_files_dir(dir.path());
    let manifest = idx_dir.join("manifest.idx");

    {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node("Doc", PropertyMapBuilder::new().insert("t", "spec").build())
            .unwrap();
        db.persist_indexes().unwrap();
        assert!(manifest.exists(), "manifest (index checkpoint) written");
        let bytes = std::fs::read(&manifest).unwrap();
        assert!(
            !crate::storage::index_persistence::common::is_encrypted_index(&bytes),
            "manifest starts plaintext"
        );

        db.enable_encryption(key.clone()).unwrap();

        let bytes = std::fs::read(&manifest).unwrap();
        assert!(
            crate::storage::index_persistence::common::is_encrypted_index(&bytes),
            "manifest (checkpoint) is AEIX-wrapped after enable"
        );
    }

    // Reopen: the encrypted manifest + index snapshot load; the node is present.
    let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    assert_eq!(db.node_count(), 1, "checkpoint survives enable + reopen");
}

/// IDX mid-pass crash: a crash DURING the index wrap pass leaves a MIX of
/// plaintext + AEIX files plus a `wal=Complete, index=Pending` ledger (authority
/// off). Reopen must resume — wrap the remaining plaintext files, flip the
/// authority, clear the ledger — and never mis-read the mixed dir as plaintext.
#[test]
fn enable_crash_mid_index_wrap_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let idx_dir = index_files_dir(dir.path());

    {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node("N", PropertyMapBuilder::new().insert("k", "v").build())
            .unwrap();
        db.persist_indexes().unwrap();
        // Fully enable (WAL encrypted, index AEIX, authority flipped, cleared).
        db.enable_encryption(key.clone()).unwrap();
    }

    // Rewind to "mid index wrap": authority removed, a `wal=Complete,
    // index=Pending` enable ledger re-laid, and a subset of index files rolled
    // back to plaintext to simulate an interrupted pass. The WAL stays
    // encrypted on disk (the WAL layer already completed).
    std::fs::remove_file(encryption_state_path(&indexes)).unwrap();
    {
        let mgr = manager_for(dir.path());
        write_enable_ledger(
            &mgr,
            &key,
            true,
            false,
            crate::encryption::factory::Algorithm::Auto,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        crate::db::rotation::mark_wal_complete(&mgr).unwrap();
    }
    // Un-wrap ONE AEIX file back to its plaintext body to fake a partial pass.
    {
        use crate::storage::index_persistence::common::{decrypt_index_bytes, is_encrypted_index};
        let algorithm = crate::encryption::factory::Algorithm::default();
        let cipher = crate::db::rotation::build_enable_index_cipher(
            &key,
            algorithm,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        // Find one AEIX file and rewrite it as its decrypted plaintext body.
        let mut un_wrapped = false;
        fn first_file(dir: &Path, out: &mut Option<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    first_file(&p, out);
                } else if out.is_none() {
                    *out = Some(p);
                }
            }
        }
        let mut candidate = None;
        first_file(&idx_dir, &mut candidate);
        if let Some(p) = candidate {
            let bytes = std::fs::read(&p).unwrap();
            if is_encrypted_index(&bytes) {
                let plain = decrypt_index_bytes(&bytes, &p, Some(&cipher)).unwrap();
                std::fs::write(&p, &plain).unwrap();
                un_wrapped = true;
            }
        }
        assert!(un_wrapped, "test must roll back at least one AEIX file");
    }
    let (_, plain_before, aeix_before) = classify_index_files(&idx_dir);
    assert!(
        plain_before > 0 && aeix_before > 0,
        "precondition: a genuine mix of plaintext + AEIX files"
    );

    // Reopen: resume wraps the remaining plaintext, reads the mix correctly.
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        assert_eq!(db.node_count(), 1, "data intact after mid-pass resume");
        assert!(db.wal.is_encrypted());
    }
    let (_, plain_after, aeix_after) = classify_index_files(&idx_dir);
    assert_eq!(
        plain_after, 0,
        "resume wrapped every remaining plaintext file"
    );
    assert!(aeix_after > 0);
    let state = read_encryption_state(&indexes).unwrap().unwrap();
    assert!(state.enabled, "authority flipped by resume");
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
}

/// Cold bare→ACV1 round-trip: seed a cold store with BARE values, enable,
/// reopen, read back identical, and assert the on-disk values are ACV1-wrapped
/// (a bare value is never mis-read as legacy ciphertext once wrapped).
#[test]
fn enable_cold_bare_plaintext_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let cold_vid = 9001u64;

    {
        let mut db =
            AletheiaDB::with_unified_config(plaintext_durable_config_with_cold(dir.path()))
                .unwrap();
        db.create_node("Hot", PropertyMapBuilder::new().insert("h", "1").build())
            .unwrap();
        seed_bare_cold_node(&db, cold_vid, 500, "Carol");
        db.persist_indexes().unwrap();

        let report = db.enable_encryption(key.clone()).unwrap();
        assert!(report.cold_migrated, "cold tier in scope → migrated");

        // On-disk cold value is now ACV1-wrapped.
        let tiered = db.historical.read().tiered_storage_arc().unwrap();
        assert!(
            tiered
                .cold_storage()
                .raw_node_value_is_acv1_for_test(cold_vid),
            "cold value wrapped to ACV1 after enable"
        );
    }

    // Reopen under the flipped authority: the cold store is built encrypted,
    // the ACV1 value decrypts back to the identical record, hot data survives.
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config_with_cold(dir.path()))
            .unwrap();
        assert!(db.wal.is_encrypted(), "reopen honors the durable authority");
        let tiered = db.historical.read().tiered_storage_arc().unwrap();
        let cold = tiered.cold_storage();
        assert!(cold.is_encrypted(), "cold tier built encrypted on reopen");
        assert!(
            cold.raw_node_value_is_acv1_for_test(cold_vid),
            "cold value stays ACV1 across reopen"
        );
        let loaded = cold
            .get_node_version(crate::core::id::VersionId::new(cold_vid).unwrap())
            .unwrap()
            .expect("ACV1 cold value decrypts on reopen");
        use crate::core::version::EntityVersion;
        assert_eq!(loaded.version_id().as_u64(), cold_vid);
    }
    let state = read_encryption_state(&indexes).unwrap().unwrap();
    assert!(state.enabled);
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
}

/// COLD mid-pass crash: a crash DURING the cold wrap pass leaves some values
/// ACV1-wrapped and some bare, plus a `wal/index=Complete, cold=Pending` enable
/// ledger (authority off). Reopen must resume the wrap from the durable cursor,
/// flip the authority, and clear the ledger — never mis-reading a bare or a
/// wrapped value.
#[test]
fn enable_crash_mid_cold_wrap_resumes() {
    use crate::storage::redb_cold_storage::{RedbColdStorage, RedbConfig};
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let cold_path = dir.path().join("cold.redb");
    let (vid_a, vid_b) = (9101u64, 9102u64);
    let algorithm = crate::encryption::factory::Algorithm::default();

    // Block 1: a FULL enable over a cold tier (WAL encrypted, index AEIX, both
    // cold values ACV1, authority flipped, ledger cleared). This gives a
    // consistent fully-migrated on-disk state we then rewind.
    {
        let mut db =
            AletheiaDB::with_unified_config(plaintext_durable_config_with_cold(dir.path()))
                .unwrap();
        db.create_node("Hot", PropertyMapBuilder::new().insert("h", "1").build())
            .unwrap();
        seed_bare_cold_node(&db, vid_a, 501, "Alice");
        seed_bare_cold_node(&db, vid_b, 502, "Bob");
        db.persist_indexes().unwrap();
        db.enable_encryption(key.clone()).unwrap();
    }

    // Rewind to "mid cold wrap": remove the authority, re-lay a
    // `wal/index=Complete, cold=Pending` ledger, and roll cold value B back to
    // BARE (A stays ACV1) so the store is a genuine partial mix. All done with
    // NO live db (no racing background thread): read B under the enable cold
    // DEK, then rewrite it bare through a plaintext-keyring store.
    std::fs::remove_file(encryption_state_path(&indexes)).unwrap();
    {
        let mgr = manager_for(dir.path());
        write_enable_ledger(
            &mgr,
            &key,
            true,
            true,
            crate::encryption::factory::Algorithm::Auto,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        crate::db::rotation::mark_wal_complete(&mgr).unwrap();
        crate::db::rotation::mark_index_complete(&mgr).unwrap();
    }
    {
        use crate::core::version::EntityVersion;
        let cold_cipher = crate::db::rotation::build_enable_cold_cipher(
            &key,
            algorithm,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        // Read B under the cipher (it is ACV1 on disk), then drop the handle.
        let node_b = {
            let cold = RedbColdStorage::new(&cold_path, RedbConfig::new())
                .unwrap()
                .with_cipher(cold_cipher);
            assert!(cold.raw_node_value_is_acv1_for_test(vid_a));
            assert!(cold.raw_node_value_is_acv1_for_test(vid_b));
            cold.get_node_version(crate::core::id::VersionId::new(vid_b).unwrap())
                .unwrap()
                .unwrap()
        };
        assert_eq!(node_b.version_id().as_u64(), vid_b);
        // Rewrite B bare via a plaintext-keyring store (single handle at a time).
        let cold = RedbColdStorage::new(&cold_path, RedbConfig::new()).unwrap();
        cold.delete_node_version(crate::core::id::VersionId::new(vid_b).unwrap())
            .unwrap();
        cold.store_node_version(&node_b).unwrap();
        assert!(
            cold.raw_node_value_is_acv1_for_test(vid_a),
            "A stays ACV1 (already wrapped)"
        );
        assert!(
            !cold.raw_node_value_is_acv1_for_test(vid_b),
            "B rolled back to bare to model a mid-cold-pass crash"
        );
    }

    // Reopen: resume wraps the remaining bare cold value, flips, clears.
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config_with_cold(dir.path()))
            .unwrap();
        assert!(db.wal.is_encrypted());
        let tiered = db.historical.read().tiered_storage_arc().unwrap();
        let cold = tiered.cold_storage();
        assert!(
            cold.raw_node_value_is_acv1_for_test(vid_a)
                && cold.raw_node_value_is_acv1_for_test(vid_b),
            "both cold values are ACV1 after mid-pass resume"
        );
        // Both decrypt back.
        use crate::core::version::EntityVersion;
        for vid in [vid_a, vid_b] {
            let loaded = cold
                .get_node_version(crate::core::id::VersionId::new(vid).unwrap())
                .unwrap()
                .expect("cold value decrypts after resume");
            assert_eq!(loaded.version_id().as_u64(), vid);
        }
    }
    let state = read_encryption_state(&indexes).unwrap().unwrap();
    assert!(state.enabled, "authority flipped by cold resume");
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
}

/// C1 (data-at-rest): after enable on a NO-COLD database, NO pre-enable
/// PLAINTEXT (v13) WAL segment survives on disk, AND all pre-enable data still
/// reads back after reopen — proving the engine's synchronous persist captured
/// every record into the ENCRYPTED snapshot BEFORE the plaintext WAL was retired
/// (reopen reconstructs from the encrypted snapshot, not the deleted WAL).
/// Deliberately does NOT persist before enable, so the plaintext WAL is the only
/// pre-enable copy until the engine's own persist runs.
#[test]
fn enable_retires_plaintext_wal_and_reopen_reads_from_encrypted_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());

    {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node(
            "Person",
            PropertyMapBuilder::new().insert("n", "alice").build(),
        )
        .unwrap();
        db.create_node(
            "Person",
            PropertyMapBuilder::new().insert("n", "bob").build(),
        )
        .unwrap();
        assert!(!db.wal.is_encrypted(), "starts plaintext");

        db.enable_encryption(key.clone()).unwrap();
        assert!(db.wal.is_encrypted());
        // The pre-enable plaintext (legacy) WAL segments are retired: every
        // remaining segment is the encrypted (v16) enable generation.
        assert!(
            db.wal
                .all_segments_use_key_version(crate::db::rotation::ENABLE_KEY_VERSION),
            "no pre-enable plaintext WAL segment remains after enable"
        );
    }

    // Reopen: the two nodes reconstruct from the ENCRYPTED snapshot — the
    // plaintext WAL that once held them is gone.
    let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    assert_eq!(
        db.node_count(),
        2,
        "pre-enable data survives via the encrypted snapshot after plaintext WAL retire"
    );
    assert!(db.wal.is_encrypted());
    assert!(
        db.wal
            .all_segments_use_key_version(crate::db::rotation::ENABLE_KEY_VERSION),
        "still no plaintext WAL segment after reopen"
    );
}

/// C2 (crash mid-retire): a crash after the WAL roll + index wrap but BEFORE the
/// pre-enable plaintext WAL is retired leaves a genuine sealed plaintext (v13)
/// segment plus a `wal_retire=Pending` ledger (authority off). Reopen must resume
/// — retire the remaining plaintext segment, flip the authority, clear the ledger
/// — losslessly (the encrypted snapshot + the startup replay both hold the data).
#[test]
fn enable_crash_mid_wal_retire_resumes() {
    use crate::encryption::factory::Algorithm;
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let algorithm = Algorithm::default();

    // Drive the enable up to JUST BEFORE the plaintext-WAL retire, leaving a real
    // sealed plaintext segment on disk. The index wrap is done AFTER the db (and
    // its plaintext background worker) is dropped, so no worker can race a
    // plaintext persist over the AEIX files.
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node("N", PropertyMapBuilder::new().insert("k", "v").build())
            .unwrap();
        db.persist_indexes().unwrap();

        let mgr = manager_for(dir.path());
        // Ledger: wal=Pending, index=Pending, wal_retire=Pending (index in scope).
        write_enable_ledger(
            &mgr,
            &key,
            true,
            false,
            crate::encryption::factory::Algorithm::Auto,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        // Roll the WAL to encrypted: seal the plaintext v13 segment, open v16.
        let keyring = crate::db::rotation::build_enable_wal_keyring(
            &key,
            algorithm,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        db.wal.install_wal_keyring(keyring).unwrap();
        crate::db::rotation::mark_wal_complete(&mgr).unwrap();
        assert!(
            !db.wal
                .all_segments_use_key_version(crate::db::rotation::ENABLE_KEY_VERSION),
            "a sealed plaintext segment still exists before retire"
        );
        // Drop the db (index still plaintext → the worker's final persist is a
        // safe plaintext write, consistent with index=Pending).
    }
    // Wrap the index to AEIX standalone (no live worker to race), mark it complete.
    crate::db::rotation::wrap_enable_index_files(
        &manager_for(dir.path()),
        &key,
        algorithm,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    crate::db::rotation::mark_index_complete(&manager_for(dir.path())).unwrap();
    // CRASH POINT: sealed plaintext v13 on disk, AEIX snapshot, ledger
    // {wal=Complete, index=Complete, wal_retire=Pending}, NO authority.

    // Reopen: resume retires the plaintext segment, flips the authority, clears.
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        assert_eq!(db.node_count(), 1, "data intact after mid-retire resume");
        assert!(db.wal.is_encrypted());
        assert!(
            db.wal
                .all_segments_use_key_version(crate::db::rotation::ENABLE_KEY_VERSION),
            "resume retired the remaining plaintext WAL segment"
        );
    }
    let state = read_encryption_state(&indexes).unwrap().unwrap();
    assert!(state.enabled, "authority flipped by mid-retire resume");
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
}

/// B1 (the HIGH pin bug): enabling under a CONCRETE algorithm that differs from
/// what `Auto` resolves to on this host must round-trip through reopen. Before
/// the fix, enable wrote under `Algorithm::default()` (Auto→AES-NI host→AES) while
/// the reopen built ChaCha ciphers from the operator's TOML → AEAD failure → an
/// UNOPENABLE DB. Now enable writes under the configured algorithm AND pins the
/// resolved concrete form into the authority, so reopen uses the identical cipher
/// — and the pin OVERRIDES a divergent TOML algorithm (portability across a TOML
/// edit or a cross-CPU host).
#[test]
fn enable_under_concrete_chacha_roundtrips_through_reopen() {
    use crate::encryption::factory::Algorithm;
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");

    {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config_with_algorithm(
            dir.path(),
            Algorithm::ChaCha20Poly1305,
        ))
        .unwrap();
        db.create_node("Person", PropertyMapBuilder::new().insert("n", "z").build())
            .unwrap();
        db.persist_indexes().unwrap();
        db.enable_encryption(key.clone()).unwrap();
    }

    // The authority pins the concrete ChaCha algorithm actually written under.
    let state = read_encryption_state(&indexes).unwrap().unwrap();
    assert!(state.enabled);
    assert_eq!(state.algorithm, Some(Algorithm::ChaCha20Poly1305));

    // Reopen under the SAME concrete-ChaCha config: data survives (the pre-fix
    // break would fail here on an AES-NI host, where the enable wrote AES).
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config_with_algorithm(
            dir.path(),
            Algorithm::ChaCha20Poly1305,
        ))
        .unwrap();
        assert_eq!(db.node_count(), 1, "ChaCha-enabled DB reopens and decrypts");
        assert!(db.wal.is_encrypted());
    }

    // Reopen under a DIVERGENT TOML algorithm (AES) AND with algorithm=Auto: the
    // PINNED ChaCha in the authority overrides both, so the DB still opens — proof
    // the pin makes reopen immune to TOML edits / cross-CPU Auto resolution.
    for divergent in [Algorithm::Aes256Gcm, Algorithm::Auto] {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config_with_algorithm(
            dir.path(),
            divergent,
        ))
        .unwrap();
        assert_eq!(
            db.node_count(),
            1,
            "pinned ChaCha overrides a divergent config algorithm ({divergent:?})"
        );
        assert!(db.wal.is_encrypted());
    }
}

/// B1 (resume intra-run consistency): an interrupted enable resumed under a
/// CONCRETE config algorithm must write AND read every layer under that ONE
/// algorithm. Before the fix the resume wrap passes used `Algorithm::default()`
/// (Auto) while the ciphers `open()` built used the concrete config algorithm →
/// the resume manufactured unreadable AEIX/ACV1 within a single run.
#[test]
fn enable_resume_under_concrete_algorithm_writes_and_reads_consistently() {
    use crate::encryption::factory::Algorithm;
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let idx_dir = index_files_dir(dir.path());

    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config_with_algorithm(
            dir.path(),
            Algorithm::ChaCha20Poly1305,
        ))
        .unwrap();
        db.create_node("N", PropertyMapBuilder::new().insert("k", "v").build())
            .unwrap();
        db.persist_indexes().unwrap();
    }
    // Interrupted enable (real shape: wal=Pending AND index=Pending), all bytes
    // still plaintext. The ledger PINS the concrete algorithm the enable started
    // under — ChaCha here (Issue #3708) — so the resume wraps under that same
    // pinned algorithm, and reopening under the matching ChaCha config converges.
    write_enable_ledger(
        &manager_for(dir.path()),
        &key,
        true,
        false,
        Algorithm::ChaCha20Poly1305,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();

    // Reopen under the concrete-ChaCha config: resume rolls the WAL, wraps the
    // index, flips + clears — all under ChaCha, all mutually readable.
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config_with_algorithm(
            dir.path(),
            Algorithm::ChaCha20Poly1305,
        ))
        .unwrap();
        assert_eq!(
            db.node_count(),
            1,
            "resume-wrapped bytes decrypt under ChaCha"
        );
        assert!(db.wal.is_encrypted());
    }
    let (total, plain, aeix) = classify_index_files(&idx_dir);
    assert_eq!(plain, 0, "resume wrapped every index file under ChaCha");
    assert!(aeix == total && aeix > 0);
    let state = read_encryption_state(&indexes).unwrap().unwrap();
    assert!(state.enabled);
    assert_eq!(
        state.algorithm,
        Some(Algorithm::ChaCha20Poly1305),
        "resume pins ChaCha"
    );
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
}

/// A5: an interrupted enable with `cold=Pending`, reopened with the cold tier
/// DISABLED in config, must FAIL LOUDLY (not silently wedge). The in-block
/// `resume_pending_enable_cold` guard is unreachable when no cold tier is built,
/// so the startup else-branch guard converts the silent limbo into an actionable
/// `FailedPrecondition`.
#[test]
fn enable_cold_pending_reopened_without_cold_tier_fails_loudly() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");

    // Block 1: a FULL enable over a cold tier, giving a consistent migrated state.
    {
        let mut db =
            AletheiaDB::with_unified_config(plaintext_durable_config_with_cold(dir.path()))
                .unwrap();
        db.create_node("Hot", PropertyMapBuilder::new().insert("h", "1").build())
            .unwrap();
        seed_bare_cold_node(&db, 9201u64, 601, "Dan");
        db.persist_indexes().unwrap();
        db.enable_encryption(key.clone()).unwrap();
    }

    // Rewind to "wal/index=Complete, cold=Pending": remove the authority and
    // re-lay a cold-in-scope ledger with only the cold layer still Pending.
    std::fs::remove_file(encryption_state_path(&indexes)).unwrap();
    {
        let mgr = manager_for(dir.path());
        write_enable_ledger(
            &mgr,
            &key,
            true,
            true,
            crate::encryption::factory::Algorithm::Auto,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        crate::db::rotation::mark_wal_complete(&mgr).unwrap();
        crate::db::rotation::mark_index_complete(&mgr).unwrap();
    }

    // Reopen WITHOUT the cold tier: the enable ledger's cold layer is Pending but
    // no cold tier will be built → open() must FAIL LOUDLY rather than wedge.
    let err = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path()))
        .expect_err("reopen without the cold tier must fail loudly, not wedge silently");
    assert!(
        matches!(err, crate::core::error::Error::FailedPrecondition(_)),
        "cold-Pending without a cold tier is a FailedPrecondition, got: {err:?}"
    );

    // The ledger is still present (never cleared) and the authority never flipped
    // — the migration is recoverable by reopening WITH the cold tier.
    assert!(indexes.join("rotation.state").exists(), "ledger preserved");
    assert!(
        read_encryption_state(&indexes).unwrap().is_none(),
        "authority not flipped"
    );

    // Reopening WITH the cold tier completes the migration (proves recoverability).
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config_with_cold(dir.path()))
            .unwrap();
        assert!(db.wal.is_encrypted());
    }
    assert!(read_encryption_state(&indexes).unwrap().unwrap().enabled);
    assert!(
        !indexes.join("rotation.state").exists(),
        "ledger cleared after cold resume"
    );
}

/// A6/F3 crash-point: all layers `Complete` (including cold) but the authority
/// still OFF (the window between `mark_cold_complete` and the authority flip).
/// Reopen must flip + clear via `resume_pending_enable`'s phase-1 path (this
/// happens BEFORE the cold store is even built, since every cold value is already
/// ACV1 and `non_wal_layers_settled()` is true).
#[test]
fn enable_crash_all_layers_complete_cold_authority_off_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let cold_vid = 9301u64;

    // Block 1: a FULL enable over a cold tier (all layers migrated).
    {
        let mut db =
            AletheiaDB::with_unified_config(plaintext_durable_config_with_cold(dir.path()))
                .unwrap();
        db.create_node("Hot", PropertyMapBuilder::new().insert("h", "1").build())
            .unwrap();
        seed_bare_cold_node(&db, cold_vid, 610, "Erin");
        db.persist_indexes().unwrap();
        db.enable_encryption(key.clone()).unwrap();
    }

    // Rewind to "all layers Complete, authority OFF": remove the authority and
    // re-lay a ledger with every in-scope layer marked Complete (cold values are
    // already ACV1 on disk from block 1).
    std::fs::remove_file(encryption_state_path(&indexes)).unwrap();
    {
        let mgr = manager_for(dir.path());
        write_enable_ledger(
            &mgr,
            &key,
            true,
            true,
            crate::encryption::factory::Algorithm::Auto,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        crate::db::rotation::mark_wal_complete(&mgr).unwrap();
        crate::db::rotation::mark_index_complete(&mgr).unwrap();
        crate::db::rotation::mark_cold_complete(&mgr).unwrap();
    }
    assert!(indexes.join("rotation.state").exists());
    assert!(read_encryption_state(&indexes).unwrap().is_none());

    // Reopen WITH the cold tier: phase-1 resume flips + clears (all settled).
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config_with_cold(dir.path()))
            .unwrap();
        assert!(db.wal.is_encrypted());
        let tiered = db.historical.read().tiered_storage_arc().unwrap();
        assert!(
            tiered
                .cold_storage()
                .raw_node_value_is_acv1_for_test(cold_vid),
            "cold value stays ACV1"
        );
    }
    let state = read_encryption_state(&indexes).unwrap().unwrap();
    assert!(state.enabled, "authority flipped by phase-1 resume");
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
}

/// Issue #3708 [HIGH]: an interrupted enable whose ledger PINNED a concrete AEAD
/// algorithm (AES) must REFUSE to resume when the resume host/config resolves a
/// DIFFERENT concrete algorithm (ChaCha) — never wrapping the remaining plaintext
/// files under a different algorithm than the already-wrapped ones (a silent
/// split-algorithm brick the MEK-only KCV cannot catch). The ledger is RETAINED
/// so a reopen under the original algorithm resumes losslessly.
///
/// Construction mirrors `enable_crash_mid_index_wrap_resumes`: fully enable under
/// a CONCRETE AES config (ledger + wrapped files are AES), rewind to a mid-wrap
/// state (authority removed, ledger index=Pending re-laid pinned AES, one AEIX
/// file rolled back to plaintext), then reopen under a CONCRETE ChaCha config.
#[test]
fn enable_resume_refused_on_algorithm_change() {
    use crate::encryption::factory::Algorithm;
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let idx_dir = index_files_dir(dir.path());

    // Block 1: full enable under a CONCRETE AES config.
    {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config_with_algorithm(
            dir.path(),
            Algorithm::Aes256Gcm,
        ))
        .unwrap();
        db.create_node("N", PropertyMapBuilder::new().insert("k", "v").build())
            .unwrap();
        db.persist_indexes().unwrap();
        db.enable_encryption(key.clone()).unwrap();
    }

    // Rewind to "mid index wrap", ledger pinned AES (index_in_scope=true).
    std::fs::remove_file(encryption_state_path(&indexes)).unwrap();
    {
        let mgr = manager_for(dir.path());
        write_enable_ledger(
            &mgr,
            &key,
            true,
            false,
            Algorithm::Aes256Gcm,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        crate::db::rotation::mark_wal_complete(&mgr).unwrap();
    }
    // Roll ONE AEIX file back to plaintext (AES cipher) to fake a partial pass.
    {
        use crate::storage::index_persistence::common::{decrypt_index_bytes, is_encrypted_index};
        let cipher = crate::db::rotation::build_enable_index_cipher(
            &key,
            Algorithm::Aes256Gcm,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        fn first_file(dir: &Path, out: &mut Option<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    first_file(&p, out);
                } else if out.is_none() {
                    *out = Some(p);
                }
            }
        }
        let mut candidate = None;
        first_file(&idx_dir, &mut candidate);
        let p = candidate.expect("an index file exists");
        let bytes = std::fs::read(&p).unwrap();
        if is_encrypted_index(&bytes) {
            let plain = decrypt_index_bytes(&bytes, &p, Some(&cipher)).unwrap();
            std::fs::write(&p, &plain).unwrap();
        }
    }
    let before = classify_index_files(&idx_dir);

    // Reopen under a CONCRETE ChaCha config: the pinned-AES ledger must REFUSE.
    let result = AletheiaDB::with_unified_config(plaintext_durable_config_with_algorithm(
        dir.path(),
        Algorithm::ChaCha20Poly1305,
    ));
    let Err(err) = result else {
        panic!("resume must refuse an algorithm change (returned Ok — split-algorithm brick)");
    };
    let msg = format!("{err}");
    assert!(
        msg.contains("algorithm") && msg.contains("aes256gcm") && msg.contains("chacha20poly1305"),
        "expected a precise pinned-vs-resolved algorithm error, got: {msg}"
    );
    assert!(
        indexes.join("rotation.state").exists(),
        "ledger must be RETAINED after an algorithm mismatch"
    );
    assert!(
        read_encryption_state(&indexes).unwrap().is_none(),
        "authority must NOT be flipped on a refused resume"
    );
    assert_eq!(
        classify_index_files(&idx_dir),
        before,
        "no index file may be re-wrapped under the wrong (ChaCha) algorithm"
    );
}

/// Issue #3708 [MEDIUM]: a resume whose source secret changed out-of-band (KCV
/// mismatch) must be refused by `install_pending_enable_wal_keyring` BEFORE it
/// seals+rolls a fresh encrypted WAL segment — leaving NO stray wrong-key
/// segment, so a later reopen with the ORIGINAL secret resumes losslessly. The
/// pre-fix hook sealed a MEK-B segment before the KCV check, bricking the DB even
/// after the correct key was restored.
#[test]
fn enable_resume_wrong_key_refuses_before_wal_seal_no_stray_segment() {
    use crate::storage::wal::segment_reader::max_key_version_in_dir;
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let wal_dir = dir.path().join("wal");
    let key_path = dir.path().join("mek.key");
    crate::encryption::key_provider::FileKeyProvider::generate_key_file(&key_path).unwrap();
    let key = KeyProviderConfig::File {
        path: key_path.clone(),
    };
    // Save MEK-A's bytes so we can restore the correct secret later.
    let mek_a = std::fs::read(&key_path).unwrap();

    // Plaintext DB with a persisted plaintext index snapshot.
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node("N", PropertyMapBuilder::new().insert("k", "v").build())
            .unwrap();
        db.persist_indexes().unwrap();
    }
    // Lay a pending-enable ledger (wal=Pending, index=Pending, KCV of MEK-A). WAL
    // is still plaintext, i.e. the "crash at gap A" the MEDIUM finding describes.
    write_enable_ledger(
        &manager_for(dir.path()),
        &key,
        true,
        false,
        crate::encryption::factory::Algorithm::Auto,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
    )
    .unwrap();
    assert!(indexes.join("rotation.state").exists(), "ledger laid");
    // The WAL is still plaintext at gap A — no encrypted segment yet.
    assert_eq!(
        max_key_version_in_dir(&wal_dir),
        None,
        "WAL is plaintext before the resume (gap A)"
    );
    // Change the source secret out-of-band to a DIFFERENT MEK-B.
    crate::encryption::key_provider::FileKeyProvider::generate_key_file(&key_path).unwrap();

    // Reopen with the WRONG key: must refuse at the KCV check before any seal.
    let Err(err) = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())) else {
        panic!("resume must refuse a changed source secret (returned Ok)");
    };
    let msg = format!("{err}");
    assert!(
        msg.contains("KCV") && msg.to_lowercase().contains("does not match"),
        "expected a precise KCV-mismatch error, got: {msg}"
    );
    assert!(
        indexes.join("rotation.state").exists(),
        "ledger RETAINED after KCV mismatch"
    );
    // The DISCRIMINATOR (MEDIUM): the pre-fix hook sealed+rolled a fresh
    // wrong-key (MEK-B) encrypted segment BEFORE the KCV check; the fix verifies
    // KCV first, so NO encrypted segment is ever written on the refused resume.
    assert_eq!(
        max_key_version_in_dir(&wal_dir),
        None,
        "no stray encrypted WAL segment may be sealed under the wrong key"
    );

    // Restore the ORIGINAL secret (MEK-A) and reopen: this only succeeds if NO
    // stray MEK-B WAL segment was sealed during the refused reopen.
    std::fs::write(&key_path, &mek_a).unwrap();
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        assert_eq!(
            db.node_count(),
            1,
            "data intact — no stray wrong-key segment"
        );
        assert!(db.wal.is_encrypted(), "resume completed the WAL roll");
    }
    assert!(
        !indexes.join("rotation.state").exists(),
        "ledger cleared once the correct-key resume completed"
    );
}

/// Issue #3708 [LOW]: the whole-dir AEIX plaintext sweep must also cover
/// vector/native-usearch index files. Enable a vector index, persist, enable
/// encryption, and assert NO plaintext file survives anywhere under the index
/// dir (including the vector subdir) — guarding against a NEW persist path that
/// writes vector files in plaintext.
#[test]
fn enable_encrypts_vector_index_no_plaintext_survives() {
    use crate::index::vector::{DistanceMetric, HnswConfig};
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let idx_dir = index_files_dir(dir.path());
    let emb: Vec<f32> = vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8];

    {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.vector_index("embedding")
            .hnsw(HnswConfig::new(8, DistanceMetric::Cosine))
            .enable()
            .unwrap();
        db.create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert("t", "rust")
                .insert_vector("embedding", &emb)
                .build(),
        )
        .unwrap();
        db.persist_indexes().unwrap();

        db.enable_encryption(key.clone()).unwrap();
        db.persist_indexes().expect("live persist after enable");

        // Whole-dir sweep (includes the vector/usearch subdir): no plaintext.
        let (total, plain, aeix) = classify_index_files(&idx_dir);
        assert!(total > 0, "a vector index persisted files to sweep");
        assert_eq!(
            plain, 0,
            "no plaintext vector/index file survives enable (whole-dir sweep)"
        );
        assert_eq!(aeix, total, "every persisted file (incl. vector) is AEIX");
    }

    // Reopen: the vector-indexed node survives under the flipped authority.
    let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    assert_eq!(db.node_count(), 1, "vector-indexed node survives reopen");
    assert!(db.wal.is_encrypted());
}

/// Issue #3708 P2 (design §8 traceability): `resume_after_index_wrap_before_install`.
///
/// The live index keyring install is process-local and leaves NO durable trace,
/// so a crash AFTER the on-disk plaintext→AEIX wrap but BEFORE the install/
/// `mark_index_complete` lands the ledger in the IDENTICAL durable state
/// (`index=Pending`, every index file already AEIX) as a crash mid-wrap. This
/// named test asserts convergence at that exact durable state; it deliberately
/// collapses onto `enable_crash_mid_index_wrap_resumes` (which injects the
/// harder partial-wrap mix) — the distinction here is "all files already AEIX,
/// nothing left to wrap", proving the resume's idempotent skip + flip + clear.
#[test]
fn resume_after_index_wrap_before_install() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let idx_dir = index_files_dir(dir.path());

    {
        let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        db.create_node("N", PropertyMapBuilder::new().insert("k", "v").build())
            .unwrap();
        db.persist_indexes().unwrap();
        db.enable_encryption(key.clone()).unwrap();
    }

    // Rewind to "after wrap, before install/complete": authority removed, ledger
    // re-laid index=Pending, wal=Complete — but leave EVERY file AEIX (no
    // un-wrap), the durable image of a crash after the wrap and before install.
    std::fs::remove_file(encryption_state_path(&indexes)).unwrap();
    {
        let mgr = manager_for(dir.path());
        write_enable_ledger(
            &mgr,
            &key,
            true,
            false,
            crate::encryption::factory::Algorithm::Auto,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        crate::db::rotation::mark_wal_complete(&mgr).unwrap();
    }
    let (_, plain_before, aeix_before) = classify_index_files(&idx_dir);
    assert!(
        plain_before == 0 && aeix_before > 0,
        "precondition: index dir fully AEIX (wrap already done)"
    );

    // Reopen: resume finds nothing to wrap (idempotent skip), flips, clears.
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
        assert_eq!(db.node_count(), 1, "data intact");
        assert!(db.wal.is_encrypted());
    }
    let (_, plain_after, aeix_after) = classify_index_files(&idx_dir);
    assert_eq!(plain_after, 0);
    assert!(aeix_after > 0);
    assert!(
        read_encryption_state(&indexes).unwrap().unwrap().enabled,
        "authority flipped by resume"
    );
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
}

/// Issue #3708 P4 (design §8 traceability): `resume_after_cold_wrap_before_install`.
///
/// The cold keyring install is process-local (no durable trace), so a crash
/// AFTER the cold bare→ACV1 wrap but BEFORE the install/`mark_cold_complete`
/// lands the ledger in the IDENTICAL durable state (`cold=Pending`, every value
/// already ACV1) as a crash mid-cold-wrap. This named test asserts convergence
/// at that state; it collapses onto `enable_crash_mid_cold_wrap_resumes` (which
/// injects the harder partial-wrap mix) — here every value is already ACV1, so
/// the resume's idempotent skip + flip + clear is what is proven.
#[test]
fn resume_after_cold_wrap_before_install() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let cold_vid = 9401u64;

    {
        let mut db =
            AletheiaDB::with_unified_config(plaintext_durable_config_with_cold(dir.path()))
                .unwrap();
        db.create_node("Hot", PropertyMapBuilder::new().insert("h", "1").build())
            .unwrap();
        seed_bare_cold_node(&db, cold_vid, 700, "Dana");
        db.persist_indexes().unwrap();
        db.enable_encryption(key.clone()).unwrap();
    }

    // Rewind to "after cold wrap, before install/complete": authority removed,
    // ledger re-laid wal/index=Complete, cold=Pending — every cold value stays
    // ACV1 (no roll-back), the durable image of a crash after the cold wrap.
    std::fs::remove_file(encryption_state_path(&indexes)).unwrap();
    {
        let mgr = manager_for(dir.path());
        write_enable_ledger(
            &mgr,
            &key,
            true,
            true,
            crate::encryption::factory::Algorithm::Auto,
            crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        )
        .unwrap();
        crate::db::rotation::mark_wal_complete(&mgr).unwrap();
        crate::db::rotation::mark_index_complete(&mgr).unwrap();
    }

    // Reopen WITH the cold tier: cold resume finds every value already ACV1
    // (idempotent skip), flips the authority, clears the ledger.
    {
        let db = AletheiaDB::with_unified_config(plaintext_durable_config_with_cold(dir.path()))
            .unwrap();
        assert!(db.wal.is_encrypted());
        let tiered = db.historical.read().tiered_storage_arc().unwrap();
        assert!(
            tiered
                .cold_storage()
                .raw_node_value_is_acv1_for_test(cold_vid),
            "cold value stays ACV1 across the resume"
        );
    }
    assert!(
        read_encryption_state(&indexes).unwrap().unwrap().enabled,
        "authority flipped by cold resume"
    );
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
}

/// ADR-0073 Phase 3: an enable under `cnsa2` records HKDF-SHA384 before its
/// ledger, so a crash after the ledger resumes with the same keys.
#[test]
fn cnsa2_enable_resume_derives_with_the_recorded_kdf() {
    use crate::crypto_profile::CryptoProfile;
    use crate::db::key_derivation_state::{read_key_derivation, write_key_derivation};
    use crate::encryption::KeyDerivationAlgorithm;
    use crate::encryption::factory::Algorithm;

    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let config = || {
        let mut config = plaintext_durable_config_with_algorithm(dir.path(), Algorithm::Aes256Gcm);
        config.crypto_profile = CryptoProfile::Cnsa2;
        config
    };
    {
        let db = AletheiaDB::with_unified_config(config()).unwrap();
        db.create_node("N", PropertyMapBuilder::new().build())
            .unwrap();
        db.persist_indexes().unwrap();
    }
    // The enable's first two durable steps, then a crash.
    write_key_derivation(&indexes, KeyDerivationAlgorithm::HkdfSha384).unwrap();
    write_enable_ledger(
        &manager_for(dir.path()),
        &key,
        true,
        false,
        Algorithm::Aes256Gcm,
        KeyDerivationAlgorithm::HkdfSha384,
    )
    .unwrap();

    {
        let db = AletheiaDB::with_unified_config(config()).unwrap();
        assert_eq!(db.key_derivation, KeyDerivationAlgorithm::HkdfSha384);
        assert!(db.wal.is_encrypted(), "resume rolled the WAL");
        assert_eq!(db.node_count(), 1);
    }
    assert!(!indexes.join("rotation.state").exists(), "ledger cleared");
    assert_eq!(
        read_key_derivation(&indexes).unwrap(),
        Some(KeyDerivationAlgorithm::HkdfSha384)
    );
    let db = AletheiaDB::with_unified_config(config()).unwrap();
    assert!(db.wal.is_encrypted());
    assert_eq!(db.node_count(), 1);
}

/// The default profile's enable records HKDF-SHA256, which also replaces a
/// record an earlier cnsa2 enable left behind.
#[test]
fn default_enable_records_hkdf_sha256() {
    use crate::db::key_derivation_state::{read_key_derivation, write_key_derivation};
    use crate::encryption::KeyDerivationAlgorithm;

    let dir = tempfile::tempdir().unwrap();
    let key = key_source_at(dir.path());
    let indexes = dir.path().join("indexes");
    let mut db = AletheiaDB::with_unified_config(plaintext_durable_config(dir.path())).unwrap();
    db.create_node("N", PropertyMapBuilder::new().build())
        .unwrap();
    write_key_derivation(&indexes, KeyDerivationAlgorithm::HkdfSha384).unwrap();
    db.enable_encryption(key).unwrap();
    assert_eq!(db.key_derivation, KeyDerivationAlgorithm::HkdfSha256);
    drop(db);
    assert_eq!(
        read_key_derivation(&indexes).unwrap(),
        Some(KeyDerivationAlgorithm::HkdfSha256)
    );
    assert_eq!(node_count_after_reopen(dir.path()), 1);
}
