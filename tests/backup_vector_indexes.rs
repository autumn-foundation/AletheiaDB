//! Issue #3890: an `.albk` backup carries the vector index configs.
//!
//! Each restore path must give a database with the same vector indexes and
//! temporal vector indexes as the source.
//!
//! All tests are `#[serial]`: a restore clears the process-global string
//! interner.

use std::collections::BTreeSet;
use std::path::Path;

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::NodeId;
use aletheiadb::core::temporal::{Timestamp, time};
use aletheiadb::index::vector::temporal::{
    RetentionPolicy, SnapshotStrategy, TemporalVectorConfig,
};
use aletheiadb::index::vector::{CustomMetric, DistanceMetric, HnswConfig};
use aletheiadb::{AletheiaDB, DurabilityMode, PitrTarget, PropertyMapBuilder};
use serial_test::serial;
use tempfile::TempDir;

fn hnsw() -> HnswConfig {
    HnswConfig::new(2, DistanceMetric::Cosine)
}

fn temporal() -> TemporalVectorConfig {
    TemporalVectorConfig {
        snapshot_strategy: SnapshotStrategy::TransactionInterval(10),
        retention_policy: RetentionPolicy::KeepAll,
        max_snapshots: 5_000,
        full_snapshot_interval: 4,
        hnsw_config: Some(hnsw()),
    }
}

fn title_hnsw() -> HnswConfig {
    HnswConfig::new(3, DistanceMetric::Euclidean)
}

/// Nodes and times that the checks use.
struct Fixture {
    kept: NodeId,
    gone: NodeId,
    /// A time when both `kept` and `gone` have a vector.
    between: Timestamp,
}

/// Enable two vector indexes and one temporal vector index, then write.
fn populate(db: &AletheiaDB) -> Fixture {
    db.enable_vector_index("embedding", hnsw()).unwrap();
    db.enable_temporal_vector_index("embedding", temporal())
        .unwrap();
    db.enable_vector_index("title_vec", title_hnsw()).unwrap();

    let kept = db
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[1.0, 0.0])
                .insert_vector("title_vec", &[0.0, 0.0, 1.0])
                .build(),
        )
        .unwrap();
    let gone = db
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[0.9, 0.1])
                .build(),
        )
        .unwrap();
    let between = time::now();
    db.retract_node(gone, time::now()).unwrap();
    Fixture {
        kept,
        gone,
        between,
    }
}

fn ids_at(db: &AletheiaDB, t: Timestamp) -> BTreeSet<NodeId> {
    db.find_similar_as_of_in("embedding", &[1.0, 0.0], 100, t)
        .expect("as-of search")
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

fn ids_now(db: &AletheiaDB, property: &str, query: &[f32]) -> BTreeSet<NodeId> {
    db.search_vectors_in(property, query, 100)
        .expect("vector search")
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

/// The restored database has the same indexes as the source.
fn assert_indexes(db: &AletheiaDB, f: &Fixture) {
    let mut names: Vec<String> = db
        .list_vector_indexes()
        .into_iter()
        .map(|i| i.property_name)
        .collect();
    names.sort();
    assert_eq!(names, vec!["embedding", "title_vec"]);
    assert_eq!(db.list_temporal_vector_indexes(), vec!["embedding"]);

    // An enable with the same config is a no-op. A different config is an
    // error. Thus the restored config is equal to the source config.
    db.enable_temporal_vector_index("embedding", temporal())
        .expect("same temporal config");
    let other = TemporalVectorConfig {
        max_snapshots: 7,
        ..temporal()
    };
    assert!(db.enable_temporal_vector_index("embedding", other).is_err());

    // The current-state indexes hold the current vectors.
    assert_eq!(
        ids_now(db, "embedding", &[1.0, 0.0]),
        BTreeSet::from([f.kept])
    );
    assert_eq!(
        ids_now(db, "title_vec", &[0.0, 0.0, 1.0]),
        BTreeSet::from([f.kept])
    );

    // The temporal index is rebuilt from history.
    assert_eq!(ids_at(db, f.between), BTreeSet::from([f.kept, f.gone]));
}

#[test]
#[serial]
fn restore_enables_vector_and_temporal_indexes() {
    let dir = TempDir::new().unwrap();
    let albk = dir.path().join("src.albk");
    let f = {
        let db = AletheiaDB::new().unwrap();
        let f = populate(&db);
        db.backup(&albk).unwrap();
        f
    };

    let restored = AletheiaDB::restore(&albk).unwrap();
    assert_indexes(&restored, &f);
}

#[test]
#[serial]
fn restore_to_data_dir_keeps_indexes_after_reopen() {
    let src = TempDir::new().unwrap();
    let dst = TempDir::new().unwrap();
    let albk = src.path().join("src.albk");
    let f = {
        let db = AletheiaDB::open(src.path().join("db")).unwrap();
        let f = populate(&db);
        db.backup(&albk).unwrap();
        f
    };

    let data_dir = dst.path().join("restored");
    {
        let restored = AletheiaDB::restore_to_data_dir(&albk, &data_dir).unwrap();
        // The index files are on disk when the restore returns, so a crash
        // before the drop does not lose them.
        let meta = data_dir.join("indexes/indexes/vector/title_vec/meta.idx");
        assert!(meta.exists(), "{} is missing", meta.display());
        let sidecar = data_dir.join("indexes/temporal_vector_indexes.dat");
        assert!(sidecar.exists(), "{} is missing", sidecar.display());
        assert_indexes(&restored, &f);
    }
    let reopened = AletheiaDB::open(&data_dir).unwrap();
    assert_indexes(&reopened, &f);
}

/// A WAL-only source with a durable WAL that a test can archive.
fn wal_only_config(wal_dir: &Path) -> AletheiaDBConfig {
    AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(wal_dir.to_path_buf())
                .durability_mode(DurabilityMode::Synchronous)
                .build(),
        )
        .build()
}

fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        if entry.path().is_file() {
            std::fs::copy(entry.path(), dst.join(entry.file_name())).unwrap();
        }
    }
}

