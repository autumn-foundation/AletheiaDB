//! Old history moves from memory to disk, and no read can tell (ADR-0089).
//!
//! The main test runs the same writes on two databases. One has cold storage,
//! and is flushed, saved, closed and crashed at random. Both must then give the
//! same answers.

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::core::id::{EdgeId, NodeId};
use aletheiadb::core::temporal::{TIMESTAMP_MAX, TimeRange};
use aletheiadb::encryption::{EncryptionConfig, KeyProviderConfig};
use aletheiadb::{
    AletheiaDB, AletheiaDBConfig, ChangeFeedQuery, Error, HistoryFlushOptions, PropertyMap,
    PropertyMapBuilder, Timestamp, WriteOps, time,
};
use aletheiadb::{InProcessSource, ReplicationOptions};
use proptest::prelude::*;
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const DAY: i64 = 86_400_000_000;

/// A valid time: day `day` of the test calendar.
fn day(day: i64) -> Timestamp {
    Timestamp::from(1_700_000_000_000_000 + day * DAY)
}

/// A durable configuration with cold storage and no background worker.
fn cold_config(dir: &Path) -> AletheiaDBConfig {
    let mut config = durable_config_for_data_dir(dir);
    config.historical.enable_cold_storage_in(dir);
    config.historical.auto_flush = false;
    config
}

fn open(config: AletheiaDBConfig) -> AletheiaDB {
    AletheiaDB::with_unified_config(config).unwrap()
}

fn rev(rev: i64) -> PropertyMap {
    PropertyMapBuilder::new()
        .insert("rev", rev)
        .insert("text", format!("text {rev}"))
        .build()
}

fn versions_in_memory(db: &AletheiaDB) -> usize {
    let stats = db.stats().historical;
    stats.total_node_versions + stats.total_edge_versions
}

fn versions_on_disk(db: &AletheiaDB) -> u64 {
    let details = db.stats().cold_storage.details.unwrap();
    details.node_versions_stored + details.edge_versions_stored
}

// --- What a database answers ------------------------------------------------

/// One database, and the time after each write.
struct Recorded {
    db: Option<AletheiaDB>,
    dir: TempDir,
    cold: bool,
    /// `PersistenceConfig::incremental_saves` for the next open.
    incremental: bool,
    marks: Vec<Timestamp>,
}

impl Recorded {
    fn new(cold: bool, incremental: bool) -> Self {
        let mut recorded = Self {
            db: None,
            dir: tempfile::tempdir().unwrap(),
            cold,
            incremental,
            marks: vec![],
        };
        recorded.reopen();
        recorded
    }

    fn reopen(&mut self) {
        self.db = None;
        let mut config = if self.cold {
            cold_config(self.dir.path())
        } else {
            durable_config_for_data_dir(self.dir.path())
        };
        config.persistence.incremental_saves = self.incremental;
        self.db = Some(open(config));
    }

    fn crash(&mut self) {
        self.db.take().unwrap().simulate_crash();
        self.reopen();
    }

    fn db(&self) -> &AletheiaDB {
        self.db.as_ref().unwrap()
    }

    fn write<T>(&mut self, op: impl FnOnce(&AletheiaDB) -> Result<T, Error>) -> Option<T> {
        let result = op(self.db()).ok();
        let mark = time::now();
        self.marks.push(mark);
        while time::now() <= mark {
            std::hint::spin_loop();
        }
        result
    }

    /// `t` as the number of the write that made it, which is the same in two
    /// databases with the same writes.
    fn write_number(&self, t: Timestamp) -> String {
        if t == TIMESTAMP_MAX {
            return "open".into();
        }
        self.marks
            .iter()
            .filter(|mark| **mark < t)
            .count()
            .to_string()
    }

    fn recorded(&self, range: TimeRange) -> String {
        let (start, end) = (range.start(), range.end());
        format!("{}..{}", self.write_number(start), self.write_number(end))
    }

