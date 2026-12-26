//! A temporal vector snapshot shows whole commits (Issue #4227).
//!
//! A commit that makes a history anchor also makes a vector snapshot. That
//! snapshot must hold every vector of the commit, not the state from before
//! the commit or from the middle of it.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aletheiadb::api::transaction::WriteOps;
use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::temporal::{TIMESTAMP_MAX, TimeRange, Timestamp};
use aletheiadb::index::vector::temporal::{SnapshotStrategy, TemporalVectorConfig};
use aletheiadb::{
    AletheiaDB, DistanceMetric, DurabilityMode, Error, HnswConfig, InProcessSource, NodeId,
    PropertyMap, PropertyMapBuilder, ReplicationOptions,
};

const EMBEDDING: &str = "embedding";

/// Node to the first component of its vector.
type State = BTreeMap<NodeId, f32>;

fn props(x: f32) -> PropertyMap {
    PropertyMapBuilder::new()
        .insert_vector(EMBEDDING, &[x, 1.0, 0.5])
        .build()
}

fn enable(db: &AletheiaDB, interval: usize) {
    let hnsw = HnswConfig::new(3, DistanceMetric::Cosine);
    db.enable_vector_index(EMBEDDING, hnsw.clone()).unwrap();
    let mut config = TemporalVectorConfig::default_with_hnsw(hnsw);
    config.snapshot_strategy = SnapshotStrategy::TransactionInterval(interval);
    db.enable_temporal_vector_index(EMBEDDING, config).unwrap();
}

fn db_with_interval(interval: usize) -> AletheiaDB {
    let db = AletheiaDB::new().unwrap();
    enable(&db, interval);
    db
}

/// The snapshots that hold at least one of `nodes`, by snapshot time.
fn snapshots(db: &AletheiaDB, nodes: &[NodeId]) -> BTreeMap<Timestamp, State> {
    let all = TimeRange::new(Timestamp::from(0), TIMESTAMP_MAX).unwrap();
    let mut out: BTreeMap<Timestamp, State> = BTreeMap::new();
    for &node in nodes {
        for (at, vector) in db.semantic_evolution_in(EMBEDDING, node, all).unwrap() {
            out.entry(at).or_default().insert(node, vector[0]);
        }
    }
    out
}

fn commit_time(db: &AletheiaDB, node: NodeId) -> Timestamp {
    let history = db.get_node_history(node).unwrap();
    history
        .versions
        .iter()
        .map(|v| v.temporal.transaction_time().start())
        .max()
        .unwrap()
}

#[test]
fn each_update_shows_at_its_own_commit_time() {
    let db = db_with_interval(1);
    let id = db.create_node("D", props(0.0)).unwrap();
    for i in 0..14u8 {
        let x = 10.0 + f32::from(i);
        db.write(|tx| tx.update_node(id, props(x))).unwrap();

        let (at, newest) = snapshots(&db, &[id]).pop_last().unwrap();
        assert_eq!(at, commit_time(&db, id), "update {i}");
        assert_eq!(newest[&id], x, "update {i}");
    }
}

