//! The changefeed on a read replica (Issue #4184).
//!
//! A subscription's resume token must not skip a replicated commit, and the
//! applier must deliver each commit it applies to live subscribers.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use aletheiadb::api::transaction::WriteOps;
use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::changefeed::{ChangeFeedQuery, ChangeRecord, ChangeType, EntityKind};
use aletheiadb::core::error::Result;
use aletheiadb::core::temporal::{TIMESTAMP_MAX, Timestamp, time};
use aletheiadb::{
    AletheiaDB, ChangeFilter, DurabilityMode, Error, FetchOutcome, InProcessSource, PropertyMap,
    PropertyMapBuilder, ReplicationOptions, ReplicationSource, Subscription,
};

const TIMEOUT: Duration = Duration::from_secs(30);

fn props(name: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("name", name).build()
}

fn primary() -> (tempfile::TempDir, Arc<AletheiaDB>) {
    let dir = tempfile::tempdir().unwrap();
    let wal = WalConfigBuilder::new()
        .wal_dir(dir.path().join("wal"))
        .durability_mode(DurabilityMode::Synchronous)
        .build();
    let config = AletheiaDBConfig::builder().wal(wal).build();
    let db = AletheiaDB::with_unified_config(config).unwrap();
    (dir, Arc::new(db))
}

fn opts() -> ReplicationOptions {
    ReplicationOptions {
        poll_interval: Duration::from_millis(5),
        ..Default::default()
    }
}

/// A source that sends nothing while `paused` is set.
struct PausableSource {
    inner: InProcessSource,
    paused: Arc<AtomicBool>,
}

impl ReplicationSource for PausableSource {
    fn fetch_entries(&mut self, from_lsn: u64, max_entries: usize) -> Result<FetchOutcome> {
        let max = if self.paused.load(Ordering::Acquire) {
            0
        } else {
            max_entries
        };
        self.inner.fetch_entries(from_lsn, max)
    }

    fn fetch_snapshot(&mut self, dest: &Path) -> Result<u64> {
        self.inner.fetch_snapshot(dest)
    }
}

fn replicate(primary: &Arc<AletheiaDB>, replica: &AletheiaDB) -> Arc<AtomicBool> {
    let paused = Arc::new(AtomicBool::new(false));
    let source = PausableSource {
        inner: InProcessSource::new(Arc::clone(primary)),
        paused: Arc::clone(&paused),
    };
    replica.start_replication(Box::new(source), opts()).unwrap();
    paused
}

fn pull(db: &AletheiaDB, cursor: Option<String>) -> Vec<ChangeRecord> {
    let mut query = ChangeFeedQuery::new(Timestamp::from(0), TIMESTAMP_MAX, 1_000_000);
    query.cursor = cursor;
    db.list_changes(&query).unwrap().changes
}

/// What identifies each change, in feed order. The transaction end is left out: a
/// later write closes it after the live delivery.
fn keys(records: &[ChangeRecord]) -> Vec<(Timestamp, EntityKind, u64, u64, ChangeType)> {
    records
        .iter()
        .map(|r| {
            let committed = r.transaction_time_range.start();
            (committed, r.kind, r.entity_id, r.version_id, r.change_type)
        })
        .collect()
}

/// Drain `sub` until it has delivered `count` changes.
fn recv_n(sub: &Subscription, count: usize) -> Vec<ChangeRecord> {
    let deadline = Instant::now() + TIMEOUT;
    let mut got = Vec::new();
    while got.len() < count {
        assert!(
            Instant::now() < deadline,
            "{} of {count} delivered",
            got.len()
        );
        got.extend(sub.recv_timeout(Duration::from_millis(50)).unwrap());
    }
    got
}