    /// Every answer about the entities, one line each.
    fn answers(&self, nodes: &[NodeId], edges: &[EdgeId]) -> Vec<String> {
        let db = self.db();
        let mut lines = vec![];
        let mut say = |what: &str, answer: &dyn Debug| lines.push(format!("{what}: {answer:?}"));
        let text = |id: aletheiadb::InternedString| {
            aletheiadb::GLOBAL_INTERNER
                .resolve_with(id, str::to_string)
                .unwrap()
        };
        let content = |label: String, properties: &PropertyMap| {
            let mut properties: Vec<_> = properties
                .iter()
                .map(|(k, v)| format!("{}={v:?}", text(*k)))
                .collect();
            properties.sort();
            format!("{label} {properties:?}")
        };
        let histories = nodes
            .iter()
            .map(|id| (format!("node {id}"), db.get_node_history(*id)))
            .chain(
                edges
                    .iter()
                    .map(|id| (format!("edge {id}"), db.get_edge_history(*id))),
            );
        for (name, history) in histories {
            let Ok(history) = history else {
                say(&name, &"no history");
                continue;
            };
            for v in history.versions {
                let temporal = v.temporal;
                say(
                    &name,
                    &(
                        v.version_number,
                        temporal.valid_time(),
                        self.recorded(temporal.transaction_time()),
                        content(v.label, &v.properties),
                    ),
                );
            }
        }
        for (write, tx) in self.marks.iter().enumerate() {
            for d in [0, 3, 6, 12] {
                let at = format!("write {write} day {d}");
                let valid = day(d);
                for id in nodes {
                    let node = db.get_node_at_time(*id, valid, *tx).ok();
                    say(
                        &format!("{at} node {id}"),
                        &node.map(|n| content(text(n.label), &n.properties)),
                    );
                    let mut out = db.get_outgoing_edges_at_time(*id, valid, *tx);
                    out.sort();
                    let mut into = db.get_incoming_edges_at_time(*id, valid, *tx);
                    into.sort();
                    say(&format!("{at} edges of {id}"), &(out, into));
                }
                for id in edges {
                    let edge = db.get_edge_at_time(*id, valid, *tx).ok();
                    say(
                        &format!("{at} edge {id}"),
                        &edge.map(|e| (content(text(e.label), &e.properties), e.source, e.target)),
                    );
                }
                let mut found: Vec<_> = db
                    .find_nodes_at_time("File", valid, *tx)
                    .unwrap()
                    .nodes
                    .iter()
                    .map(|n| n.id)
                    .collect();
                found.sort();
                say(&format!("{at} files"), &found);
            }
        }
        let mut query = ChangeFeedQuery::new(Timestamp::from(0), TIMESTAMP_MAX, 7);
        loop {
            let page = db.list_changes(&query).unwrap();
            for change in page.changes {
                say(
                    "change",
                    &(
                        change.entity_id,
                        change.kind,
                        change.change_type,
                        change.valid_time_range,
                        self.recorded(change.transaction_time_range),
                    ),
                );
            }
            query.cursor = page.next_cursor;
            if query.cursor.is_none() {
                break;
            }
        }
        for id in nodes {
            let now = db.get_node(*id).ok();
            say(
                &format!("now node {id}"),
                &now.map(|n| content(text(n.label), &n.properties)),
            );
        }
        for id in edges {
            let now = db.get_edge(*id).ok();
            say(
                &format!("now edge {id}"),
                &now.map(|e| content(text(e.label), &e.properties)),
            );
        }
        lines
    }
}

#[derive(Debug, Clone)]
enum Op {
    CreateNode {
        valid: i64,
    },
    CreateEdge {
        from: usize,
        to: usize,
        valid: i64,
    },
    UpdateNode {
        node: usize,
        valid: i64,
    },
    UpdateEdge {
        edge: usize,
        valid: i64,
    },
    UpdateTwice {
        node: usize,
        first: i64,
        second: i64,
    },
    DeleteNode {
        node: usize,
        valid: i64,
    },
    DeleteEdge {
        edge: usize,
        valid: i64,
    },
    RetractNode {
        node: usize,
        valid: i64,
    },
    RetractEdge {
        edge: usize,
        valid: i64,
    },
    // For the database with cold storage only:
    Flush {
        keep: usize,
    },
    Persist,
    Reopen,
    Crash,
    /// Turns incremental saves on or off from the next open, for the second
    /// database only.
    SwitchSaves,
}

