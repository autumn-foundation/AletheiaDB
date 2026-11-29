//! End-to-end tests for WAL backpressure (Issues #3800, #3898).
//!
//! The database has one 4-slot stripe and a 30 s append bound. A transaction
//! of N ops writes N + 2 WAL entries (`BeginTx`, ops, `CommitTx`).
//!
//! Synchronous mode drains on the calling thread, only after the append:
//! 1. A transaction that can never fit fails at once with `CapacityExceeded`.
//!    It does not wait for the 30 s bound.
//! 2. The failure does not block the WAL: a later transaction commits.
//! 3. A full WAL replay keeps only the later transaction.
//!
//! GroupCommit mode: a commit that finds a full ring lets the flusher drain
//! it (Issue #3898). Transactions larger than the ring commit, a burst of
//! commits on one thread does not stall, and a full replay keeps them all.
//!
//! The transient timeout and its retry are tested at the WAL level
//! (`storage::wal::concurrent_system` tests).

use aletheiadb::api::transaction::WriteOps;
use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::error::{Error, StorageError};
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

fn unfittable_then_fitting(data_dir: PathBuf, mode: DurabilityMode) {
    {
        let db = AletheiaDB::with_unified_config(tiny_config(&data_dir, mode)).unwrap();

        // 3 ops -> 5 entries > 4 slots: this batch can never fit.
        let err = create_nodes(&db, 3, "big").expect_err("5 entries cannot fit 4 slots");
        assert!(
            matches!(
                &err,
                Error::Storage(StorageError::CapacityExceeded {
                    current: 5,
                    limit: 4,
                    ..
                })
            ),
            "expected CapacityExceeded, got: {err:?}"
        );
        assert!(err.to_string().contains("can never fit"), "{err}");

        // 1 op -> 3 entries: fits.
        create_nodes(&db, 1, "small").expect("a fitting transaction must commit");
        assert_eq!(db.get_nodes_by_label(LABEL).len(), 1);
    }

    // Force a full WAL replay: remove the index snapshot.
    std::fs::remove_dir_all(data_dir.join("indexes")).expect("index snapshot dir must exist");

    let db = AletheiaDB::with_unified_config(tiny_config(&data_dir, mode)).unwrap();
    let nodes = db.get_nodes_by_label(LABEL);
    assert_eq!(
        nodes.len(),
        1,
        "replay must keep only the fitting transaction"
    );
    assert_eq!(
        nodes[0].properties.get("tag").and_then(|v| v.as_str()),
        Some("small")
    );
}

#[test]
fn synchronous_unfittable_transaction_fails_fast_then_wal_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("db");
    with_watchdog(move || unfittable_then_fitting(data_dir, DurabilityMode::Synchronous));
}

/// GroupCommit (Issue #3898): before the fix, each commit below waited for
/// the 30 s bound, because it held the membership lock that the flusher needs
/// to drain the full ring.
#[test]
fn group_commit_full_ring_commits_do_not_stall() {
    const BURST: usize = 50;
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("db");
    let mode = DurabilityMode::GroupCommit {
        max_delay_ms: 10,
        max_batch_size: 200,
    };
    with_watchdog(move || {
        {
            let db = AletheiaDB::with_unified_config(tiny_config(&data_dir, mode)).unwrap();
            // 3 ops -> 5 entries > 4 slots.
            create_nodes(&db, 3, "big").expect("a transaction larger than the ring commits");
            // 2 ops -> 4 entries: each commit fills the ring.
            for _ in 0..BURST {
                create_nodes(&db, 2, "burst").expect("a burst commit must not stall");
            }
            assert_eq!(db.get_nodes_by_label(LABEL).len(), 3 + 2 * BURST);
        }

        // Force a full WAL replay: remove the index snapshot.
        std::fs::remove_dir_all(data_dir.join("indexes")).expect("index snapshot dir must exist");
        let db = AletheiaDB::with_unified_config(tiny_config(&data_dir, mode)).unwrap();
        assert_eq!(
            db.get_nodes_by_label(LABEL).len(),
            3 + 2 * BURST,
            "replay must keep every committed transaction"
        );
    });
    drop(dir);
}

/// The MCP surface maps the unfittable case to `FAILED_PRECONDITION`, not
/// retriable, with structured details.
#[cfg(feature = "mcp-server")]
#[test]
fn unfittable_transaction_classifies_as_failed_precondition_on_mcp() {
    use aletheiadb::mcp::McpError;

    let dir = tempfile::tempdir().unwrap();
    let config = tiny_config(&dir.path().join("db"), DurabilityMode::Synchronous);
    let db = AletheiaDB::with_unified_config(config).unwrap();
    let err = create_nodes(&db, 3, "big").expect_err("5 entries cannot fit 4 slots");

    let json = McpError::from_db_error(&err).to_json();
    assert_eq!(json["code"], "FAILED_PRECONDITION");
    assert_eq!(json["retriable"], false);
    assert_eq!(json["details"]["current"], 5);
    assert_eq!(json["details"]["limit"], 4);
}