fn wait_for_changes(db: &AletheiaDB, count: usize) {
    let deadline = Instant::now() + TIMEOUT;
    while pull(db, None).len() < count {
        assert!(Instant::now() < deadline, "the replica did not catch up");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Subscribe when live delivery is past all that the replica holds.
///
/// A replicated commit is visible before it is delivered. A subscriber that
/// comes between the two gets the commit live, as it should.
fn subscribe_after_delivery(db: &AletheiaDB) -> Subscription {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let sub = db.subscribe_changes(ChangeFilter::all()).unwrap();
        if pull(db, sub.resume_token()).is_empty() {
            return sub;
        }
        assert!(Instant::now() < deadline, "delivery did not catch up");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The primary commits, then the replica serves a read (which moves its clock
/// past that commit), then a client subscribes, then the commit arrives.
#[test]
fn token_does_not_skip_a_commit_that_arrives_after_the_subscribe() {
    let (_dir, primary) = primary();
    let replica = AletheiaDB::new().unwrap();
    primary.create_node("Person", props("before")).unwrap();
    let paused = replicate(&primary, &replica);
    wait_for_changes(&replica, 1);

    paused.store(true, Ordering::Release);
    // Let a fetch that started before the pause finish.
    std::thread::sleep(Duration::from_millis(100));
    let late = primary.create_node("Person", props("late")).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let _ = replica.read_transaction().unwrap();

    let sub = replica.subscribe_changes(ChangeFilter::all()).unwrap();
    let token = sub.resume_token();
    assert!(token.is_some());
    assert!(
        pull(&replica, token.clone()).is_empty(),
        "the token covers what is applied"
    );
    paused.store(false, Ordering::Release);

    let live = recv_n(&sub, 1);
    assert_eq!(live[0].entity_id, late.as_u64());
    assert_eq!(
        live,
        pull(&replica, token),
        "the live and pull feeds agree on the late commit"
    );
}

/// The catch-up loop of `docs/guides/reacting-to-change.md`, on a replica that
/// also serves reads.
#[test]
fn catch_up_loop_sees_every_replicated_commit() {
    const COMMITS: usize = 300;
    let (_dir, primary) = primary();
    let replica = AletheiaDB::new().unwrap();
    replicate(&primary, &replica);

    let writer = {
        let primary = Arc::clone(&primary);
        std::thread::spawn(move || {
            for i in 0..COMMITS {
                primary.create_node("W", props(&i.to_string())).unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
        })
    };

    let mut seen = BTreeSet::new();
    let mut resume = None;
    let deadline = Instant::now() + TIMEOUT;
    // Every token comes from a subscription, so one skipped commit is lost.
    while seen.len() < COMMITS && Instant::now() < deadline {
        let _ = replica.read_transaction().unwrap();
        let sub = replica.subscribe_changes(ChangeFilter::all()).unwrap();
        let next = sub.resume_token();
        let missed = pull(&replica, resume.take());
        seen.extend(missed.iter().map(|r| r.version_id));
        let live = sub.recv_timeout(Duration::from_millis(5)).unwrap();
        seen.extend(live.iter().map(|r| r.version_id));
        resume = if live.is_empty() {
            next
        } else {
            sub.resume_token()
        };
    }
    writer.join().unwrap();
    assert_eq!(seen.len(), COMMITS);
}

/// Creates, updates, a backfill, an edge, a multi-operation transaction, and
/// deletes: the live feed is the pull feed, in the same order.
#[test]
fn live_feed_equals_the_pull_feed() {
    let (_dir, primary) = primary();
    let replica = AletheiaDB::new().unwrap();
    replicate(&primary, &replica);
    let sub = replica.subscribe_changes(ChangeFilter::all()).unwrap();
    let token = sub.resume_token();

    let a = primary.create_node("Person", props("a")).unwrap();
    let between = time::now();
    let b = primary.create_node("Person", props("b")).unwrap();
    primary
        .create_edge(a, b, "KNOWS", PropertyMap::new())
        .unwrap();
    primary
        .write(|tx| {
            tx.update_node(a, props("a2"))?;
            tx.create_node("Person", props("c"))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    // Both writes append structural versions, which neither feed reports.
    for valid_from in [None, Some(between)] {
        primary
            .write(|tx| tx.update_node_with_valid_time(a, props("a3"), valid_from))
            .unwrap();
    }
    primary.write(|tx| tx.delete_node_cascade(b)).unwrap();

    let expected = pull(&primary, None);
    assert!(
        expected
            .iter()
            .any(|r| r.change_type == ChangeType::Deleted)
    );
    let live = keys(&recv_n(&sub, expected.len()));
    assert_eq!(live, keys(&pull(&replica, token)));
    assert_eq!(live, keys(&expected), "same order as on the primary");
}

/// A restarted applier fetches entries that the replica already holds. It must
/// not deliver them again, and its first token must cover them.
#[test]
fn restarted_replication_does_not_deliver_old_commits_again() {
    let (_dir, primary) = primary();
    let replica = AletheiaDB::new().unwrap();
    for i in 0..5 {
        primary.create_node("Old", props(&i.to_string())).unwrap();
    }
    replicate(&primary, &replica);
    wait_for_changes(&replica, 5);

    let before = subscribe_after_delivery(&replica);
    replicate(&primary, &replica);
    let after = replica.subscribe_changes(ChangeFilter::all()).unwrap();
    assert!(pull(&replica, after.resume_token()).is_empty());

    let new = primary.create_node("New", props("new")).unwrap();
    for sub in [&before, &after] {
        let live = recv_n(sub, 1);
        let ids: Vec<u64> = live.iter().map(|r| r.entity_id).collect();
        assert_eq!(ids, [new.as_u64()]);
    }
}

/// A subscription made on the replica keeps working after promotion.
#[test]
fn subscription_survives_promotion() {
    let (_dir, primary) = primary();
    let replica = AletheiaDB::new().unwrap();
    replicate(&primary, &replica);
    let sub = replica.subscribe_changes(ChangeFilter::all()).unwrap();
    primary.create_node("Person", props("replicated")).unwrap();
    recv_n(&sub, 1);

    replica.promote_to_primary().unwrap();
    let late_sub = replica.subscribe_changes(ChangeFilter::all()).unwrap();
    let local = replica.create_node("Person", props("local")).unwrap();
    for sub in [&sub, &late_sub] {
        assert_eq!(recv_n(sub, 1)[0].entity_id, local.as_u64());
    }
}