fn op() -> impl Strategy<Value = Op> {
    let (n, d) = (0..4usize, 0..12i64);
    prop_oneof![
        2 => d.clone().prop_map(|valid| Op::CreateNode { valid }),
        2 => (n.clone(), n.clone(), d.clone())
            .prop_map(|(from, to, valid)| Op::CreateEdge { from, to, valid }),
        8 => (n.clone(), d.clone()).prop_map(|(node, valid)| Op::UpdateNode { node, valid }),
        4 => (n.clone(), d.clone()).prop_map(|(edge, valid)| Op::UpdateEdge { edge, valid }),
        2 => (n.clone(), d.clone(), d.clone())
            .prop_map(|(node, first, second)| Op::UpdateTwice { node, first, second }),
        1 => (n.clone(), d.clone()).prop_map(|(node, valid)| Op::DeleteNode { node, valid }),
        1 => (n.clone(), d.clone()).prop_map(|(edge, valid)| Op::DeleteEdge { edge, valid }),
        1 => (n.clone(), d.clone()).prop_map(|(node, valid)| Op::RetractNode { node, valid }),
        1 => (n, d).prop_map(|(edge, valid)| Op::RetractEdge { edge, valid }),
        4 => (0..3usize).prop_map(|keep| Op::Flush { keep }),
        2 => Just(Op::Persist),
        1 => Just(Op::Reopen),
        2 => Just(Op::Crash),
    ]
}

fn pick<T: Copy>(from: &[T], index: usize) -> Option<T> {
    (!from.is_empty()).then(|| from[index % from.len()])
}

/// Like [`op`], for a database that also changes how it saves.
fn op_or_switch() -> impl Strategy<Value = Op> {
    prop_oneof![12 => op(), 1 => Just(Op::SwitchSaves)]
}

fn run(ops: &[Op]) {
    run_against(ops, Recorded::new(true, false));
}

