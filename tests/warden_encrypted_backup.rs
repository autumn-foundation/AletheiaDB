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