#[test]
#[serial]
fn pitr_enables_indexes_and_covers_replayed_writes() {
    let tmp = TempDir::new().unwrap();
    let wal = tmp.path().join("wal");
    let albk = tmp.path().join("base.albk");
    let archive = tmp.path().join("archive");

    let (f, late, last_commit) = {
        let db = AletheiaDB::with_unified_config(wal_only_config(&wal)).unwrap();
        let f = populate(&db);
        db.backup(&albk).unwrap();
        // A write after the backup. Only the WAL replay restores it.
        let late = db
            .create_node(
                "Doc",
                PropertyMapBuilder::new()
                    .insert_vector("embedding", &[0.8, 0.2])
                    .build(),
            )
            .unwrap();
        let last_commit = db
            .get_node(late)
            .unwrap()
            .metadata
            .commit_timestamp
            .unwrap();
        copy_dir(&wal, &archive);
        (f, late, last_commit)
    };

    let data_dir = tmp.path().join("restored");
    let check = |db: &AletheiaDB| {
        assert_eq!(
            ids_now(db, "embedding", &[1.0, 0.0]),
            BTreeSet::from([f.kept, late])
        );
        assert_eq!(db.list_temporal_vector_indexes(), vec!["embedding"]);
        assert_eq!(ids_at(db, f.between), BTreeSet::from([f.kept, f.gone]));
        assert_eq!(ids_at(db, time::now()), BTreeSet::from([f.kept, late]));
        assert!(db.is_vector_index_enabled_for("title_vec"));
    };
    {
        let restored = AletheiaDB::restore_to_data_dir_at(
            &albk,
            &archive,
            PitrTarget::AsOf(last_commit),
            &data_dir,
        )
        .unwrap();
        check(&restored);
    }
    let reopened = AletheiaDB::open(&data_dir).unwrap();
    check(&reopened);
}

/// A custom metric (a closure) cannot be stored. Backup and restore do not
/// fail. The restored database does not have that index.
#[test]
#[serial]
fn custom_metric_index_is_skipped() {
    let dir = TempDir::new().unwrap();
    let albk = dir.path().join("src.albk");
    {
        let db = AletheiaDB::new().unwrap();
        db.enable_vector_index("embedding", hnsw()).unwrap();
        let mut custom = HnswConfig::new(2, DistanceMetric::Euclidean);
        custom.custom_metric = Some(CustomMetric {
            name: "zero".to_string(),
            distance_fn: std::sync::Arc::new(|_, _| 0.0),
        });
        db.enable_vector_index("custom_vec", custom).unwrap();
        db.backup(&albk).unwrap();
    }

    let restored = AletheiaDB::restore(&albk).unwrap();
    assert!(restored.is_vector_index_enabled_for("embedding"));
    assert!(!restored.is_vector_index_enabled_for("custom_vec"));
}

