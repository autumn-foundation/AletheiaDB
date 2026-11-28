//! End-to-end tests for the WAL backpressure timeout (Issue #3800).
//!
//! A Synchronous-mode database has one 4-slot stripe and a 100 ms append
//! bound. A transaction of N ops writes N + 2 WAL entries (`BeginTx`, ops,
//! `CommitTx`).
//!
//! The tests prove three things:
//! 1. An unfittable transaction fails with the typed error, not `WalError`,
//!    and the error says that a retry cannot help.
//! 2. The failure does not wedge the WAL: a later transaction commits.
//! 3. A WAL replay drops the torn prefix and keeps the later transaction.

use aletheiadb::api::transaction::WriteOps;
use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::error::{Error, StorageError, WalDrainer};
use aletheiadb::storage::index_persistence::PersistenceConfig;
use aletheiadb::storage::wal::DurabilityMode;
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use std::path::Path;

const LABEL: &str = "BackpressureProbe";

fn tiny_sync_config(data_dir: &Path) -> AletheiaDBConfig {
    AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(data_dir.join("wal"))
                .durability_mode(DurabilityMode::Synchronous)
                .num_stripes(1)
                .expect("1 stripe is valid")
                .stripe_capacity(4)
                .expect("4 slots is valid")
                .max_append_block_ms(100)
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

#[test]
fn unfittable_transaction_fails_typed_then_wal_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("db");

    {
        let db = AletheiaDB::with_unified_config(tiny_sync_config(&data_dir)).unwrap();

        // 3 ops -> 5 entries > 4 slots: this batch can never fit.
        let err = create_nodes(&db, 3, "big").expect_err("5 entries cannot fit 4 slots");
        let Error::Storage(StorageError::WalBackpressureTimeout(timeout)) = &err else {
            panic!("expected WalBackpressureTimeout, got: {err:?}");
        };
        assert_eq!(timeout.drainer, WalDrainer::CallingThread);
        assert_eq!(timeout.batch_len, 5);
        assert_eq!(timeout.ring_capacity, 4);
        assert_eq!(timeout.entries_placed, 4);
        assert!(
            !timeout.is_transient(),
            "a batch larger than a caller-drained ring is not transient"
        );

        // 1 op -> 3 entries: fits. The torn prefix must not block it.
        create_nodes(&db, 1, "small").expect("a fitting transaction must commit");
        assert_eq!(db.get_nodes_by_label(LABEL).len(), 1);
    }

    // Force a full WAL replay: remove the index snapshot.
    std::fs::remove_dir_all(data_dir.join("indexes")).expect("index snapshot dir must exist");

    let db = AletheiaDB::with_unified_config(tiny_sync_config(&data_dir)).unwrap();
    let nodes = db.get_nodes_by_label(LABEL);
    assert_eq!(nodes.len(), 1, "replay must drop the torn prefix");
    assert_eq!(
        nodes[0].properties.get("tag").and_then(|v| v.as_str()),
        Some("small")
    );
}

/// The MCP surface maps the unfittable case to `FAILED_PRECONDITION`, not
/// retriable, with structured details.
#[cfg(feature = "mcp-server")]
#[test]
fn unfittable_transaction_classifies_as_failed_precondition_on_mcp() {
    use aletheiadb::mcp::McpError;

    let dir = tempfile::tempdir().unwrap();
    let db = AletheiaDB::with_unified_config(tiny_sync_config(&dir.path().join("db"))).unwrap();
    let err = create_nodes(&db, 3, "big").expect_err("5 entries cannot fit 4 slots");

    let json = McpError::from_db_error(&err).to_json();
    assert_eq!(json["code"], "FAILED_PRECONDITION");
    assert_eq!(json["retriable"], false);
    assert_eq!(json["details"]["batch_len"], 5);
    assert_eq!(json["details"]["ring_capacity"], 4);
    assert_eq!(json["details"]["drainer"], "calling_thread");
}
