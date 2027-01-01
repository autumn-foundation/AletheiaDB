use std::cell::Cell;

use super::*;
use crate::PropertyMapBuilder;
use crate::api::transaction::WriteOps;
use crate::config::durable_config_for_data_dir;
use crate::core::id::NodeId;

const SECOND: i64 = 1_000_000;

fn at(micros: i64) -> Timestamp {
    Timestamp::from(micros)
}

/// A database with a cold tier, no background worker, and small batches.
fn database(dir: &tempfile::TempDir) -> AletheiaDB {
    let mut config = durable_config_for_data_dir(dir.path());
    config.historical.enable_cold_storage_in(dir.path());
    config.historical.auto_flush = false;
    config.historical.flush_batch_size = 10;
    AletheiaDB::with_unified_config(config).unwrap()
}

/// A node with `count` versions, one of them current. Each update corrects the
/// value from its start, so it leaves no slice of the old value.
fn node_with_versions(db: &AletheiaDB, count: i64) -> NodeId {
    let rev = |rev: i64| PropertyMapBuilder::new().insert("rev", rev).build();
    let start = Some(at(SECOND));
    let node = db
        .write(|tx| tx.create_node_with_valid_time("File", rev(1), start))
        .unwrap();
    for number in 2..=count {
        db.write(|tx| tx.update_node_with_valid_time(node, rev(number), start))
            .unwrap();
    }
    node
}

fn flusher(db: &AletheiaDB) -> &HistoryFlusher {
    &db.history_flush.as_ref().unwrap().flusher
}

fn versions_in_memory(db: &AletheiaDB) -> usize {
    db.historical.read().hot_version_count()
}

#[test]
fn an_age_is_taken_from_now_and_stops_at_zero() {
    assert_eq!(before(at(5 * SECOND), Duration::ZERO), at(5 * SECOND));
    assert_eq!(
        before(at(5 * SECOND), Duration::from_secs(2)),
        at(3 * SECOND)
    );
    assert_eq!(before(at(5 * SECOND), Duration::from_secs(9)), at(0));
    assert_eq!(before(at(5 * SECOND), Duration::MAX), at(0));
}

#[test]
fn no_options_select_everything() {
    assert_eq!(HistoryFlushOptions::new().rules(at(0)), FlushRules::ALL);
}

#[test]
fn a_version_must_pass_every_option_that_is_set() {
    let options = HistoryFlushOptions::new()
        .older_than(Duration::from_secs(2))
        .keep_per_entity(4);
    assert_eq!(
        options.rules(at(5 * SECOND)),
        FlushRules {
            recorded_until: Some(at(3 * SECOND)),
            max_per_entity: Some(4),
            max_bytes: None,
            require_both: true,
        }
    );
    let only_age = HistoryFlushOptions::new().older_than(Duration::from_secs(2));
    assert_eq!(only_age.rules(at(5 * SECOND)).max_per_entity, None);
    // The current version always stays, so "keep none" means "keep one".
    let keep_none = HistoryFlushOptions::new().keep_per_entity(0);
    assert_eq!(keep_none.rules(at(0)).max_per_entity, Some(1));
    assert_eq!(keep_none.rules(at(0)).recorded_until, None);
}

#[test]
fn one_automatic_rule_is_enough_to_move_a_version() {
    let config = HistoricalConfig {
        migration_age_threshold: Duration::from_secs(2),
        max_hot_versions: 7,
        max_hot_history_bytes: Some(99),
        ..HistoricalConfig::default()
    };
    assert_eq!(
        automatic_rules(&config, at(5 * SECOND)),
        FlushRules {
            recorded_until: Some(at(3 * SECOND)),
            max_per_entity: Some(7),
            max_bytes: Some(99),
            require_both: false,
        }
    );
}

#[test]
fn a_report_adds_nodes_and_edges() {
    let report = HistoryFlushReport {
        node_versions_moved: 3,
        edge_versions_moved: 4,
        ..HistoryFlushReport::default()
    };
    assert_eq!(report.versions_moved(), 7);
}

#[test]
fn the_totals_add_up() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(&dir);
    node_with_versions(&db, 35);
    let first = db.flush_history().unwrap();
    node_with_versions(&db, 6);
    let second = db.flush_history().unwrap();
    assert_eq!((first.versions_moved(), second.versions_moved()), (34, 5));
    assert_eq!(second.versions_in_memory, 2);
    assert!(first.bytes_moved > second.bytes_moved && second.bytes_moved > 0);

    let stats = db.history_flush_stats().unwrap();
    assert_eq!(
        stats,
        HistoryFlushStats {
            automatic: false,
            flushes: 2,
            versions_moved: 39,
            bytes_moved: first.bytes_moved + second.bytes_moved,
            failures: 0,
            last_error: None,
        }
    );
}

