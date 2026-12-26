//! End-to-end tests for WAL backpressure (Issues #3800, #3898, #4106).
//!
//! Most tests use one 4-slot stripe and a 30 s append bound. A transaction
//! of N ops writes N + 2 WAL entries (`BeginTx`, ops, `CommitTx`).
//!
//! The tests prove, in each durability mode:
//! 1. A transaction larger than one stripe ring commits. It does not wait for
//!    the 30 s bound (Issue #4106).
//! 2. A later transaction commits.
//! 3. A full WAL replay keeps every committed transaction.
//!
//! In GroupCommit mode, commits on several threads find the ring full of
//! the entries of other commits. No commit waits for the bound (Issue #3898).
//!
//! The transient timeout and its retry are tested at the WAL level
//! (`storage::wal::concurrent_system` tests).

use aletheiadb::api::transaction::WriteOps;
use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::error::Error;
use aletheiadb::storage::index_persistence::PersistenceConfig;
use aletheiadb::storage::wal::DurabilityMode;
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

const LABEL: &str = "BackpressureProbe";

/// Upper bound for one scenario. The append bound is 30 s, so a scenario that
/// waits for it fails here.
const WATCHDOG: Duration = Duration::from_secs(20);

fn tiny_config(data_dir: &Path, mode: DurabilityMode) -> AletheiaDBConfig {
    AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(data_dir.join("wal"))
                .durability_mode(mode)
                .num_stripes(1)
                .expect("1 stripe is valid")
                .stripe_capacity(4)
                .expect("4 slots is valid")
                .max_append_block_ms(30_000)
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

/// Commit one transaction that creates `count` nodes.
fn create_nodes(db: &AletheiaDB, count: usize, tag: &str) -> Result<(), Error> {
    db.write(|tx| {
        for _ in 0..count {
            tx.create_node(LABEL, PropertyMapBuilder::new().insert("tag", tag).build())?;
        }
        Ok::<_, Error>(())
    })
}

/// Run `scenario` on a worker thread, and fail if it does not end in time.
fn with_watchdog(scenario: impl FnOnce() + Send + 'static) {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        scenario();
        let _ = tx.send(());
    });
    rx.recv_timeout(WATCHDOG)
        .expect("the scenario did not end: an append waited for the bound, or panicked");
}

const GROUP_COMMIT: DurabilityMode = DurabilityMode::GroupCommit {
    max_delay_ms: 10,
    max_batch_size: 200,
};

/// Commit a transaction larger than the ring, then a small one. Replay the
/// whole WAL and expect both.
fn oversized_then_small(data_dir: PathBuf, mode: DurabilityMode) {
    // 50 ops -> 52 entries, 13 times the ring.
    const BIG: usize = 50;
    {
        let db = AletheiaDB::with_unified_config(tiny_config(&data_dir, mode)).unwrap();
        create_nodes(&db, BIG, "big").expect("a transaction larger than the ring must commit");
        create_nodes(&db, 1, "small").expect("a later transaction must commit");
        assert_eq!(db.get_nodes_by_label(LABEL).len(), BIG + 1);
    }

    // Force a full WAL replay: remove the index snapshot.
    std::fs::remove_dir_all(data_dir.join("indexes")).expect("index snapshot dir must exist");

    let db = AletheiaDB::with_unified_config(tiny_config(&data_dir, mode)).unwrap();
    let nodes = db.get_nodes_by_label(LABEL);
    let tagged = |tag: &str| {
        nodes
            .iter()
            .filter(|n| n.properties.get("tag").and_then(|v| v.as_str()) == Some(tag))
            .count()
    };
    assert_eq!(tagged("big"), BIG, "replay must keep the whole transaction");
    assert_eq!(tagged("small"), 1, "replay must keep the later transaction");
}

fn check_oversized_in(mode: DurabilityMode) {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("db");
    with_watchdog(move || oversized_then_small(data_dir, mode));
}

#[test]
fn synchronous_transaction_larger_than_the_ring_commits_and_replays() {
    check_oversized_in(DurabilityMode::Synchronous);
}

#[test]
fn group_commit_transaction_larger_than_the_ring_commits_and_replays() {
    check_oversized_in(GROUP_COMMIT);
}

#[test]
fn async_batched_transaction_larger_than_the_ring_commits_and_replays() {
    check_oversized_in(DurabilityMode::AsyncBatched {
        max_delay_ms: 10,
        max_batch_size: 200,
    });
}

#[test]
fn async_transaction_larger_than_the_ring_commits_and_replays() {
    check_oversized_in(DurabilityMode::Async {
        flush_interval_ms: 10,
    });
}