/// A durable tenant restore drops the restored database and opens it again.
/// The indexes must survive that.
#[test]
#[serial]
fn durable_restore_tenant_keeps_indexes() {
    use aletheiadb::core::tenant::TenantQuota;
    use aletheiadb::tenant::TenantManager;

    let dir = TempDir::new().unwrap();
    let albk = dir.path().join("src.albk");
    let f = {
        let db = AletheiaDB::new().unwrap();
        let f = populate(&db);
        db.backup(&albk).unwrap();
        f
    };

    let mgr = TenantManager::open(dir.path().join("root")).unwrap();
    let tenant = mgr
        .restore_tenant("acme", &albk, TenantQuota::unlimited())
        .unwrap();
    assert_indexes(tenant.db(), &f);
}

#[test]
#[serial]
fn bootstrap_replica_enables_indexes_and_applies_new_writes() {
    use aletheiadb::{InProcessSource, ReplicationOptions};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let primary_dir = TempDir::new().unwrap();
    let primary = Arc::new(
        AletheiaDB::with_unified_config(wal_only_config(&primary_dir.path().join("wal"))).unwrap(),
    );
    let f = populate(&primary);

    let replica_dir = TempDir::new().unwrap();
    let opts = ReplicationOptions {
        poll_interval: Duration::from_millis(15),
        batch_max_entries: 500,
        persist_every: Some(Duration::from_millis(100)),
        persist_every_entries: 5,
    };
    let source = Box::new(InProcessSource::new(Arc::clone(&primary)));
    let replica = AletheiaDB::bootstrap_replica(source, replica_dir.path(), opts).unwrap();
    assert_indexes(&replica, &f);

    // A write after the bootstrap reaches the replica index.
    let late = primary
        .create_node(
            "Doc",
            PropertyMapBuilder::new()
                .insert_vector("embedding", &[0.7, 0.3])
                .build(),
        )
        .unwrap();
    let start = Instant::now();
    while !ids_now(&replica, "embedding", &[1.0, 0.0]).contains(&late) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "late write missing"
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// An ephemeral tenant restore uses `AletheiaDB::restore`.
#[test]
#[serial]
fn ephemeral_restore_tenant_keeps_indexes() {
    use aletheiadb::core::tenant::TenantQuota;
    use aletheiadb::tenant::TenantManager;

    let dir = TempDir::new().unwrap();
    let albk = dir.path().join("src.albk");
    let f = {
        let db = AletheiaDB::new().unwrap();
        let f = populate(&db);
        db.backup(&albk).unwrap();
        f
    };
    let mgr = TenantManager::new_ephemeral();
    let tenant = mgr
        .restore_tenant("acme", &albk, TenantQuota::unlimited())
        .unwrap();
    assert_indexes(tenant.db(), &f);
}

/// A database with no vector index restores with no vector index.
#[test]
#[serial]
fn empty_database_round_trip_has_no_vector_index() {
    let dir = TempDir::new().unwrap();
    let albk = dir.path().join("src.albk");
    {
        let db = AletheiaDB::new().unwrap();
        db.create_node("Doc", PropertyMapBuilder::new().insert("x", 1i64).build())
            .unwrap();
        db.backup(&albk).unwrap();
    }
    let check = |db: &AletheiaDB| {
        assert!(db.list_vector_indexes().is_empty());
        assert!(db.list_temporal_vector_indexes().is_empty());
        assert_eq!(db.node_count(), 1);
    };
    check(&AletheiaDB::restore(&albk).unwrap());
    let data_dir = dir.path().join("restored");
    check(&AletheiaDB::restore_to_data_dir(&albk, &data_dir).unwrap());
    check(&AletheiaDB::open(&data_dir).unwrap());
}

/// A temporal index on a property whose current-state index has a custom
/// metric is not recorded. The restore must not make a different index.
#[test]
#[serial]
fn temporal_index_over_custom_metric_is_skipped() {
    let dir = TempDir::new().unwrap();
    let albk = dir.path().join("src.albk");
    {
        let db = AletheiaDB::new().unwrap();
        let mut custom = HnswConfig::new(2, DistanceMetric::Euclidean);
        custom.custom_metric = Some(CustomMetric {
            name: "zero".to_string(),
            distance_fn: std::sync::Arc::new(|_, _| 0.0),
        });
        db.enable_vector_index("embedding", custom).unwrap();
        db.enable_temporal_vector_index("embedding", temporal())
            .unwrap();
        db.backup(&albk).unwrap();
    }
    let restored = AletheiaDB::restore(&albk).unwrap();
    assert!(!restored.is_vector_index_enabled_for("embedding"));
    assert!(restored.list_temporal_vector_indexes().is_empty());
}
