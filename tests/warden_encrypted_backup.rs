//! Warden: a `.albk` backup of an encrypted database must not be readable
//! without the database's key.
//!
//! Threat model: an attacker who can read a backup file of a database that runs
//! with encryption at rest (stolen or decommissioned backup media, a leaked
//! offsite bucket) can read every node, edge, property value and version in it
//! with no key, through the public restore path (`AletheiaDB::restore`, or
//! `aletheia restore`), and no operator did anything the docs told them not to
//! do. ADR-0028 lists "Backup exposure: backups remain encrypted without MEK"
//! as an in-scope threat, and `docs/ENCRYPTION.md` names backups in the threat
//! model ("Unauthorized disk access -- Stolen drives, decommissioned hardware,
//! backups").
//!
//! Each test seeds an encrypted durable database with sentinel values, takes a
//! backup through `AletheiaDB::backup` (what `aletheia backup` calls), and then
//! plays the attacker, who has the `.albk` file and nothing else.

use std::path::{Path, PathBuf};

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::property::PropertyMapBuilder;
use aletheiadb::encryption::FileKeyProvider;
use aletheiadb::encryption::config::EncryptionConfig;
use aletheiadb::storage::index_persistence::PersistenceConfig;
use aletheiadb::{AletheiaDB, NodeId};

/// A property value the attacker must not be able to read from the backup.
const SENTINEL_VALUE: &str = "warden-backup-secret-7f3a@sentinel.invalid";
/// A property key the attacker must not be able to read from the backup.
const SENTINEL_KEY: &str = "warden_backup_ssn";

/// The operator's encrypted, durable database (the documented setup:
/// `EncryptionConfig::file_based` over a durable data directory).
fn encrypted_db(root: &Path) -> AletheiaDB {
    let key_file = root.join("mek.key");
    if !key_file.exists() {
        FileKeyProvider::generate_key_file(&key_file).expect("generate MEK");
    }
    let config = AletheiaDBConfig::builder()
        .wal(WalConfigBuilder::new().wal_dir(root.join("wal")).build())
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: root.join("data"),
            load_on_startup: true,
            ..Default::default()
        })
        .encryption(EncryptionConfig::file_based(&key_file))
        .build();
    AletheiaDB::with_unified_config(config).expect("open encrypted db")
}

/// Seed the sentinel and back the database up. Returns the backup path (in a
/// directory of its own, as an offsite copy would be) and the seeded node.
fn back_up_encrypted_db(operator: &Path, offsite: &Path) -> (PathBuf, NodeId) {
    let db = encrypted_db(operator);
    let node = db
        .create_node(
            "Patient",
            PropertyMapBuilder::new()
                .insert(SENTINEL_KEY, SENTINEL_VALUE)
                .build(),
        )
        .expect("seed sentinel");
    let backup = offsite.join("nightly.albk");
    db.backup(&backup).expect("backup");
    (backup, node)
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

/// The attacker restores the stolen backup with the public API and no key.
/// The restore must not hand back the sentinel.
#[test]
fn encrypted_db_backup_does_not_restore_without_the_key() {
    let operator = tempfile::tempdir().expect("operator dir");
    let offsite = tempfile::tempdir().expect("offsite dir");
    let (backup, node) = back_up_encrypted_db(operator.path(), offsite.path());

    // The attacker's process: no key file, no encryption config.
    match AletheiaDB::restore(&backup) {
        Err(_) => {}
        Ok(restored) => {
            let leaked = restored.get_node(node).ok().and_then(|n| {
                n.properties
                    .get(SENTINEL_KEY)
                    .and_then(|v| v.as_str().map(str::to_owned))
            });
            panic!(
                "a keyless restore of an encrypted database's backup succeeded and \
                 returned the sentinel: {SENTINEL_KEY} = {leaked:?}"
            );
        }
    }
}

/// The same attacker, without the restore API: the archive body is a zstd
/// stream after a 6-byte header. Its bytes must not hold the sentinel.
#[test]
fn encrypted_db_backup_bytes_hold_no_plaintext() {
    let operator = tempfile::tempdir().expect("operator dir");
    let offsite = tempfile::tempdir().expect("offsite dir");
    let (backup, _) = back_up_encrypted_db(operator.path(), offsite.path());

    let raw = std::fs::read(&backup).expect("read backup");
    assert!(
        !contains(&raw, SENTINEL_VALUE),
        "the backup file holds the sentinel value in clear"
    );
    // A plaintext archive's body is a zstd frame; an encrypted one is not, so
    // a decode failure is the expected outcome after the fix.
    if let Ok(body) = zstd::decode_all(raw.get(6..).unwrap_or_default()) {
        assert!(
            !contains(&body, SENTINEL_VALUE),
            "the backup body decompresses to the sentinel value with no key"
        );
        assert!(
            !contains(&body, SENTINEL_KEY),
            "the backup body decompresses to the sentinel key with no key"
        );
    }
}

// ── After the fix: the operator, who holds the key, still restores ──────────

fn mek_config(operator: &Path) -> EncryptionConfig {
    EncryptionConfig::file_based(operator.join("mek.key"))
}

fn sentinel_of(db: &AletheiaDB, node: NodeId) -> Option<String> {
    db.get_node(node).ok().and_then(|n| {
        n.properties
            .get(SENTINEL_KEY)
            .and_then(|v| v.as_str().map(str::to_owned))
    })
}

/// Every file under `root` whose bytes hold the sentinel value in clear.
fn files_holding_sentinel(root: &Path) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("list dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if std::fs::read(&path).is_ok_and(|bytes| contains(&bytes, SENTINEL_VALUE)) {
                hits.push(path);
            }
        }
    }
    hits
}

