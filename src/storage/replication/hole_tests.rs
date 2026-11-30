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
use crate::storage::index_persistence::PersistenceConfig;
use crate::storage::replication::feed::fetch_entries_from_wal;
use crate::storage::replication::{
    FetchOutcome, InProcessSource, LsnRange, ReplicationOptions, ReplicationServer,
    ReplicationSource, TcpSource,
};
use crate::storage::wal::{DurabilityMode, LSN, WalOperation};
use crate::{AletheiaDB, PropertyMapBuilder};

const LABEL: &str = "HoleProbe";
const CATCH_UP: Duration = Duration::from_secs(10);

pub(super) fn tiny_primary_config(dir: &Path) -> AletheiaDBConfig {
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

pub(super) fn create(db: &AletheiaDB, tag: &str) -> Result<(), Error> {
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
/// `retry` past the hole. Return the LSN of the hole.
pub(super) fn commit_past_a_hole(primary: &AletheiaDB, retry: &str) -> u64 {
    let marker = || WalOperation::Checkpoint {
        lsn: LSN(0),
        timestamp: time::now(),
    };
    primary
        .wal
        .append_batch_async(vec![marker(), marker()])
        .expect("the markers fit the ring");
    // `BeginTx` and the op are placed; the `CommitTx` LSN is the hole.
    let hole = primary.wal.current_lsn().0 + 2;
    let err = create(primary, "timed-out").expect_err("the CommitTx has no slot");
    assert!(
        matches!(
            err,
            Error::Storage(StorageError::WalBackpressureTimeout(ref t)) if t.entries_placed == 2
        ),
        "expected a timeout after 2 placed entries, got: {err:?}"
    );
    assert!(primary.wal.lsn_gap_is_settled(LSN(hole), LSN(hole + 1)));
    create(primary, retry).expect("the retry must commit");
    hole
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
    wait_for_catch_up(primary, &replica);
}

/// Wait until `replica` applied each `primary` LSN, then compare their data.
fn wait_for_catch_up(primary: &AletheiaDB, replica: &AletheiaDB) {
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
        tags(replica),
        tags(primary),
        "the replica matches the primary"
    );
    assert!(!tags(replica).contains(&"timed-out".to_string()));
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

/// The hole persists in the WAL directory, so a restarted primary still
/// skips it.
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
    let hole = commit_past_a_hole(&primary, "after");
    let last = primary.wal.current_lsn().0 - 1;

    let fetch = |from| match fetch_entries_from_wal(&primary.wal, from, 100) {
        Ok(FetchOutcome::Entries {
            entries, skipped, ..
        }) => (entries.iter().map(|e| e.lsn.0).collect::<Vec<_>>(), skipped),
        other => panic!("unexpected outcome: {other:?}"),
    };
    let skip = vec![LsnRange {
        start: hole,
        end: hole + 1,
    }];
    let (lsns, skipped) = fetch(1);
    assert_eq!(lsns, (1..hole).chain(hole + 1..=last).collect::<Vec<_>>());
    assert_eq!(skipped, skip);
    // Asked from inside the hole: the skip is at the head.
    let (lsns, skipped) = fetch(hole);
    assert_eq!(lsns, (hole + 1..=last).collect::<Vec<_>>());
    assert_eq!(skipped, skip);
    // Past the end: nothing, and no trailing skip.
    let (lsns, skipped) = fetch(last + 1);
    assert!(lsns.is_empty() && skipped.is_empty());
}

/// Two holes, each followed by writes.
#[test]
fn replica_catches_up_past_two_holes() {
    let dir = tempfile::tempdir().unwrap();
    let primary =
        Arc::new(AletheiaDB::with_unified_config(tiny_primary_config(dir.path())).unwrap());
    let first = commit_past_a_hole(&primary, "one");
    let second = commit_past_a_hole(&primary, "two");
    assert!(second > first + 1, "the holes are apart");
    create(&primary, "three").unwrap();

    assert_replica_catches_up(
        &primary,
        Box::new(InProcessSource::new(Arc::clone(&primary))),
    );
}

/// A durable replica stops after it passed the hole, starts again from its
/// persisted LSN, and catches up with later writes.
#[test]
fn restarted_replica_resumes_past_a_hole() {
    let pdir = tempfile::tempdir().unwrap();
    let rdir = tempfile::tempdir().unwrap();
    let primary =
        Arc::new(AletheiaDB::with_unified_config(tiny_primary_config(pdir.path())).unwrap());
    create(&primary, "before").unwrap();
    commit_past_a_hole(&primary, "after");

    let opts = ReplicationOptions {
        persist_every: Some(Duration::from_millis(1)),
        persist_every_entries: 1,
        ..fast_opts()
    };
    {
        let replica = AletheiaDB::with_unified_config(durable_config(rdir.path())).unwrap();
        replica
            .start_replication(
                Box::new(InProcessSource::new(Arc::clone(&primary))),
                opts.clone(),
            )
            .unwrap();
        wait_for_catch_up(&primary, &replica);
        // Let one persist pass run after the last apply.
        std::thread::sleep(Duration::from_millis(100));
    }

    create(&primary, "resumed").unwrap();
    let replica = AletheiaDB::with_unified_config(durable_config(rdir.path())).unwrap();
    replica
        .start_replication(Box::new(InProcessSource::new(Arc::clone(&primary))), opts)
        .unwrap();
    wait_for_catch_up(&primary, &replica);
}

/// The blocker that review found: a promoted replica's WAL does not hold the
/// history it replicated. The feed must never report that history as a skip.
#[test]
fn promoted_replica_never_skips_history_it_does_not_hold() {
    let pdir = tempfile::tempdir().unwrap();
    let rdir = tempfile::tempdir().unwrap();
    let primary =
        Arc::new(AletheiaDB::with_unified_config(tiny_primary_config(pdir.path())).unwrap());
    create(&primary, "a").unwrap();
    create(&primary, "b").unwrap();

    let replica = AletheiaDB::with_unified_config(tiny_primary_config(rdir.path())).unwrap();
    replica
        .start_replication(
            Box::new(InProcessSource::new(Arc::clone(&primary))),
            fast_opts(),
        )
        .unwrap();
    wait_for_catch_up(&primary, &replica);
    replica.promote_to_primary().expect("promote");
    create(&replica, "promoted").unwrap();

    // A sibling replica at LSN 1 asks the promoted node.
    match fetch_entries_from_wal(&replica.wal, 1, 100) {
        Ok(FetchOutcome::Entries {
            entries, skipped, ..
        }) => {
            assert!(
                skipped.is_empty(),
                "replicated history was skipped: {skipped:?}"
            );
            assert!(entries.is_empty(), "the batch must not start past LSN 1");
        }
        Ok(FetchOutcome::ResyncRequired { .. }) => {}
        Err(e) => panic!("fetch failed: {e}"),
    }
}

/// Holes from an earlier life of a WAL are in the LSN space of the history
/// that the node replicates later. Promotion clears them.
#[test]
fn promotion_clears_holes_from_an_earlier_life() {
    let pdir = tempfile::tempdir().unwrap();
    let rdir = tempfile::tempdir().unwrap();
    let hole = {
        let old_primary =
            AletheiaDB::with_unified_config(tiny_primary_config(rdir.path())).unwrap();
        commit_past_a_hole(&old_primary, "old")
    };
    let primary =
        Arc::new(AletheiaDB::with_unified_config(tiny_primary_config(pdir.path())).unwrap());
    create(&primary, "new").unwrap();

    let replica = AletheiaDB::with_unified_config(tiny_primary_config(rdir.path())).unwrap();
    assert!(replica.wal.lsn_gap_is_settled(LSN(hole), LSN(hole + 1)));
    replica
        .start_replication(
            Box::new(InProcessSource::new(Arc::clone(&primary))),
            fast_opts(),
        )
        .unwrap();
    replica.promote_to_primary().expect("promote");
    assert!(!replica.wal.lsn_gap_is_settled(LSN(hole), LSN(hole + 1)));
}

fn durable_config(dir: &Path) -> AletheiaDBConfig {
    AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.join("wal"))
                .durability_mode(DurabilityMode::Synchronous)
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: dir.join("indexes"),
            load_on_startup: true,
            ..Default::default()
        })
        .build()
}
