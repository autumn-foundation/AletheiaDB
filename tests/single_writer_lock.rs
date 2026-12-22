//! One live handle per database directory (Issue #4030).
//!
//! Two handles that each opened a directory before the other's writes used to
//! hand out the same ids. Both commits were acknowledged, and the next open
//! kept only one. Open now refuses the second handle.

use std::path::Path;
use std::process::{Command, Output};

use aletheiadb::core::error::{Error, StorageError};
use aletheiadb::core::error_code::ErrorCode;
use aletheiadb::{AletheiaDB, PropertyMapBuilder, WalConfigBuilder};

fn props(by: &str) -> aletheiadb::PropertyMap {
    PropertyMapBuilder::new().insert("by", by).build()
}

#[track_caller]
fn assert_refused(result: aletheiadb::Result<AletheiaDB>) {
    let err = result.expect_err("a second live handle must be refused");
    assert!(
        matches!(err, Error::Storage(StorageError::DatabaseLocked { .. })),
        "{err:?}"
    );
    assert_eq!(err.classify(), (ErrorCode::FailedPrecondition, false));
}

/// Runs the CLI, a separate process, against `data_dir`.
fn cli_create_node(data_dir: &Path, label: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_aletheia"))
        .args(["node", "create", label])
        .env_remove("ALETHEIADB_CONFIG")
        .env("ALETHEIADB_DATA_DIR", data_dir)
        .output()
        .expect("spawn aletheia")
}

#[test]
fn second_handle_in_one_process_is_refused_and_no_commit_is_lost() {
    let tmp = tempfile::tempdir().unwrap();
    let first = AletheiaDB::open(tmp.path()).unwrap();
    assert_refused(AletheiaDB::open(tmp.path()));

    let a = first.create_node("A", props("first")).unwrap();
    drop(first);

    let second = AletheiaDB::open(tmp.path()).unwrap();
    let b = second.create_node("B", props("second")).unwrap();
    assert_ne!(a, b);
    drop(second);

    let db = AletheiaDB::open(tmp.path()).unwrap();
    for (id, by) in [(a, "first"), (b, "second")] {
        let node = db.get_node(id).unwrap();
        assert_eq!(node.properties.get("by").and_then(|v| v.as_str()), Some(by));
    }
}

#[test]
fn second_process_is_refused_until_the_first_closes() {
    let tmp = tempfile::tempdir().unwrap();
    let db = AletheiaDB::open(tmp.path()).unwrap();
    let a = db.create_node("A", props("first")).unwrap();

    let refused = cli_create_node(tmp.path(), "B");
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("is already open"), "{stderr}");
    assert!(stderr.contains("daemon"), "{stderr}");
    // Windows cannot read a locked file, so there the message has no pid.
    #[cfg(unix)]
    assert!(
        stderr.contains(&format!("in process {}", std::process::id())),
        "{stderr}"
    );
    drop(db);

    let accepted = cli_create_node(tmp.path(), "B");
    assert!(
        accepted.status.success(),
        "{}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    let db = AletheiaDB::open(tmp.path()).unwrap();
    assert!(db.get_node(a).is_ok());
    assert_eq!(db.node_count(), 2);
}

/// The two constructors use different configs but the same WAL directory.
#[test]
fn a_wal_only_handle_conflicts_with_a_full_open() {
    let tmp = tempfile::tempdir().unwrap();
    let wal = || {
        WalConfigBuilder::new()
            .wal_dir(tmp.path().join("wal"))
            .build()
    };
    let first = AletheiaDB::open(tmp.path()).unwrap();
    assert_refused(AletheiaDB::with_wal_config(wal()));
    drop(first);
    let _first = AletheiaDB::with_wal_config(wal()).unwrap();
    assert_refused(AletheiaDB::open(tmp.path()));
}

/// Separate WAL directories, one persistence directory: the two handles would
/// overwrite each other's index snapshot.
#[test]
fn a_shared_persistence_directory_conflicts() {
    let tmp = tempfile::tempdir().unwrap();
    let config = |wal: &str| {
        let mut config = aletheiadb::config::durable_config_for_data_dir(tmp.path());
        config.wal.wal_dir = tmp.path().join(wal);
        config
    };
    let _first = AletheiaDB::with_unified_config(config("wal-a")).unwrap();
    assert_refused(AletheiaDB::with_unified_config(config("wal-b")));
}

#[cfg(unix)]
#[test]
fn a_symlink_to_the_directory_is_the_same_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    let alias = tmp.path().join("alias");
    let _first = AletheiaDB::open(&real).unwrap();
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    assert_refused(AletheiaDB::open(&alias));
}

/// A transaction can outlive the handle and still commit through the WAL.
#[test]
fn a_live_write_transaction_keeps_the_claim() {
    let tmp = tempfile::tempdir().unwrap();
    let db = AletheiaDB::open(tmp.path()).unwrap();
    let tx = db.write_transaction().unwrap();
    drop(db);
    assert_refused(AletheiaDB::open(tmp.path()));
    drop(tx);
    AletheiaDB::open(tmp.path()).unwrap();
}

#[test]
fn a_crashed_owner_does_not_block_the_next_open() {
    let tmp = tempfile::tempdir().unwrap();
    let db = AletheiaDB::open(tmp.path()).unwrap();
    let a = db.create_node("A", props("first")).unwrap();
    db.simulate_crash();
    assert!(AletheiaDB::open(tmp.path()).unwrap().get_node(a).is_ok());
}

#[test]
fn a_failed_open_releases_the_claim() {
    let tmp = tempfile::tempdir().unwrap();
    let mut bad = aletheiadb::config::durable_config_for_data_dir(tmp.path());
    std::fs::create_dir_all(&bad.persistence.data_dir).unwrap();
    let authority = bad.persistence.data_dir.join("encryption.state");
    std::fs::write(&authority, "garbage").unwrap();
    bad.persistence.enabled = true;
    assert!(AletheiaDB::with_unified_config(bad).is_err());
    std::fs::remove_file(&authority).unwrap();
    AletheiaDB::open(tmp.path()).unwrap();
}

/// A restore writes index files before it opens the target, so it needs the
/// claim too. A fresh open has no manifest yet, so the "target is not empty"
/// check alone does not stop it.
#[test]
fn a_restore_into_an_open_directory_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let artifact = tmp.path().join("backup.albk");
    let source = AletheiaDB::new().unwrap();
    source.create_node("A", props("source")).unwrap();
    source.backup(&artifact).unwrap();

    let target = tmp.path().join("target");
    let open =
        AletheiaDB::with_wal_config(WalConfigBuilder::new().wal_dir(target.join("wal")).build())
            .unwrap();
    assert_refused(AletheiaDB::restore_to_data_dir(&artifact, &target));
    drop(open);
    let restored = AletheiaDB::restore_to_data_dir(&artifact, &target).unwrap();
    assert_eq!(restored.node_count(), 1);
}