/// Compare `cold` with a database that has no cold storage and full saves.
fn run_against(ops: &[Op], mut cold: Recorded) {
    let mut hot = Recorded::new(false, false);
    let (mut nodes, mut edges) = (vec![], vec![]);
    for (i, op) in ops.iter().enumerate() {
        let revision = rev(i as i64);
        // Runs one write on both databases.
        macro_rules! both {
            ($write:expr) => {{
                let write = $write;
                let (a, b) = (hot.write(&write), cold.write(&write));
                assert_eq!(a, b, "write {i} {op:?} in {ops:?}");
                a
            }};
        }
        match *op {
            Op::CreateNode { valid } => {
                let write = |db: &AletheiaDB| {
                    db.create_node_with_valid_time("File", revision.clone(), Some(day(valid)))
                };
                nodes.extend(both!(write));
            }
            Op::CreateEdge { from, to, valid } => {
                let (Some(from), Some(to)) = (pick(&nodes, from), pick(&nodes, to)) else {
                    continue;
                };
                let write = |db: &AletheiaDB| {
                    let valid = Some(day(valid));
                    db.create_edge_with_valid_time(from, to, "CALLS", revision.clone(), valid)
                };
                edges.extend(both!(write));
            }
            Op::UpdateNode { node, valid } => {
                let Some(node) = pick(&nodes, node) else {
                    continue;
                };
                both!(|db: &AletheiaDB| db.update_node_with_valid_time(
                    node,
                    revision.clone(),
                    Some(day(valid))
                ));
            }
            Op::UpdateEdge { edge, valid } => {
                let Some(edge) = pick(&edges, edge) else {
                    continue;
                };
                both!(|db: &AletheiaDB| db.update_edge_with_valid_time(
                    edge,
                    revision.clone(),
                    Some(day(valid))
                ));
            }
            Op::UpdateTwice {
                node,
                first,
                second,
            } => {
                let Some(node) = pick(&nodes, node) else {
                    continue;
                };
                both!(|db: &AletheiaDB| db.write(|tx| {
                    tx.update_node_with_valid_time(node, rev(-1), Some(day(first)))?;
                    tx.update_node_with_valid_time(node, revision.clone(), Some(day(second)))
                }));
            }
            Op::DeleteNode { node, valid } => {
                let Some(node) = pick(&nodes, node) else {
                    continue;
                };
                both!(|db: &AletheiaDB| db.delete_node_with_valid_time(node, Some(day(valid))));
            }
            Op::DeleteEdge { edge, valid } => {
                let Some(edge) = pick(&edges, edge) else {
                    continue;
                };
                both!(|db: &AletheiaDB| db.delete_edge_with_valid_time(edge, Some(day(valid))));
            }
            Op::RetractNode { node, valid } => {
                let Some(node) = pick(&nodes, node) else {
                    continue;
                };
                both!(|db: &AletheiaDB| db.retract_node(node, day(valid)).map(|_| ()));
            }
            Op::RetractEdge { edge, valid } => {
                let Some(edge) = pick(&edges, edge) else {
                    continue;
                };
                both!(|db: &AletheiaDB| db.retract_edge(edge, day(valid)).map(|_| ()));
            }
            Op::Flush { keep } => {
                if cold.cold {
                    let options = HistoryFlushOptions::new().keep_per_entity(keep);
                    cold.db().flush_history_with(&options).unwrap();
                }
            }
            // On both, because a restart gives back the ids of refused writes.
            Op::Persist => [&hot, &cold]
                .iter()
                .for_each(|r| r.db().persist_indexes().unwrap()),
            Op::Reopen => {
                hot.reopen();
                cold.reopen();
            }
            Op::Crash => {
                hot.crash();
                cold.crash();
            }
            Op::SwitchSaves => cold.incremental = !cold.incremental,
        }
    }
    let expected = hot.answers(&nodes, &edges);
    let compare = |cold: &Recorded, when: &str| {
        let answers = cold.answers(&nodes, &edges);
        for (expected, answer) in expected.iter().zip(&answers) {
            assert_eq!(expected, answer, "{when}, after {ops:?}");
        }
        assert_eq!(expected.len(), answers.len(), "{when}, after {ops:?}");
    };
    compare(&cold, "as it is");
    let flush = |cold: &Recorded| {
        if cold.cold {
            cold.db().flush_history().unwrap();
        }
    };
    flush(&cold);
    compare(&cold, "after a flush");
    cold.crash();
    compare(&cold, "after a flush and a crash");
    flush(&cold);
    cold.reopen();
    compare(&cold, "after a flush and a reopen");
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 48,
        max_shrink_iters: 200,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_flush_changes_no_answer(ops in prop::collection::vec(op(), 5..30)) {
        run(&ops);
    }

    #[test]
    fn incremental_saves_change_no_answer(
        ops in prop::collection::vec(op_or_switch(), 5..40),
        cold: bool,
        incremental: bool,
    ) {
        run_against(&ops, Recorded::new(cold, incremental));
    }
}

#[test]
fn a_backfilled_slice_stays_in_the_change_feed() {
    use Op::*;
    run(&[
        CreateNode { valid: 0 },
        UpdateNode { node: 0, valid: 0 },
        CreateEdge {
            from: 0,
            to: 0,
            valid: 0,
        },
        UpdateNode { node: 0, valid: 1 },
        UpdateEdge { edge: 0, valid: 7 },
        UpdateEdge { edge: 0, valid: 0 },
    ]);
}

#[test]
fn a_flush_between_versions_of_one_transaction_keeps_the_newest() {
    use Op::*;
    run(&[
        CreateNode { valid: 0 },
        UpdateTwice {
            node: 0,
            first: 8,
            second: 8,
        },
        Flush { keep: 2 },
        Persist,
        Crash,
        UpdateNode { node: 0, valid: 9 },
        Reopen,
    ]);
}

#[test]
fn a_write_after_a_restart_gets_an_id_that_the_cold_tier_does_not_have() {
    use Op::*;
    run(&[
        CreateNode { valid: 0 },
        UpdateTwice {
            node: 0,
            first: 1,
            second: 2,
        },
        Flush { keep: 0 },
        Persist,
        Reopen,
        UpdateNode { node: 0, valid: 3 },
    ]);
}