/// The key holder restores the encrypted backup into an ephemeral database.
#[test]
fn encrypted_db_backup_restores_with_the_key() {
    let operator = tempfile::tempdir().expect("operator dir");
    let offsite = tempfile::tempdir().expect("offsite dir");
    let (backup, node) = back_up_encrypted_db(operator.path(), offsite.path());

    let restored = AletheiaDB::restore_encrypted(&backup, &mek_config(operator.path()))
        .expect("restore with the key");
    assert_eq!(
        sentinel_of(&restored, node).as_deref(),
        Some(SENTINEL_VALUE)
    );
}

/// A durable restore with the key comes back encrypted at rest: no file in
/// the restored directory holds the sentinel, and a plain `open(data_dir)`
/// reopens it (the restore recorded the key source).
#[test]
fn encrypted_db_backup_restores_durably_and_stays_encrypted() {
    let operator = tempfile::tempdir().expect("operator dir");
    let offsite = tempfile::tempdir().expect("offsite dir");
    let target = tempfile::tempdir().expect("restore target");
    let (backup, node) = back_up_encrypted_db(operator.path(), offsite.path());

    {
        let restored = AletheiaDB::restore_to_data_dir_encrypted(
            &backup,
            target.path(),
            &mek_config(operator.path()),
        )
        .expect("durable restore with the key");
        assert_eq!(
            sentinel_of(&restored, node).as_deref(),
            Some(SENTINEL_VALUE)
        );
        restored
            .persist_indexes()
            .expect("persist restored indexes");
    }

    assert_eq!(
        files_holding_sentinel(target.path()),
        Vec::<PathBuf>::new(),
        "a durable restore of an encrypted backup wrote plaintext to disk"
    );

    let reopened = AletheiaDB::open(target.path()).expect("reopen the restored database");
    assert_eq!(
        sentinel_of(&reopened, node).as_deref(),
        Some(SENTINEL_VALUE)
    );
}

/// A different master key does not open the backup.
#[test]
fn encrypted_db_backup_refuses_another_key() {
    let operator = tempfile::tempdir().expect("operator dir");
    let offsite = tempfile::tempdir().expect("offsite dir");
    let (backup, _) = back_up_encrypted_db(operator.path(), offsite.path());

    let other_key = offsite.path().join("other.key");
    FileKeyProvider::generate_key_file(&other_key).expect("generate another MEK");
    let err = AletheiaDB::restore_encrypted(&backup, &EncryptionConfig::file_based(&other_key))
        .expect_err("another key must not open the backup");
    assert!(
        matches!(
            err,
            aletheiadb::Error::Backup(aletheiadb::storage::backup::BackupError::DecryptionFailed(
                _
            ))
        ),
        "expected DecryptionFailed, got {err:?}"
    );
}

/// The keyless durable restore (what `aletheia restore` runs without an
/// encryption config) refuses too, and leaves no plaintext behind.
#[test]
fn encrypted_db_backup_durable_restore_without_the_key_is_refused() {
    let operator = tempfile::tempdir().expect("operator dir");
    let offsite = tempfile::tempdir().expect("offsite dir");
    let target = tempfile::tempdir().expect("restore target");
    let (backup, _) = back_up_encrypted_db(operator.path(), offsite.path());

    let err = AletheiaDB::restore_to_data_dir(&backup, target.path())
        .expect_err("a keyless durable restore must be refused");
    assert!(
        matches!(
            err,
            aletheiadb::Error::Backup(aletheiadb::storage::backup::BackupError::EncryptedArtifact)
        ),
        "expected EncryptedArtifact, got {err:?}"
    );
    assert!(files_holding_sentinel(target.path()).is_empty());
}

// ── The same contract through the CLI (`aletheia restore`) ──────────────────

fn run_cli(args: &[&str], data_dir: &Path) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_aletheia"))
        .args(args)
        .env_remove("ALETHEIADB_CONFIG")
        .env("ALETHEIADB_DATA_DIR", data_dir)
        .output()
        .expect("run aletheia")
}

/// `aletheia restore` without a key refuses the encrypted backup and leaves
/// no plaintext; with `--key-file` it restores a database that reopens.
#[test]
fn cli_restore_of_encrypted_backup_needs_the_key() {
    let operator = tempfile::tempdir().expect("operator dir");
    let offsite = tempfile::tempdir().expect("offsite dir");
    let (backup, node) = back_up_encrypted_db(operator.path(), offsite.path());
    let backup_arg = backup.to_str().expect("utf-8 path");

    let keyless_target = tempfile::tempdir().expect("keyless target");
    let keyless = run_cli(&["restore", backup_arg], keyless_target.path());
    assert!(
        !keyless.status.success(),
        "a keyless `aletheia restore` of an encrypted backup succeeded"
    );
    assert!(
        String::from_utf8_lossy(&keyless.stderr).contains("encrypted at rest"),
        "the refusal should say the backup is encrypted: {}",
        String::from_utf8_lossy(&keyless.stderr)
    );
    assert!(files_holding_sentinel(keyless_target.path()).is_empty());

    let target = tempfile::tempdir().expect("keyed target");
    let key_file = operator.path().join("mek.key");
    let keyed = run_cli(
        &[
            "restore",
            backup_arg,
            "--key-file",
            key_file.to_str().expect("utf-8 path"),
        ],
        target.path(),
    );
    assert!(
        keyed.status.success(),
        "`aletheia restore --key-file` failed: {}",
        String::from_utf8_lossy(&keyed.stderr)
    );
    assert!(files_holding_sentinel(target.path()).is_empty());
    let reopened = AletheiaDB::open(target.path()).expect("reopen the restored database");
    assert_eq!(
        sentinel_of(&reopened, node).as_deref(),
        Some(SENTINEL_VALUE)
    );
}