/// Issue #4106: the default configuration commits a transaction with more
/// WAL entries than the default stripe has slots (1024).
#[test]
fn default_config_commits_more_writes_than_one_stripe_holds() {
    const NODES: usize = 1000;
    with_watchdog(|| {
        let db = AletheiaDB::new().unwrap();
        db.write(|tx| {
            let mut nodes = Vec::with_capacity(NODES);
            for _ in 0..NODES {
                nodes.push(tx.create_node(LABEL, PropertyMapBuilder::new().build())?);
            }
            for pair in nodes.windows(2) {
                tx.create_edge(pair[0], pair[1], "NEXT", PropertyMapBuilder::new().build())?;
            }
            Ok::<_, Error>(())
        })
        .expect("1999 writes are within the 50,000 operation limit");
        assert_eq!(db.node_count(), NODES);
        assert_eq!(db.edge_count(), NODES - 1);
    });
}

/// GroupCommit: an acknowledged oversized transaction survives a crash.
#[test]
fn group_commit_oversized_transaction_survives_a_crash() {
    const COUNT: usize = 50;
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("db");
    with_watchdog(move || {
        let db = AletheiaDB::with_unified_config(tiny_config(&data_dir, GROUP_COMMIT)).unwrap();
        create_nodes(&db, COUNT, "big").expect("the transaction must commit");
        db.simulate_crash();

        let db = AletheiaDB::with_unified_config(tiny_config(&data_dir, GROUP_COMMIT)).unwrap();
        assert_eq!(db.get_nodes_by_label(LABEL).len(), COUNT);
    });
    drop(dir);
}

/// GroupCommit: large and small transactions on several threads share the
/// ring and the oversized-frame slot. None stalls, and a replay keeps all.
#[test]
fn group_commit_concurrent_oversized_and_small_commits_do_not_stall() {
    const THREADS: usize = 4;
    const PER_THREAD: usize = 10;
    const BIG: usize = 9;
    const EXPECTED: usize = THREADS * PER_THREAD * (BIG + 1);
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("db");
    with_watchdog(move || {
        {
            let db = AletheiaDB::with_unified_config(tiny_config(&data_dir, GROUP_COMMIT)).unwrap();
            std::thread::scope(|s| {
                for _ in 0..THREADS {
                    s.spawn(|| {
                        for _ in 0..PER_THREAD {
                            create_nodes(&db, BIG, "big").expect("a commit must not stall");
                            create_nodes(&db, 1, "small").expect("a commit must not stall");
                        }
                    });
                }
            });
            assert_eq!(db.get_nodes_by_label(LABEL).len(), EXPECTED);
        }
        std::fs::remove_dir_all(data_dir.join("indexes")).expect("index snapshot dir must exist");
        let db = AletheiaDB::with_unified_config(tiny_config(&data_dir, GROUP_COMMIT)).unwrap();
        assert_eq!(db.get_nodes_by_label(LABEL).len(), EXPECTED);
    });
    drop(dir);
}

/// GroupCommit: commits on several threads find the ring full of the
/// entries of other commits. No commit may wait for the 30 s bound
/// (Issue #3898). A full replay keeps every commit.
#[test]
fn group_commit_concurrent_commits_on_a_full_ring_do_not_stall() {
    const THREADS: usize = 4;
    const PER_THREAD: usize = 25;
    const EXPECTED: usize = 2 * THREADS * PER_THREAD;
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("db");
    with_watchdog(move || {
        {
            let db = AletheiaDB::with_unified_config(tiny_config(&data_dir, GROUP_COMMIT)).unwrap();
            // 2 ops -> 4 entries: each commit fills the ring.
            std::thread::scope(|s| {
                for _ in 0..THREADS {
                    s.spawn(|| {
                        for _ in 0..PER_THREAD {
                            create_nodes(&db, 2, "burst").expect("a commit must not stall");
                        }
                    });
                }
            });
            assert_eq!(db.get_nodes_by_label(LABEL).len(), EXPECTED);
        }

        // Force a full WAL replay: remove the index snapshot.
        std::fs::remove_dir_all(data_dir.join("indexes")).expect("index snapshot dir must exist");
        let db = AletheiaDB::with_unified_config(tiny_config(&data_dir, GROUP_COMMIT)).unwrap();
        assert_eq!(
            db.get_nodes_by_label(LABEL).len(),
            EXPECTED,
            "replay must keep every committed transaction"
        );
    });
    drop(dir);
}