// --- The manual flush -------------------------------------------------------

/// A node with `count` versions.
fn node_with_versions(db: &AletheiaDB, count: i64) -> NodeId {
    let node = db.create_node("File", rev(1)).unwrap();
    for i in 2..=count {
        db.write(|tx| tx.update_node(node, rev(i))).unwrap();
    }
    node
}

/// The `rev` of each version that an update or a create made, oldest first.
fn revs(db: &AletheiaDB, node: NodeId) -> Vec<i64> {
    let history = db.get_node_history(node).unwrap();
    let revs = history.versions.iter();
    revs.filter(|v| !v.version_id.is_structural())
        .map(|v| v.properties.get("rev").and_then(|r| r.as_int()).unwrap())
        .collect()
}

#[test]
fn a_flush_needs_cold_storage() {
    let db = AletheiaDB::new().unwrap();
    let error = db.flush_history().unwrap_err();
    assert!(matches!(error, Error::FailedPrecondition(_)), "{error}");
    assert!(error.to_string().contains("enable_cold_storage"), "{error}");
    assert_eq!(db.history_flush_stats(), None);
}

#[test]
fn a_flush_reports_what_it_moved_and_keeps_the_current_version() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(cold_config(dir.path()));
    let node = node_with_versions(&db, 50);
    let total = versions_in_memory(&db);

    let report = db.flush_history().unwrap();
    assert_eq!(report.node_versions_moved, total - 1);
    assert_eq!(report.edge_versions_moved, 0);
    assert_eq!(report.versions_moved(), total - 1);
    assert_eq!(report.versions_in_memory, 1);
    assert!(report.bytes_moved > 0);
    assert_eq!(versions_in_memory(&db), 1);
    assert_eq!(versions_on_disk(&db), total as u64 - 1);
    assert_eq!(revs(&db, node), (1..=50).collect::<Vec<_>>());

    let again = db.flush_history().unwrap();
    assert_eq!(again.versions_moved(), 0);
    let stats = db.history_flush_stats().unwrap();
    assert_eq!((stats.flushes, stats.failures), (2, 0));
    assert_eq!(stats.versions_moved, total as u64 - 1);
    assert_eq!(stats.bytes_moved, report.bytes_moved);
    assert!(!stats.automatic && stats.last_error.is_none());
}

#[test]
fn the_options_limit_a_flush() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(cold_config(dir.path()));
    let node = node_with_versions(&db, 10);
    let total = versions_in_memory(&db);

    let hour = HistoryFlushOptions::new().older_than(Duration::from_secs(3600));
    assert_eq!(db.flush_history_with(&hour).unwrap().versions_moved(), 0);
    // Both limits must select a version.
    let both = hour.keep_per_entity(1);
    assert_eq!(db.flush_history_with(&both).unwrap().versions_moved(), 0);
    let keep = HistoryFlushOptions::new().keep_per_entity(4);
    let report = db.flush_history_with(&keep).unwrap();
    assert_eq!(report.versions_moved(), total - 4);
    let now = HistoryFlushOptions::new().older_than(Duration::ZERO);
    assert_eq!(db.flush_history_with(&now).unwrap().versions_moved(), 3);
    assert_eq!(revs(&db, node), (1..=10).collect::<Vec<_>>());
}

#[test]
fn a_reopen_after_a_flush_does_not_load_the_history() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(cold_config(dir.path()));
    let node = node_with_versions(&db, 100);
    db.flush_history().unwrap();
    let on_disk = versions_on_disk(&db);
    drop(db);

    let db = open(cold_config(dir.path()));
    assert_eq!(versions_in_memory(&db), 1);
    assert_eq!(versions_on_disk(&db), on_disk);
    assert_eq!(revs(&db, node), (1..=100).collect::<Vec<_>>());
}

