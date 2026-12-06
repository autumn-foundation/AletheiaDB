use crate::AletheiaDB;
use crate::api::transaction::{ReadOps, WriteOps};
use crate::core::property::PropertyValue;
use crate::properties;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// End-to-end cover for the invariant the lock-free snapshot path rests on:
/// a commit becomes *visible* (MVCC `commit_ts < snapshot_ts`) only once its
/// writes are actually readable.
///
/// Committers publish visibility after `finalize_current_commit_timestamps`.
/// Publish it any earlier -- or infer "in flight" wrongly in
/// [`crate::core::commit_clock`] -- and a reader is handed a snapshot past a
/// commit whose node is still absent from current storage, so this read
/// fails to find a node it has already been told it can see.
///
/// Each writer commit creates one node and records its id only after the
/// commit returns, so every id a reader picks up is, by construction,
/// already committed: a `NodeNotFound` here is the anomaly, not a race in
/// the test.
#[test]
fn a_visible_commit_is_always_readable() {
    let db = Arc::new(AletheiaDB::new().expect("db"));
    let stop = Arc::new(AtomicBool::new(false));
    let published = Arc::new(AtomicU64::new(0));
    let ids: Arc<dashmap::DashMap<u64, u64>> = Arc::new(dashmap::DashMap::new());

    let writer = {
        let db = Arc::clone(&db);
        let stop = Arc::clone(&stop);
        let published = Arc::clone(&published);
        let ids = Arc::clone(&ids);
        std::thread::spawn(move || {
            let mut seq = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let mut tx = db.write_transaction().expect("tx");
                let id = tx
                    .create_node("Seq", properties! { "seq" => seq as i64 })
                    .expect("create");
                tx.commit().expect("commit");
                // Only after commit returns: from here the node is
                // unambiguously committed, so any reader that can see this
                // slot must be able to read the node.
                ids.insert(seq, id.as_u64());
                published.store(seq + 1, Ordering::Release);
                seq += 1;
            }
            seq
        })
    };

    let readers: Vec<_> = (0..3)
        .map(|_| {
            let db = Arc::clone(&db);
            let stop = Arc::clone(&stop);
            let published = Arc::clone(&published);
            let ids = Arc::clone(&ids);
            std::thread::spawn(move || {
                let mut checked = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let count = published.load(Ordering::Acquire);
                    if count == 0 {
                        continue;
                    }
                    let tx = db.read_transaction().expect("read tx");
                    // Every already-published node must be readable at this
                    // snapshot -- including the newest, which is exactly the
                    // one an unpublished-but-visible commit would lose.
                    for seq in count.saturating_sub(8)..count {
                        let Some(id) = ids.get(&seq).map(|e| *e.value()) else {
                            continue;
                        };
                        let node = tx
                            .get_node(crate::core::id::NodeId::new(id).expect("id"))
                            .unwrap_or_else(|e| {
                                panic!(
                                    "committed node seq={seq} id={id} was visible to the \
                                         snapshot but could not be read: {e}"
                                )
                            });
                        assert_eq!(
                            node.properties.get("seq"),
                            Some(&PropertyValue::Int(seq as i64)),
                            "node seq={seq} came back with the wrong contents"
                        );
                        checked += 1;
                    }
                }
                checked
            })
        })
        .collect();

    std::thread::sleep(std::time::Duration::from_millis(500));
    stop.store(true, Ordering::Relaxed);

    let commits = writer.join().expect("writer");
    let checked: u64 = readers.into_iter().map(|r| r.join().expect("reader")).sum();

    assert!(commits > 0, "writer made no progress");
    assert!(
        checked > 0,
        "readers verified nothing, so the test proved nothing"
    );
}
