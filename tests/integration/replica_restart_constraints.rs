//! A replica that restarts keeps the unique constraints that it received
//! through replication (Issue #4160).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::NodeId;
use aletheiadb::core::error::{ConstraintError, Error, Result};
use aletheiadb::storage::index_persistence::manifest::load_manifest;
use aletheiadb::{
    AletheiaDB, DurabilityMode, FetchOutcome, InProcessSource, PropertyMap, PropertyMapBuilder,
    ReplicationOptions, ReplicationSource,
};

/// A source that cannot be reached: the primary is gone.
struct OfflineSource;

impl ReplicationSource for OfflineSource {
    fn fetch_entries(&mut self, _from_lsn: u64, _max_entries: usize) -> Result<FetchOutcome> {
        Err(Error::Other("primary offline".to_string()))
    }

    fn fetch_snapshot(&mut self, _dest: &Path) -> Result<u64> {
        Err(Error::Other("primary offline".to_string()))
    }
}

/// Serves the snapshot of `inner`, then no entries.
struct SnapshotOnlySource(InProcessSource);

impl ReplicationSource for SnapshotOnlySource {
    fn fetch_entries(&mut self, from_lsn: u64, max_entries: usize) -> Result<FetchOutcome> {
        OfflineSource.fetch_entries(from_lsn, max_entries)
    }

    fn fetch_snapshot(&mut self, dest: &Path) -> Result<u64> {
        self.0.fetch_snapshot(dest)
    }
}

fn primary() -> (tempfile::TempDir, Arc<AletheiaDB>) {
    let dir = tempfile::tempdir().expect("primary dir");
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .durability_mode(DurabilityMode::Synchronous)
                .build(),
        )
        .build();
    let db = AletheiaDB::with_unified_config(config).expect("primary");
    (dir, Arc::new(db))
}

fn source(primary: &Arc<AletheiaDB>) -> Box<dyn ReplicationSource> {
    Box::new(InProcessSource::new(Arc::clone(primary)))
}

fn fast() -> ReplicationOptions {
    ReplicationOptions {
        poll_interval: Duration::from_millis(10),
        batch_max_entries: 500,
        persist_every: Some(Duration::from_millis(50)),
        persist_every_entries: 1,
    }
}

fn email(value: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("email", value).build()
}

fn enable(db: &AletheiaDB, property: &str) {
    db.unique_constraint("Person", property)
        .enable()
        .expect("enable");
}

fn constraints(db: &AletheiaDB) -> Vec<(String, String)> {
    let mut all = db.list_unique_constraints();
    all.sort();
    all
}

fn person(properties: &[&str]) -> Vec<(String, String)> {
    properties
        .iter()
        .map(|p| ("Person".to_string(), (*p).to_string()))
        .collect()
}