#[test]
fn a_restart_gives_no_version_id_twice() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(cold_config(dir.path()));
    let node = node_with_versions(&db, 5);
    db.persist_indexes().unwrap();
    for round in 0..3i64 {
        for i in 0..4 {
            db.write(|tx| tx.update_node(node, rev(6 + round * 4 + i)))
                .unwrap();
        }
        // The cold tier is now newer than the snapshot.
        db.flush_history().unwrap();
        db.simulate_crash();
        db = open(cold_config(dir.path()));
    }
    let history = db.get_node_history(node).unwrap().versions;
    let ids: BTreeSet<_> = history.iter().map(|v| v.version_id).collect();
    assert_eq!(ids.len(), history.len());
    assert_eq!(revs(&db, node), (1..=17).collect::<Vec<_>>());
    let query = ChangeFeedQuery::new(Timestamp::from(0), TIMESTAMP_MAX, 1000);
    let changes = db.list_changes(&query).unwrap().changes;
    assert_eq!(changes.len(), 17);
}

#[test]
fn queries_schema_and_extent_see_flushed_history() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(cold_config(dir.path()));
    let node = db
        .create_node_with_valid_time("File", rev(1), Some(day(1)))
        .unwrap();
    let gone = db
        .create_node_with_valid_time("Old", rev(1), Some(day(0)))
        .unwrap();
    db.create_edge_with_valid_time(node, node, "CALLS", rev(1), Some(day(2)))
        .unwrap();
    for i in 2..9 {
        db.update_node_with_valid_time(node, rev(i), Some(day(i)))
            .unwrap();
    }
    db.delete_node_with_valid_time(gone, Some(day(3))).unwrap();
    let recorded = time::now();

    let answers = || {
        let micros = |d| day(d).wallclock();
        let queries = [
            format!("AS OF '{}' MATCH (n:File) RETURN n", micros(4)),
            format!(
                "BETWEEN '{}' AND '{}' MATCH (n:File) WHERE n.rev = 3 RETURN n",
                micros(1),
                micros(5)
            ),
        ];
        let rows: Vec<_> = queries
            .iter()
            .map(|q| {
                let rows = db.execute_aql(q).and_then(|r| r.collect_all()).unwrap();
                assert!(!rows.is_empty(), "{q}");
                format!("{rows:?}")
            })
            .collect();
        let schema = db.schema_as_of(day(2), recorded).unwrap();
        let extent = db.temporal_extent_by_label().unwrap();
        (rows, format!("{schema:?}"), format!("{extent:?}"))
    };
    let before = answers();
    assert!(db.flush_history().unwrap().versions_moved() > 8);
    assert_eq!(answers(), before);
}

#[test]
fn a_backup_of_a_flushed_database_has_the_whole_history() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(cold_config(dir.path()));
    let node = node_with_versions(&db, 30);
    db.flush_history().unwrap();
    // One version is in both tiers after a restart without a new snapshot.
    let file = dir.path().join("copy.albk");
    db.backup(&file).unwrap();
    let copy = AletheiaDB::restore(&file).unwrap();
    assert_eq!(revs(&copy, node), (1..=30).collect::<Vec<_>>());
}

#[test]
fn a_bad_flush_setting_stops_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = cold_config(dir.path());
    config.historical.flush_batch_size = 0;
    let error = AletheiaDB::with_unified_config(config).unwrap_err();
    assert!(error.to_string().contains("flush_batch_size"), "{error}");
}

// --- The background flush ---------------------------------------------------

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A database whose background flush runs all the time.
fn open_automatic(dir: &Path, change: impl FnOnce(&mut AletheiaDBConfig)) -> AletheiaDB {
    let mut config = cold_config(dir);
    config.historical.auto_flush = true;
    config.historical.flush_interval = Duration::from_millis(5);
    change(&mut config);
    open(config)
}

#[test]
fn the_background_flush_moves_old_versions() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_automatic(dir.path(), |config| {
        config.historical.migration_age_threshold = Duration::from_millis(1);
    });
    assert!(db.history_flush_stats().unwrap().automatic);
    let node = node_with_versions(&db, 40);
    wait_for("the flush by age", || versions_in_memory(&db) == 1);
    assert_eq!(revs(&db, node), (1..=40).collect::<Vec<_>>());
    // The close stops the worker and gives the file free.
    drop(db);
    assert_eq!(versions_in_memory(&open(cold_config(dir.path()))), 1);
}

