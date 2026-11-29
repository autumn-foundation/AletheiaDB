//! End-to-end tests for Issue #3897: a replica steps over an LSN hole.
//!
//! The primary has one 4-slot stripe in Synchronous mode and a 100 ms append
//! bound. Two checkpoint markers fill half of the ring. A one-op commit
//! (`BeginTx`, op, `CommitTx`) then places 2 entries and times out on its
//! `CommitTx`: that LSN stays empty for good. The client retries, and the
//! retry commits past the hole.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::api::transaction::WriteOps;
use crate::config::{AletheiaDBConfig, WalConfigBuilder};
use crate::core::error::{Error, StorageError};
use crate::core::temporal::time;
use crate::storage::replication::{
    InProcessSource, ReplicationOptions, ReplicationServer, ReplicationSource, TcpSource,
};
use crate::storage::wal::{DurabilityMode, LSN, WalOperation};
use crate::{AletheiaDB, PropertyMapBuilder};

const LABEL: &str = "HoleProbe";
const CATCH_UP: Duration = Duration::from_secs(10);

fn tiny_primary_config(dir: &Path) -> AletheiaDBConfig {
    AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.join("wal"))
                .durability_mode(DurabilityMode::Synchronous)
                .num_stripes(1)
                .expect("1 stripe is valid")
                .stripe_capacity(4)
                .expect("4 slots is valid")
                .max_append_block_ms(100)
                .build(),
        )
        .build()
}

fn create(db: &AletheiaDB, tag: &str) -> Result<(), Error> {
    db.write(|tx| {
        tx.create_node(LABEL, PropertyMapBuilder::new().insert("tag", tag).build())?;
        Ok::<_, Error>(())
    })
}

fn tags(db: &AletheiaDB) -> Vec<String> {
    let mut tags: Vec<String> = db
        .get_nodes_by_label(LABEL)
        .iter()
        .filter_map(|n| n.properties.get("tag").and_then(|v| v.as_str()))
        .map(str::to_string)
        .collect();
    tags.sort();
    tags
}

/// Commit "timed-out" so that it times out and leaves a hole, then commit
/// `retry` past the hole.
fn commit_past_a_hole(primary: &AletheiaDB, retry: &str) {
    let marker = || WalOperation::Checkpoint {
        lsn: LSN(0),
        timestamp: time::now(),
    };
    primary
        .wal
        .append_batch_async(vec![marker(), marker()])
        .expect("the markers fit the ring");
    let err = create(primary, "timed-out").expect_err("the CommitTx has no slot");
    assert!(
        matches!(
            err,
            Error::Storage(StorageError::WalBackpressureTimeout(ref t)) if t.entries_placed == 2
        ),
        "expected a timeout after 2 placed entries, got: {err:?}"
    );
    create(primary, retry).expect("the retry must commit");
}

fn fast_opts() -> ReplicationOptions {
    ReplicationOptions {
        poll_interval: Duration::from_millis(10),
        ..ReplicationOptions::default()
    }
}

/// Start a replica on `source` and wait until it applied each primary LSN.
fn assert_replica_catches_up(primary: &AletheiaDB, source: Box<dyn ReplicationSource>) {
    let replica = AletheiaDB::new().expect("create replica");
    replica
        .start_replication(source, fast_opts())
        .expect("start replication");

    let last_lsn = primary.wal.current_lsn().0 - 1;
    let started = Instant::now();
    let caught_up = loop {
        let applied = replica
            .replication_progress()
            .map_or(0, |p| p.last_applied_lsn);
        if applied >= last_lsn {
            break true;
        }
        if started.elapsed() > CATCH_UP {
            break false;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(
        caught_up,
        "the replica stopped at the hole: last primary LSN {last_lsn}, progress {:?}",
        replica.replication_progress()
    );
    assert_eq!(
        tags(&replica),
        tags(primary),
        "the replica matches the primary"
    );
    assert!(!tags(&replica).contains(&"timed-out".to_string()));
}

/// Acceptance (Issue #3897): a timed-out append, then later writes, then a
/// replica that catches up.
#[test]
fn replica_catches_up_past_a_timed_out_commit() {
    let dir = tempfile::tempdir().unwrap();
    let primary =
        Arc::new(AletheiaDB::with_unified_config(tiny_primary_config(dir.path())).unwrap());
    create(&primary, "before").unwrap();
    commit_past_a_hole(&primary, "after");
    create(&primary, "later").unwrap();
    assert_eq!(tags(&primary), vec!["after", "before", "later"]);

    assert_replica_catches_up(
        &primary,
        Box::new(InProcessSource::new(Arc::clone(&primary))),
    );
}

/// The TCP transport carries the skip too.
#[test]
fn tcp_replica_catches_up_past_a_timed_out_commit() {
    let dir = tempfile::tempdir().unwrap();
    let primary =
        Arc::new(AletheiaDB::with_unified_config(tiny_primary_config(dir.path())).unwrap());
    create(&primary, "before").unwrap();
    commit_past_a_hole(&primary, "after");

    let server = ReplicationServer::start(Arc::clone(&primary), "127.0.0.1:0", "tok".into())
        .expect("start server");
    let addr = server.local_addr().to_string();
    assert_replica_catches_up(&primary, Box::new(TcpSource::new(addr, "tok")));
}

/// After a restart the hole ledger is empty. The hole is below the seeded
/// allocator start, so it is still settled.
#[test]
fn replica_catches_up_past_a_hole_from_before_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let primary = AletheiaDB::with_unified_config(tiny_primary_config(dir.path())).unwrap();
        create(&primary, "before").unwrap();
        commit_past_a_hole(&primary, "after");
    }
    let primary =
        Arc::new(AletheiaDB::with_unified_config(tiny_primary_config(dir.path())).unwrap());
    create(&primary, "restarted").unwrap();
    assert_eq!(tags(&primary), vec!["after", "before", "restarted"]);

    assert_replica_catches_up(
        &primary,
        Box::new(InProcessSource::new(Arc::clone(&primary))),
    );
}

/// The feed reports the hole as a skip that ends at an entry.
#[test]
fn feed_reports_the_hole_as_a_skip() {
    let dir = tempfile::tempdir().unwrap();
    let primary = AletheiaDB::with_unified_config(tiny_primary_config(dir.path())).unwrap();
    create(&primary, "before").unwrap();
    commit_past_a_hole(&primary, "after");

    let entries = |from| match super::feed::fetch_entries_from_wal(&primary.wal, from, 100) {
        Ok(crate::storage::replication::FetchOutcome::Entries {
            entries, skipped, ..
        }) => (entries.iter().map(|e| e.lsn.0).collect::<Vec<_>>(), skipped),
        other => panic!("unexpected outcome: {other:?}"),
    };
    // LSNs 1-3: "before". 4-5: markers. 6-7: placed prefix. 8: hole.
    // 9-11: "after".
    let (lsns, skipped) = entries(1);
    assert_eq!(lsns, (1..=7).chain(9..=11).collect::<Vec<_>>());
    assert_eq!(
        skipped,
        vec![crate::storage::replication::LsnRange { start: 8, end: 9 }]
    );
    // Asked from inside the hole: the skip is at the head.
    let (lsns, skipped) = entries(8);
    assert_eq!(lsns, vec![9, 10, 11]);
    assert_eq!(skipped.len(), 1);
    // Past the end: nothing, and no trailing skip.
    let (lsns, skipped) = entries(12);
    assert!(lsns.is_empty() && skipped.is_empty());
}