#[test]
fn a_stop_ends_the_flush_after_the_running_batch() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(&dir);
    let node = node_with_versions(&db, 41);
    let asked = Cell::new(0);
    let stop = || {
        asked.set(asked.get() + 1);
        asked.get() > 2
    };
    let report = flusher(&db).run(&FlushRules::ALL, stop).unwrap();
    assert_eq!(report.versions_moved(), 20);
    assert_eq!(versions_in_memory(&db), 21);
    assert_eq!(db.get_node_history(node).unwrap().versions.len(), 41);
}

#[test]
fn a_commit_that_is_still_running_holds_the_flush() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = database(&dir);
    node_with_versions(&db, 5);
    let flush = db.history_flush.as_mut().unwrap();
    Arc::get_mut(&mut flush.flusher).unwrap().settle_timeout = Duration::from_millis(20);

    let running = db.in_flight.register(1);
    let error = db.flush_history().unwrap_err();
    assert!(error.to_string().contains("did not end in time"), "{error}");
    assert_eq!(versions_in_memory(&db), 5);
    let stats = db.history_flush_stats().unwrap();
    assert_eq!((stats.flushes, stats.failures), (0, 1));
    assert_eq!(stats.last_error, Some(error.to_string()));

    // A commit that starts after the flush does not hold it.
    drop(running);
    let _later = db.in_flight.register(db.wal.current_lsn().0 + 100);
    assert_eq!(db.flush_history().unwrap().versions_moved(), 4);
    let stats = db.history_flush_stats().unwrap();
    assert_eq!((stats.flushes, stats.failures), (1, 1));
    assert_eq!(stats.last_error, None);
}

#[test]
fn a_flush_is_refused_after_a_commit_failed_half_way() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(&dir);
    node_with_versions(&db, 5);
    db.in_flight.mark_diverged(3);
    let error = db.flush_history().unwrap_err();
    assert!(matches!(error, Error::FailedPrecondition(_)), "{error}");
    assert_eq!(versions_in_memory(&db), 5);
    assert_eq!(db.history_flush_stats().unwrap().failures, 1);
}

#[test]
fn a_key_change_holds_a_flush() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(&dir);
    node_with_versions(&db, 5);
    let pause = db.pause_history_flush();
    assert!(pause.is_some());
    std::thread::scope(|scope| {
        let flush = scope.spawn(|| db.flush_history().unwrap());
        std::thread::sleep(Duration::from_millis(50));
        assert!(!flush.is_finished());
        assert_eq!(versions_in_memory(&db), 5);
        drop(pause);
        assert_eq!(flush.join().unwrap().versions_moved(), 4);
    });
}

#[test]
fn a_database_without_a_cold_tier_has_no_flusher() {
    let db = AletheiaDB::new().unwrap();
    assert!(db.history_flush.is_none());
    assert!(db.history_flush_stats().is_none());
    assert!(db.pause_history_flush().is_none());
    let error = db.flush_history().unwrap_err();
    assert!(matches!(error, Error::FailedPrecondition(_)), "{error}");
}

#[test]
fn a_report_adds_the_edges_of_every_batch() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(&dir);
    let node = node_with_versions(&db, 1);
    let rev = |rev: i64| PropertyMapBuilder::new().insert("rev", rev).build();
    let start = Some(at(SECOND));
    let edge = db
        .create_edge_with_valid_time(node, node, "CALLS", rev(0), start)
        .unwrap();
    for number in 1..26 {
        db.update_edge_with_valid_time(edge, rev(number), start)
            .unwrap();
    }
    let report = db.flush_history().unwrap();
    assert_eq!(report.node_versions_moved, 0);
    assert_eq!(report.edge_versions_moved, 25);
}

#[test]
fn the_worker_uses_the_settings_and_stops() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = durable_config_for_data_dir(dir.path());
    config.historical.enable_cold_storage_in(dir.path());
    config.historical.flush_interval = Duration::from_millis(5);
    config.historical.max_hot_versions = 3;
    let db = AletheiaDB::with_unified_config(config).unwrap();
    assert!(db.history_flush_stats().unwrap().automatic);
    node_with_versions(&db, 9);
    let deadline = Instant::now() + Duration::from_secs(30);
    while versions_in_memory(&db) > 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(versions_in_memory(&db), 3);

    db.history_flush.as_ref().unwrap().stop_worker();
    assert!(!db.history_flush_stats().unwrap().automatic);
    node_with_versions(&db, 9);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(versions_in_memory(&db), 12);
}