#[test]
fn the_background_flush_keeps_a_number_of_versions() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_automatic(dir.path(), |config| config.historical.max_hot_versions = 6);
    let node = node_with_versions(&db, 40);
    wait_for("the flush by count", || versions_in_memory(&db) == 6);
    assert_eq!(revs(&db, node), (1..=40).collect::<Vec<_>>());
}

#[test]
fn the_background_flush_keeps_to_a_memory_limit() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_automatic(dir.path(), |config| {
        config.historical.max_hot_history_bytes = Some(0);
    });
    let node = node_with_versions(&db, 40);
    wait_for("the flush by size", || versions_in_memory(&db) == 1);
    assert_eq!(revs(&db, node), (1..=40).collect::<Vec<_>>());
}

#[test]
fn no_background_flush_when_it_is_off_or_nothing_is_old() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_automatic(dir.path(), |_| {});
    node_with_versions(&db, 20);
    let total = versions_in_memory(&db);
    let flushes = || db.history_flush_stats().unwrap().flushes;
    let before = flushes();
    wait_for("three passes", || flushes() > before + 3);
    assert_eq!(versions_in_memory(&db), total);
    drop(db);

    let db = open(cold_config(dir.path()));
    assert!(!db.history_flush_stats().unwrap().automatic);
}

#[test]
fn writers_and_readers_run_during_a_flush() {
    const WRITERS: i64 = 3;
    const UPDATES: i64 = 300;
    let dir = tempfile::tempdir().unwrap();
    let db = open(cold_config(dir.path()));
    let nodes: Vec<_> = (0..WRITERS)
        .map(|_| {
            // Older than every backfill.
            let start = day(-UPDATES - 1);
            db.create_node_with_valid_time("File", rev(1), Some(start))
                .unwrap()
        })
        .collect();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let writers: Vec<_> = nodes
            .iter()
            .map(|node| {
                let db = &db;
                scope.spawn(move || {
                    for i in 2..=UPDATES {
                        // Every fifth write is a backfill, which closes a slice
                        // that can be on disk.
                        let valid = (i % 5 == 0).then(|| day(-i));
                        db.update_node_with_valid_time(*node, rev(i), valid)
                            .unwrap();
                    }
                })
            })
            .collect();
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                db.flush_history().unwrap();
            }
        });
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                for node in &nodes {
                    let seen = revs(&db, *node);
                    let expected: Vec<_> = (1..=seen.len() as i64).collect();
                    assert_eq!(seen, expected);
                }
            }
        });
        let results: Vec<_> = writers.into_iter().map(|writer| writer.join()).collect();
        // Before the check: the scope waits for the loops, also after a panic.
        done.store(true, Ordering::Relaxed);
        assert!(results.iter().all(Result::is_ok), "a write failed");
    });
    let check = |db: &AletheiaDB| {
        for node in &nodes {
            assert_eq!(revs(db, *node), (1..=UPDATES).collect::<Vec<_>>());
        }
    };
    check(&db);
    db.simulate_crash();
    let db = open(cold_config(dir.path()));
    check(&db);
    db.flush_history().unwrap();
    check(&db);
}

// --- Encryption and replication ---------------------------------------------

