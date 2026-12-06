//! Concurrency battle tests: snapshot isolation under contention.
//!
//! - Read-modify-write increments from many threads, retried on retriable
//!   errors, must never lose an update (first-committer-wins).
//! - Concurrent edge creation and cascade deletes must never leave an edge
//!   whose endpoint is gone (Issue #3416 contract).
//! - Every committed counter value is in the node's history exactly once.

use aletheiadb::core::id::NodeId;
use aletheiadb::core::property::PropertyMapBuilder;
use aletheiadb::{AletheiaDB, ReadOps, WriteOps};
use std::sync::Arc;
use std::thread;

fn counter(db: &AletheiaDB) -> NodeId {
    db.create_node("C", PropertyMapBuilder::new().insert("n", 0).build())
        .expect("counter")
}

fn read_n(node: &aletheiadb::Node) -> i64 {
    node.properties
        .get("n")
        .and_then(|v| v.as_int())
        .expect("n is an int")
}

/// Increment `id` once, retrying while the error is retriable.
fn increment(db: &AletheiaDB, id: NodeId) -> u32 {
    let mut retries = 0;
    loop {
        let result = db.write(|tx| {
            let n = read_n(&tx.get_node(id)?);
            tx.update_node(id, PropertyMapBuilder::new().insert("n", n + 1).build())
        });
        match result {
            Ok(()) => return retries,
            Err(e) if e.is_retriable() => {
                retries += 1;
                assert!(retries < 10_000, "livelock: {e}");
                thread::yield_now();
            }
            Err(e) => panic!("non-retriable error on increment: {e}"),
        }
    }
}

#[test]
fn concurrent_increments_lose_no_update() {
    const THREADS: usize = 8;
    const PER_THREAD: usize = 150;
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let id = counter(&db);
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let db = Arc::clone(&db);
            thread::spawn(move || (0..PER_THREAD).map(|_| increment(&db, id)).sum::<u32>())
        })
        .collect();
    let retries: u32 = handles.into_iter().map(|h| h.join().expect("thread")).sum();
    let total = (THREADS * PER_THREAD) as i64;
    assert_eq!(
        read_n(&db.get_node(id).expect("counter")),
        total,
        "lost updates ({retries} retries)"
    );

    // Each committed value appears in exactly one version.
    let history = db.get_node_history(id).expect("history");
    let mut values: Vec<i64> = history
        .versions
        .iter()
        .filter_map(|v| v.properties.get("n").and_then(|p| p.as_int()))
        .collect();
    values.sort_unstable();
    values.dedup();
    assert_eq!(values, (0..=total).collect::<Vec<_>>());
}

#[test]
fn concurrent_edge_creates_and_cascades_leave_no_dangling_edge() {
    const ROUNDS: usize = 40;
    for _ in 0..ROUNDS {
        let db = Arc::new(AletheiaDB::new().expect("db"));
        let hubs: Vec<NodeId> = (0..4)
            .map(|_| {
                db.create_node("H", PropertyMapBuilder::new().build())
                    .expect("hub")
            })
            .collect();
        let creators: Vec<_> = (0..3)
            .map(|t| {
                let db = Arc::clone(&db);
                let hubs = hubs.clone();
                thread::spawn(move || {
                    for i in 0..30 {
                        let s = hubs[(t + i) % hubs.len()];
                        let d = hubs[(t + i + 1) % hubs.len()];
                        let _ = db.write(|tx| {
                            tx.create_edge(s, d, "E", PropertyMapBuilder::new().build())
                        });
                    }
                })
            })
            .collect();
        let deleter = {
            let db = Arc::clone(&db);
            let hubs = hubs.clone();
            thread::spawn(move || {
                for h in hubs.iter().step_by(2) {
                    loop {
                        match db.write(|tx| tx.delete_node_cascade(*h)) {
                            Ok(()) => break,
                            Err(e) if e.is_retriable() => thread::yield_now(),
                            // A concurrent create_edge onto the hub aborts the
                            // cascade with a non-retriable write-skew error
                            // (Issue #3416); retrying sees the new edge.
                            Err(e) if e.to_string().contains("Write-skew") => {
                                thread::yield_now();
                            }
                            Err(e) => panic!("cascade failed: {e}"),
                        }
                    }
                }
            })
        };
        for h in creators {
            h.join().expect("creator");
        }
        deleter.join().expect("deleter");

        for h in &hubs {
            for e in db
                .get_outgoing_edges(*h)
                .into_iter()
                .chain(db.get_incoming_edges(*h))
            {
                let edge = db.get_edge(e).expect("listed edge exists");
                assert!(
                    db.get_node(edge.source).is_ok() && db.get_node(edge.target).is_ok(),
                    "dangling edge {e:?}: {} -> {}",
                    edge.source.as_u64(),
                    edge.target.as_u64()
                );
            }
        }
        for h in hubs.iter().step_by(2) {
            assert!(db.get_node(*h).is_err());
            assert!(
                db.get_outgoing_edges(*h).is_empty(),
                "deleted hub keeps out-edges"
            );
            assert!(
                db.get_incoming_edges(*h).is_empty(),
                "deleted hub keeps in-edges"
            );
        }
    }
}