/// A small change to a long vector is stored as the difference to the version
/// before it. Its files need the whole vector, also when that version is on disk.
#[test]
fn an_index_save_after_a_flush_reads_the_versions_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(&dir);
    let mut vector = vec![0.5f32; 128];
    let props = |v: &[f32]| {
        PropertyMapBuilder::new()
            .insert_vector("embedding", v)
            .build()
    };
    let (node, edge) = db
        .write(|tx| {
            let node = tx.create_node("Doc", props(&vector))?;
            let edge = tx.create_edge(node, node, "SELF", props(&vector))?;
            Ok::<_, crate::Error>((node, edge))
        })
        .unwrap();
    for change in [0.25, 0.75] {
        vector[3] = change;
        db.write(|tx| {
            tx.update_node(node, props(&vector))?;
            tx.update_edge(edge, props(&vector))
        })
        .unwrap();
    }
    db.flush_history().unwrap();
    db.persist_indexes().unwrap();
    drop(db);

    let db = database(&dir);
    let historical = db.historical.read();
    let head = historical.get_current_node_version(node).unwrap();
    let node_props = historical.reconstruct_node_properties(head).unwrap();
    let head = historical.get_current_edge_version(edge).unwrap();
    let edge_props = historical.reconstruct_edge_properties(head).unwrap();
    for props in [node_props, edge_props] {
        let saved = props.get("embedding").and_then(|v| v.as_vector());
        assert_eq!(saved, Some(vector.as_slice()));
    }
}

/// See [`an_index_save_after_a_flush_reads_the_versions_on_disk`].
#[test]
fn a_backup_has_the_whole_vector_of_each_version() {
    for flush in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = database(&dir);
        let props = |x: f32| {
            let mut vector = vec![0.5f32; 128];
            vector[3] = x;
            PropertyMapBuilder::new()
                .insert_vector("embedding", &vector)
                .build()
        };
        let node = db.create_node("Doc", props(0.0)).unwrap();
        let edge = db.create_edge(node, node, "SELF", props(0.0)).unwrap();
        for change in [0.25, 0.75] {
            db.write(|tx| {
                tx.update_node(node, props(change))?;
                tx.update_edge(edge, props(change))
            })
            .unwrap();
        }
        if flush {
            db.flush_history().unwrap();
        }
        let file = dir.path().join("copy.albk");
        db.backup(&file).unwrap();

        let copy = AletheiaDB::restore(&file).unwrap();
        let history = |db: &AletheiaDB| -> Vec<_> {
            let nodes = db.get_node_history(node).unwrap().versions;
            let edges = db.get_edge_history(edge).unwrap().versions;
            let nodes = nodes.into_iter().map(|v| v.properties);
            nodes
                .chain(edges.into_iter().map(|v| v.properties))
                .collect()
        };
        assert_eq!(history(&copy), history(&db));
    }
}

#[test]
fn history_in_a_redb_file_moves_to_sorted_files_at_the_open() {
    use crate::storage::cold_store::open::sorted_dir;
    use crate::storage::redb_cold_storage::RedbColdStorage;

    let dir = tempfile::tempdir().unwrap();
    let (node, before) = {
        let db = database(&dir);
        let node = node_with_versions(&db, 40);
        db.flush_history().unwrap();
        db.persist_indexes().unwrap();
        (node, db.get_node_history(node).unwrap())
    };

    // Put the history back into a redb file, as a build before ADR-0094 has it.
    let path = durable_config_with_cold_path(&dir);
    {
        let sorted = crate::storage::cold_store::open::open_cold_store(&path, None, false).unwrap();
        std::fs::remove_file(&path).unwrap();
        let redb = RedbColdStorage::with_default_config(&path).unwrap();
        let copy = sorted.visit_node_versions(&mut |version| redb.store_node_version(&version));
        copy.unwrap();
        assert_eq!(redb.stats().node_versions_stored, 39);
    }
    std::fs::remove_dir_all(sorted_dir(&path)).unwrap();

    for _ in 0..2 {
        let db = database(&dir);
        assert!(sorted_dir(&path).is_dir());
        assert_eq!(versions_in_memory(&db), 1);
        let after = db.get_node_history(node).unwrap();
        assert_eq!(format!("{after:?}"), format!("{before:?}"));
    }
}

fn durable_config_with_cold_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let mut config = durable_config_for_data_dir(dir.path());
    config.historical.enable_cold_storage_in(dir.path());
    config.historical.cold_storage_path.unwrap()
}

#[test]
fn a_long_flush_leaves_few_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(&dir);
    node_with_versions(&db, 400);
    // 40 batches, and each one is a file.
    db.flush_history().unwrap();
    let sorted = crate::storage::cold_store::open::sorted_dir(&durable_config_with_cold_path(&dir));
    let files = std::fs::read_dir(sorted).unwrap().count();
    assert!(files < 15, "{files} files");
}