#[test]
fn a_flush_works_before_and_after_each_key_change() {
    let dir = tempfile::tempdir().unwrap();
    let key = |name: &str, byte: u8| {
        let path = dir.path().join(name);
        std::fs::write(&path, [byte; 32]).unwrap();
        path
    };
    let (first, second) = (key("first.key", 7), key("second.key", 8));
    let source = |path: &Path| KeyProviderConfig::File {
        path: path.to_path_buf(),
    };
    let with_key = |path: &Path| {
        let mut config = cold_config(dir.path());
        config.encryption = EncryptionConfig::file_based(path);
        config
    };
    let mut written = 10;
    let mut grow = |db: &AletheiaDB, node: NodeId| {
        for _ in 0..5 {
            written += 1;
            db.write(|tx| tx.update_node(node, rev(written))).unwrap();
        }
        db.flush_history().unwrap();
        assert_eq!(versions_in_memory(db), 1);
        assert_eq!(revs(db, node), (1..=written).collect::<Vec<_>>());
    };

    // A database that is encrypted from the start, so that its key can change.
    let db = open(with_key(&first));
    let node = node_with_versions(&db, 10);
    grow(&db, node);
    db.rotate_index_keys(source(&second)).unwrap();
    grow(&db, node);
    drop(db);

    let mut db = open(with_key(&second));
    grow(&db, node);
    db.disable_encryption().unwrap();
    // This session reads and writes plaintext values from here on.
    grow(&db, node);
    drop(db);

    let mut db = open(cold_config(dir.path()));
    grow(&db, node);
    db.enable_encryption(source(&first)).unwrap();
    grow(&db, node);
    drop(db);

    grow(&open(with_key(&first)), node);
}

#[test]
fn a_replica_flushes_while_it_follows_its_primary() {
    let (primary_dir, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let primary = Arc::new(open(durable_config_for_data_dir(primary_dir.path())));
    let node = node_with_versions(&primary, 20);
    let options = || ReplicationOptions {
        poll_interval: Duration::from_millis(5),
        batch_max_entries: 7,
        persist_every: Some(Duration::from_millis(20)),
        persist_every_entries: 1,
    };
    let follow = |replica: &AletheiaDB| {
        let source = Box::new(InProcessSource::new(Arc::clone(&primary)));
        replica.start_replication(source, options()).unwrap();
    };
    let caught_up = |replica: &AletheiaDB, last: i64| {
        wait_for("the replica", || {
            replica.flush_history().unwrap();
            replica
                .get_node(node)
                .is_ok_and(|n| n.properties.get("rev").and_then(|r| r.as_int()) == Some(last))
        });
        assert_eq!(revs(replica, node), (1..=last).collect::<Vec<_>>());
    };

    let replica = open(cold_config(dir.path()));
    follow(&replica);
    caught_up(&replica, 20);
    for i in 21..=60 {
        primary.write(|tx| tx.update_node(node, rev(i))).unwrap();
    }
    caught_up(&replica, 60);
    replica.flush_history().unwrap();
    assert_eq!(versions_in_memory(&replica), 1);
    drop(replica);

    for i in 61..=70 {
        primary.write(|tx| tx.update_node(node, rev(i))).unwrap();
    }
    let replica = open(cold_config(dir.path()));
    follow(&replica);
    caught_up(&replica, 70);
}

/// A small change of an embedding is stored as a change of its base version. A
/// flush can move the base to disk. A save then reads it from there.
#[test]
fn a_save_after_a_flush_keeps_small_embedding_changes() {
    keeps_small_embedding_changes(false);
}

#[test]
fn an_incremental_save_keeps_small_embedding_changes() {
    keeps_small_embedding_changes(true);
}

fn keeps_small_embedding_changes(incremental: bool) {
    let dir = TempDir::new().unwrap();
    let config = || {
        let mut config = cold_config(dir.path());
        config.persistence.incremental_saves = incremental;
        config
    };
    let db = open(config());
    let vector = |step: usize| {
        let mut vector = vec![0.5f32; 64];
        vector[0] = step as f32;
        vector
    };
    let properties = |step: usize| {
        PropertyMapBuilder::new()
            .insert_vector("embedding", &vector(step))
            .build()
    };
    let node = db.create_node("Doc", properties(0)).unwrap();
    for step in 1..5 {
        db.write(|tx| tx.update_node(node, properties(step)))
            .unwrap();
    }
    assert!(db.flush_history().unwrap().versions_moved() > 0);
    db.persist_indexes().unwrap();
    db.simulate_crash();

    let db = open(config());
    let history = db.get_node_history(node).unwrap();
    let read: Vec<_> = history
        .versions
        .iter()
        .map(|v| {
            v.properties
                .get("embedding")
                .and_then(|v| v.as_vector())
                .unwrap()
                .to_vec()
        })
        .collect();
    assert_eq!(read, (0..5).map(vector).collect::<Vec<_>>());
}
