//! Tests for a commit that returns an error after its writes are published
//! (Issue #4183).
//!
//! Such a transaction is visible to every reader. So the changefeed, the
//! unique constraints and the write quota must all treat it as applied.

use super::commit_test_hooks::fail_vector_notify_on_this_thread;
use crate::api::transaction::WriteOps;
use crate::config::durable_config_for_data_dir;
use crate::core::NodeId;
use crate::core::changefeed::{ChangeFeedQuery, ChangeRecord};
use crate::core::error::{Error, Result};
use crate::core::property::{PropertyMap, PropertyMapBuilder};
use crate::core::temporal::{TIMESTAMP_MAX, Timestamp};
use crate::core::tenant::TenantQuota;
use crate::storage::wal::group_commit::LockSite;
use crate::tenant::TenantManager;
use crate::{AletheiaDB, ChangeFilter};
use std::path::Path;

fn open(dir: &Path) -> AletheiaDB {
    AletheiaDB::with_unified_config(durable_config_for_data_dir(dir)).expect("open database")
}

/// Make the flush wait of the next GroupCommit transaction fail.
fn fail_next_flush_wait(db: &AletheiaDB) {
    db.wal
        .group_commit_coordinator()
        .expect("the durable config uses GroupCommit")
        .fail_next_acquisition_at_for_test(LockSite::WaitForFlush);
}

fn email(value: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("email", value).build()
}

fn with_vector() -> PropertyMap {
    PropertyMapBuilder::new()
        .insert_vector("embedding", &[1.0_f32, 0.0, 0.0])
        .build()
}

fn pull(db: &AletheiaDB, cursor: Option<String>) -> Vec<ChangeRecord> {
    let mut query = ChangeFeedQuery::new(Timestamp::from(0), TIMESTAMP_MAX, 100);
    query.cursor = cursor;
    db.list_changes(&query).expect("list changes").changes
}

fn cursors(records: &[ChangeRecord]) -> Vec<String> {
    records.iter().map(|r| r.cursor().encode()).collect()
}

/// Commit `failing`, which must return an error, then a healthy node. The live
/// feed must equal the full pull, and the resume token must cover all of it.
fn assert_feed_has_no_gap(db: &AletheiaDB, failing: impl FnOnce(&AletheiaDB) -> Result<()>) {
    let start = pull(db, None).len();
    let sub = db
        .subscribe_changes(ChangeFilter::all())
        .expect("subscribe");

    failing(db).expect_err("the injected failure must reach the caller");
    db.create_node("Later", PropertyMap::new())
        .expect("a later commit succeeds");

    let live = sub.poll();
    let full = pull(db, None);
    assert!(full.len() > start + 1, "the failed commit is visible");
    assert_eq!(cursors(&live), cursors(&full[start..]));
    assert!(pull(db, sub.resume_token()).is_empty());
    assert!(!sub.is_lagged());
}

#[test]
fn failed_flush_wait_is_delivered_to_subscribers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());

    assert_feed_has_no_gap(&db, |db| {
        fail_next_flush_wait(db);
        db.create_node("Visible", PropertyMap::new()).map(|_| ())
    });
}

/// Every record of the failed transaction is delivered: creates, updates and
/// the tombstone of a delete.
#[test]
fn failed_flush_wait_delivers_every_kind_of_change() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    let updated = db.create_node("Doc", email("a")).expect("create");
    let deleted = db.create_node("Doc", email("b")).expect("create");

    assert_feed_has_no_gap(&db, |db| {
        fail_next_flush_wait(db);
        db.write(|tx| {
            let created = tx.create_node("Doc", email("c"))?;
            tx.create_edge(updated, created, "LINKS", PropertyMap::new())?;
            tx.update_node(updated, email("d"))?;
            tx.delete_node(deleted)?;
            Ok::<_, Error>(())
        })
    });
}

#[test]
fn failed_vector_notify_is_delivered_to_subscribers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());

    assert_feed_has_no_gap(&db, |db| {
        fail_vector_notify_on_this_thread();
        db.create_node("Visible", with_vector()).map(|_| ())
    });
}

/// When both steps fail, the caller gets the flush error: it is the one that
/// says that durability is UNKNOWN.
#[test]
fn flush_error_wins_over_vector_notify_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());

    fail_next_flush_wait(&db);
    fail_vector_notify_on_this_thread();
    let err = db
        .create_node("Visible", with_vector())
        .expect_err("both injected failures are armed");
    assert!(
        err.to_string().contains("durability status is UNKNOWN"),
        "{err}"
    );
}

/// The visible node keeps its unique key, and the key that the failed update
/// replaced is free.
#[test]
fn failed_flush_wait_keeps_unique_constraints_in_line() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open(dir.path());
    db.unique_constraint("User", "email")
        .enable()
        .expect("enable the constraint");
    let user: NodeId = db.create_node("User", email("old")).expect("create");

    fail_next_flush_wait(&db);
    db.create_node("User", email("taken"))
        .expect_err("the injected wait failure must fail");
    let duplicate = db
        .create_node("User", email("taken"))
        .expect_err("a visible node holds this key");
    assert!(matches!(duplicate, Error::Constraint(_)), "{duplicate}");

    fail_next_flush_wait(&db);
    db.write(|tx| tx.update_node(user, email("new")))
        .expect_err("the injected wait failure must fail");
    db.create_node("User", email("new"))
        .expect_err("the updated node holds this key");
    db.create_node("User", email("old"))
        .expect("no visible node holds the old key");
}

/// The visible node still uses the quota that the commit reserved.
#[test]
fn failure_after_publish_keeps_the_quota_reservation() {
    let manager = TenantManager::new_ephemeral();
    let tenant = manager
        .create_tenant("t", TenantQuota::unlimited().with_max_nodes(1))
        .expect("create tenant");

    fail_vector_notify_on_this_thread();
    tenant
        .create_node("Doc", with_vector())
        .expect_err("the injected notify failure must fail");

    assert_eq!(tenant.db().node_count(), 1, "the node is visible");
    assert_eq!(tenant.usage().node_count, 1);
    tenant
        .create_node("Doc", PropertyMap::new())
        .expect_err("the quota is full");
}