/// A write transaction reads its snapshot, not `NotFound`, when another
/// transaction has committed a newer version of the entity since it began.
#[test]
fn write_transaction_reads_its_snapshot_after_a_concurrent_update() {
    let db = AletheiaDB::new().expect("db");
    let a = counter(&db);
    let b = counter(&db);
    let edge = db
        .create_edge(a, b, "E", PropertyMapBuilder::new().insert("n", 0).build())
        .expect("edge");

    let mut tx = db.write_transaction().expect("tx");
    db.write(|w| {
        w.update_node(a, PropertyMapBuilder::new().insert("n", 5).build())?;
        w.update_edge(edge, PropertyMapBuilder::new().insert("n", 5).build())
    })
    .expect("concurrent update");

    assert_eq!(read_n(&tx.get_node(a).expect("snapshot node")), 0);
    let e = tx.get_edge(edge).expect("snapshot edge");
    assert_eq!(e.properties.get("n").and_then(|v| v.as_int()), Some(0));
    // Writing on top of the stale read is a first-committer-wins conflict.
    tx.update_node(a, PropertyMapBuilder::new().insert("n", 1).build())
        .expect("stage");
    let err = tx.commit().expect_err("stale write must abort");
    assert!(err.is_retriable(), "conflict is retriable: {err}");
    assert_eq!(read_n(&db.get_node(a).expect("node")), 5);
}

/// Regression: a cascade whose snapshot precedes a concurrently committed
/// edge onto the node used to read that edge from the latest adjacency and
/// fail with `ValidTimeBeforeEntityCreation` (its tombstone would predate the
/// edge). It is the Issue #3416 write-skew and must report as one, so the
/// caller can retry from a fresh snapshot.
#[test]
fn cascade_over_edge_committed_after_snapshot_is_write_skew() {
    use aletheiadb::core::error::{Error, TransactionError};

    let db = AletheiaDB::new().expect("db");
    let a = db
        .create_node("H", PropertyMapBuilder::new().build())
        .expect("a");
    let b = db
        .create_node("H", PropertyMapBuilder::new().build())
        .expect("b");

    // Open the cascade first so its snapshot precedes the edge.
    let mut cascade = db.write_transaction().expect("cascade tx");
    // Let the wall clock move so the edge's creation time is strictly later
    // than the cascade's start (the case CI hit on macOS).
    thread::sleep(std::time::Duration::from_millis(2));
    db.write(|tx| tx.create_edge(a, b, "E", PropertyMapBuilder::new().build()))
        .expect("concurrent edge");

    let err = cascade
        .delete_node_cascade(b)
        .expect_err("the cascade's snapshot does not include the edge");
    assert!(
        matches!(
            err,
            Error::Transaction(TransactionError::ValidationFailed { ref reason })
                if reason.contains("Write-skew")
        ),
        "expected a write-skew ValidationFailed, got {err:?}"
    );
    drop(cascade);

    // A fresh cascade sees the edge and removes both.
    db.write(|tx| tx.delete_node_cascade(b)).expect("retry");
    assert!(db.get_outgoing_edges(a).is_empty());
}