fn index_file(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join("indexes").join("indexes").join(name)
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Wait until the replica applied all that the primary holds, and its index
/// snapshot on disk covers it. A restart then resumes after all of it.
fn wait_for_snapshot(primary: &AletheiaDB, replica: &AletheiaDB, data_dir: &Path) {
    let marker = primary
        .create_node("Marker", PropertyMap::new())
        .expect("marker");
    wait_for("catch-up", || replica.get_node(marker).is_ok());
    wait_for_persist(replica, data_dir);
}

/// Wait until the index snapshot on disk covers all that the replica applied.
fn wait_for_persist(replica: &AletheiaDB, data_dir: &Path) {
    let applied = replica
        .replication_progress()
        .expect("progress")
        .last_applied_lsn;
    let manifest = index_file(data_dir, "manifest.idx");
    wait_for("index snapshot", || {
        load_manifest(&manifest).is_ok_and(|m| m.lsn >= applied)
    });
}

fn assert_taken(db: &AletheiaDB, value: &str, owner: NodeId) {
    match db.create_node("Person", email(value)) {
        Err(Error::Constraint(ConstraintError::UniqueViolation {
            existing_node_id, ..
        })) => assert_eq!(existing_node_id, owner),
        other => panic!("expected UniqueViolation for {value}, got {other:?}"),
    }
}

#[test]
fn restarted_replica_keeps_a_streamed_constraint_and_enforces_it_once_promoted() {
    let (_dir, primary) = primary();
    enable(&primary, "email");
    let a = primary.create_node("Person", email("a@x")).expect("a");

    let dir = tempfile::tempdir().expect("replica dir");
    {
        let replica = AletheiaDB::open(dir.path()).expect("open replica");
        replica
            .start_replication(source(&primary), fast())
            .expect("start");
        wait_for_snapshot(&primary, &replica, dir.path());
        assert_eq!(constraints(&replica), person(&["email"]));
    }

    // The primary is lost before the replica is back.
    let replica = AletheiaDB::open(dir.path()).expect("reopen replica");
    assert_eq!(constraints(&replica), person(&["email"]));
    replica
        .start_replication(Box::new(OfflineSource), fast())
        .expect("start");
    let report = replica.promote_to_primary().expect("promote");
    assert_eq!(report.index_persist_error, None);
    assert_taken(&replica, "a@x", a);
    drop(replica);

    let reopened = AletheiaDB::open(dir.path()).expect("reopen promoted node");
    assert_eq!(constraints(&reopened), person(&["email"]));
    assert_taken(&reopened, "a@x", a);
}

/// The bootstrap snapshot declares `email` in the replica's own WAL, so only
/// the recorded set can tell a restart that the primary dropped it.
#[test]
fn restarted_replica_does_not_bring_back_a_dropped_constraint() {
    let (_dir, primary) = primary();
    enable(&primary, "email");
    enable(&primary, "name");
    primary.create_node("Person", email("a@x")).expect("a");

    let dir = tempfile::tempdir().expect("replica dir");
    {
        let replica =
            AletheiaDB::bootstrap_replica(source(&primary), dir.path(), fast()).expect("bootstrap");
        assert_eq!(constraints(&replica), person(&["email", "name"]));
        primary
            .disable_unique_constraint("Person", "email")
            .expect("disable");
        // Nothing follows the drop. So the snapshot is not past the local
        // declarations, and the restart replays them.
        wait_for("the drop", || constraints(&replica) == person(&["name"]));
        wait_for_persist(&replica, dir.path());
    }

    {
        let replica = AletheiaDB::open(dir.path()).expect("reopen replica");
        assert_eq!(constraints(&replica), person(&["name"]));
        replica
            .start_replication(Box::new(OfflineSource), fast())
            .expect("start");
        replica.promote_to_primary().expect("promote");
        replica
            .create_node("Person", email("a@x"))
            .expect("duplicate email is allowed");
    }

    let reopened = AletheiaDB::open(dir.path()).expect("reopen promoted node");
    assert_eq!(constraints(&reopened), person(&["name"]));
}

/// The recorded set describes the replica. DDL that the node runs later, as a
/// writable database, wins over it at every restart.
#[test]
fn local_ddl_after_the_replica_life_wins() {
    let (_dir, primary) = primary();
    enable(&primary, "email");
    enable(&primary, "name");

    for promote in [true, false] {
        let dir = tempfile::tempdir().expect("replica dir");
        {
            let replica = AletheiaDB::open(dir.path()).expect("open replica");
            replica
                .start_replication(source(&primary), fast())
                .expect("start");
            wait_for_snapshot(&primary, &replica, dir.path());
            if promote {
                replica.promote_to_primary().expect("promote");
                replica
                    .disable_unique_constraint("Person", "email")
                    .expect("disable");
            }
        }
        if !promote {
            // Opened with no replication, the directory is a writable node.
            let node = AletheiaDB::open(dir.path()).expect("open standalone");
            assert_eq!(constraints(&node), person(&["email", "name"]));
            node.disable_unique_constraint("Person", "email")
                .expect("disable");
        }
        let reopened = AletheiaDB::open(dir.path()).expect("reopen");
        assert_eq!(
            constraints(&reopened),
            person(&["name"]),
            "promote={promote}"
        );
    }
}

/// A bootstrapped replica writes the snapshot's constraints to its own WAL, so
/// its local WAL position is ahead of the last LSN that it applied. A persist
/// at shutdown must not record that position: the restart would skip the
/// primary's writes between the two.
#[test]
fn restart_does_not_skip_writes_that_a_bootstrapped_replica_never_applied() {
    let (_dir, primary) = primary();
    for property in ["email", "name", "phone", "badge"] {
        enable(&primary, property);
    }

    let dir = tempfile::tempdir().expect("replica dir");
    {
        let snapshot_only = SnapshotOnlySource(InProcessSource::new(Arc::clone(&primary)));
        let replica = AletheiaDB::bootstrap_replica(Box::new(snapshot_only), dir.path(), fast())
            .expect("bootstrap");
        primary
            .disable_unique_constraint("Person", "email")
            .expect("disable");
        replica.persist_indexes().expect("persist");
    }
    let a = primary.create_node("Person", email("a@x")).expect("a");

    let replica = AletheiaDB::open(dir.path()).expect("reopen replica");
    replica
        .start_replication(source(&primary), fast())
        .expect("start");
    wait_for_snapshot(&primary, &replica, dir.path());
    assert!(replica.get_node(a).is_ok(), "the create was skipped");
    assert_eq!(constraints(&replica), person(&["badge", "name", "phone"]));
}

/// Without the recorded set the node would accept duplicates once promoted, so
/// a damaged file stops the open and the error names the file.
#[test]
fn a_damaged_constraint_file_refuses_the_open() {
    let (_dir, primary) = primary();
    enable(&primary, "email");

    let dir = tempfile::tempdir().expect("replica dir");
    {
        let replica = AletheiaDB::open(dir.path()).expect("open replica");
        replica
            .start_replication(source(&primary), fast())
            .expect("start");
        wait_for_snapshot(&primary, &replica, dir.path());
    }
    let file = index_file(dir.path(), "replicated_constraints.idx");
    std::fs::write(&file, b"damaged").expect("damage the file");

    let error = match AletheiaDB::open(dir.path()) {
        Ok(_) => panic!("the open must fail"),
        Err(e) => e.to_string(),
    };
    assert!(
        error.contains(&file.display().to_string()),
        "the error must name the file: {error}"
    );

    // The way out that the error names.
    std::fs::remove_file(&file).expect("delete the file");
    AletheiaDB::open(dir.path()).expect("open without the file");
}