/// Runs 200 commits of one to five creates, updates and deletes. A snapshot
/// that a commit makes must be the state after that commit.
fn snapshots_match_the_model(interval: usize) {
    let db = db_with_interval(interval);
    let mut rng = 0x4227_u64;
    let mut next = |n: usize| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        usize::try_from(rng % n as u64).unwrap()
    };

    let mut all: Vec<NodeId> = Vec::new();
    let mut model = State::new();
    let mut expected: BTreeMap<Timestamp, State> = BTreeMap::new();
    let mut value = 0.0;
    for commit in 0..200 {
        let mut after = model.clone();
        let created = db
            .write(|tx| {
                let mut created = Vec::new();
                // Each node takes at most one write in a commit.
                let mut free: Vec<NodeId> = model.keys().copied().collect();
                for _ in 0..=next(5) {
                    value += 1.0;
                    let action = next(10);
                    if free.len() < 2 || action < 2 {
                        let id = tx.create_node("D", props(value))?;
                        after.insert(id, value);
                        created.push(id);
                        continue;
                    }
                    let id = free.swap_remove(next(free.len()));
                    if action == 2 {
                        tx.delete_node(id)?;
                        after.remove(&id);
                    } else {
                        tx.update_node(id, props(value))?;
                        after.insert(id, value);
                    }
                }
                Ok::<_, Error>(created)
            })
            .unwrap();
        all.extend(created);
        model = after;

        let now = snapshots(&db, &all);
        let new: Vec<_> = now.keys().filter(|t| !expected.contains_key(t)).collect();
        assert!(
            new.len() <= 1,
            "commit {commit} made {} snapshots",
            new.len()
        );
        if let Some(at) = new.first() {
            expected.insert(**at, model.clone());
        }
        assert_eq!(now, expected, "commit {commit}");
    }
    assert!(expected.len() > 20, "only {} snapshots", expected.len());
}

#[test]
fn snapshots_hold_whole_commits_with_one_snapshot_per_commit() {
    snapshots_match_the_model(1);
}

#[test]
fn snapshots_hold_whole_commits_with_the_default_interval() {
    snapshots_match_the_model(10);
}

/// A commit with no vector still makes a snapshot if it makes an anchor.
#[test]
fn an_anchor_without_a_vector_still_makes_a_snapshot() {
    let db = db_with_interval(1_000);
    let id = db.create_node("D", props(0.0)).unwrap();
    db.write(|tx| tx.update_node(id, props(7.0))).unwrap();
    assert_eq!(snapshots(&db, &[id]).len(), 1, "an update is a delta");

    let plain = PropertyMapBuilder::new().insert("name", "n").build();
    let other = db.create_node("Plain", plain).unwrap();

    let (at, newest) = snapshots(&db, &[id]).pop_last().unwrap();
    assert_eq!(at, commit_time(&db, other));
    assert_eq!(newest[&id], 7.0);
}

/// A replica makes its snapshots at the same commits, with the same vectors.
#[test]
fn a_replica_makes_whole_commit_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let wal = WalConfigBuilder::new()
        .wal_dir(dir.path().join("wal"))
        .durability_mode(DurabilityMode::Synchronous)
        .build();
    let config = AletheiaDBConfig::builder().wal(wal).build();
    let primary = Arc::new(AletheiaDB::with_unified_config(config).unwrap());
    // Only anchors make snapshots.
    enable(&primary, 1_000);

    let mut nodes = Vec::new();
    for _ in 0..3 {
        nodes.push(primary.create_node("D", props(0.0)).unwrap());
    }
    let mut written: BTreeMap<Timestamp, f32> = BTreeMap::new();
    for i in 1..=12u8 {
        primary
            .write(|tx| {
                for &id in &nodes {
                    tx.update_node(id, props(f32::from(i)))?;
                }
                Ok::<_, Error>(())
            })
            .unwrap();
        written.insert(commit_time(&primary, nodes[0]), f32::from(i));
    }

    let replica = AletheiaDB::new().unwrap();
    enable(&replica, 1_000);
    let options = ReplicationOptions {
        poll_interval: Duration::from_millis(5),
        ..Default::default()
    };
    replica
        .start_replication(
            Box::new(InProcessSource::new(Arc::clone(&primary))),
            options,
        )
        .unwrap();

    let expected = snapshots(&primary, &nodes);
    assert!(expected.len() > nodes.len(), "no update made an anchor");
    for (at, state) in expected.iter().skip(nodes.len()) {
        let x = written[at];
        assert!(state.values().all(|v| *v == x), "wrote {x}: {state:?}");
    }

    let deadline = Instant::now() + Duration::from_secs(30);
    let last = commit_time(&primary, nodes[2]);
    while replica.get_node_history(nodes[2]).is_err() || commit_time(&replica, nodes[2]) < last {
        assert!(Instant::now() < deadline, "the replica did not catch up");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(snapshots(&replica, &nodes), expected);
}
