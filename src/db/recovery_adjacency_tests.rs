//! Recovery and background adjacency maintenance (Issue #3850).
//!
//! Recovery holds the background worker while it replays the WAL. Then it
//! compacts once on the thread that calls `open()` ("settle"). Before this
//! change, the worker could compact a half-replayed index each time replay
//! paused for one tick. The number of these compactions changed with timing,
//! so the work of `open()` was not repeatable.

use crate::AletheiaDB;
use crate::config::{AletheiaDBConfig, WalConfigBuilder};
use crate::core::id::{EdgeId, NodeId};
use crate::core::property::PropertyMapBuilder;
use crate::index::adjacency_maintenance::{
    AdjacencyMaintenanceConfig, disabled_by_env, test_hooks,
};
use crate::storage::index_persistence::PersistenceConfig;
use crate::storage::index_persistence::formats::{
    GraphPersistencePolicy, PersistencePolicies, StringPersistencePolicy,
    TemporalPersistencePolicy, VectorPersistencePolicy,
};
use crate::storage::wal::DurabilityMode;
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Nodes in the checkpoint. Each node gets `OUT_DEGREE` edges.
const BASE_NODES: usize = 200;
/// Nodes after the checkpoint. Each node gets `OUT_DEGREE` edges.
const TAIL_NODES: usize = 100;
const OUT_DEGREE: usize = 4;
/// Base edges deleted after the checkpoint (tombstones for replay).
const DELETED_BASE_EDGES: usize = 10;

/// Policies that never persist on their own, so the leaked "crashed"
/// database cannot change the on-disk state after the crash.
fn inert_policies() -> PersistencePolicies {
    PersistencePolicies {
        vector: VectorPersistencePolicy {
            mutation_threshold: u32::MAX,
            time_interval_secs: u32::MAX,
        },
        graph: GraphPersistencePolicy {
            on_adjacency_rebuild: false,
            mutation_threshold: u32::MAX,
            time_interval_secs: u32::MAX,
        },
        temporal: TemporalPersistencePolicy {
            version_threshold: u32::MAX,
            anchor_threshold: u32::MAX,
            time_interval_secs: u32::MAX,
        },
        strings: StringPersistencePolicy {
            new_strings_threshold: u32::MAX,
            time_interval_secs: u32::MAX,
        },
    }
}

/// Durable config. `index_persistence: false` gives the WAL-only branch.
fn config(
    dir: &Path,
    adjacency: AdjacencyMaintenanceConfig,
    index_persistence: bool,
) -> AletheiaDBConfig {
    AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.join("wal"))
                .durability_mode(DurabilityMode::Synchronous)
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: index_persistence,
            data_dir: dir.join("indexes"),
            load_on_startup: index_persistence,
            policies: inert_policies(),
            use_mmap: false,
            ..Default::default()
        })
        .adjacency(adjacency)
        .build()
}

fn make_nodes(db: &AletheiaDB, count: usize, prefix: &str) -> Vec<NodeId> {
    (0..count)
        .map(|i| {
            let props = PropertyMapBuilder::new()
                .insert("name", format!("{prefix}{i}"))
                .build();
            db.create_node("Person", props).expect("create_node")
        })
        .collect()
}

fn make_edges(db: &AletheiaDB, sources: &[NodeId], targets: &[NodeId]) -> Vec<EdgeId> {
    let mut edges = Vec::with_capacity(sources.len() * OUT_DEGREE);
    for (i, &source) in sources.iter().enumerate() {
        for j in 0..OUT_DEGREE {
            let target = targets[(i + j + 1) % targets.len()];
            let edge = db
                .create_edge(source, target, "KNOWS", PropertyMapBuilder::new().build())
                .expect("create_edge");
            edges.push(edge);
        }
    }
    edges
}

/// Write the base graph, a checkpoint (if `index_persistence`), and a WAL
/// tail of new edges and deleted base edges. Then "crash" (skip `Drop`).
fn write_fixture(dir: &Path, index_persistence: bool) {
    let db = AletheiaDB::with_unified_config(config(
        dir,
        AdjacencyMaintenanceConfig::disabled(),
        index_persistence,
    ))
    .expect("open fixture db");
    let base = make_nodes(&db, BASE_NODES, "Base");
    let base_edges = make_edges(&db, &base, &base);
    if index_persistence {
        db.persist_indexes().expect("checkpoint");
    }

    let tail = make_nodes(&db, TAIL_NODES, "Tail");
    let mut all = base;
    all.extend(tail.iter().copied());
    make_edges(&db, &tail, &all);
    for &edge in base_edges.iter().take(DELETED_BASE_EDGES) {
        db.delete_edge_with_valid_time(edge, None)
            .expect("delete_edge");
    }

    // Crash: `Drop` would write a final checkpoint and remove the WAL tail.
    // The leak (one WAL and its threads per test) is intentional.
    db.simulate_crash();
}

/// The most eager worker policy: every tick is a chance to compact.
fn eager() -> AdjacencyMaintenanceConfig {
    AdjacencyMaintenanceConfig::default()
        .with_tick_interval_ms(1)
        .with_idle_tick_interval_ms(1)
        .with_quiet_ticks(1)
        .with_min_compaction_interval_ms(0)
        .with_quiescent_amortization(0)
}

/// A worker policy that does not tick during a test.
fn slow_worker() -> AdjacencyMaintenanceConfig {
    AdjacencyMaintenanceConfig::default()
        .with_tick_interval_ms(60_000)
        .with_idle_tick_interval_ms(60_000)
}

fn reopen(
    dir: &Path,
    adjacency: AdjacencyMaintenanceConfig,
    index_persistence: bool,
) -> AletheiaDB {
    AletheiaDB::with_unified_config(config(dir, adjacency, index_persistence))
        .expect("reopen: replay WAL tail")
}

/// Live edges after recovery.
const LIVE_EDGES: usize = (BASE_NODES + TAIL_NODES) * OUT_DEGREE - DELETED_BASE_EDGES;

/// The fixture must leave work for replay, or the other tests prove nothing.
#[test]
#[serial_test::serial(adjacency_recovery)]
fn fixture_leaves_a_wal_tail_in_the_delta() {
    let tmp = TempDir::new().expect("tempdir");
    write_fixture(tmp.path(), true);

    let db = reopen(tmp.path(), AdjacencyMaintenanceConfig::disabled(), true);
    let stats = db.adjacency_stats();
    assert_eq!(stats.outgoing.frozen_edges, BASE_NODES * OUT_DEGREE);
    assert_eq!(
        stats.outgoing.delta_edges,
        TAIL_NODES * OUT_DEGREE,
        "replayed tail must be in the delta: {stats:?}"
    );
    assert_eq!(stats.outgoing.tombstones, DELETED_BASE_EDGES);
}

/// With maintenance off, recovery must not compact (the opt-out holds).
#[test]
#[serial_test::serial(adjacency_recovery)]
fn recovery_does_not_settle_when_maintenance_is_disabled() {
    let tmp = TempDir::new().expect("tempdir");
    write_fixture(tmp.path(), true);

    let db = reopen(tmp.path(), AdjacencyMaintenanceConfig::disabled(), true);
    assert!(!db.adjacency_stats().is_fully_compacted());
}

/// Recovery compacts once on the calling thread, also when the worker is
/// slow. Tombstones replayed from the WAL are applied too.
#[test]
#[serial_test::serial(adjacency_recovery)]
fn recovery_settles_adjacency_before_open_returns() {
    if disabled_by_env() {
        return;
    }
    let tmp = TempDir::new().expect("tempdir");
    write_fixture(tmp.path(), true);

    let db = reopen(tmp.path(), slow_worker(), true);
    let stats = db.adjacency_stats();
    assert!(stats.is_fully_compacted(), "not settled: {stats:?}");
    assert_eq!(stats.outgoing.frozen_edges, LIVE_EDGES);
    assert_eq!(stats.incoming.frozen_edges, LIVE_EDGES);
    assert_eq!(db.current.background_compaction_counts(), (0, 0));
}

/// Replay must run under the hold, and the worker must not compact during
/// recovery, even with the most eager policy.
#[test]
#[serial_test::serial(adjacency_recovery)]
fn the_worker_does_not_compact_during_recovery() {
    if disabled_by_env() {
        return;
    }
    let tmp = TempDir::new().expect("tempdir");
    write_fixture(tmp.path(), true);

    let _ = test_hooks::take_settle_held();
    let db = reopen(tmp.path(), eager(), true);
    assert_eq!(
        test_hooks::take_settle_held(),
        Some(true),
        "replay must end with both indexes held"
    );
    assert_eq!(
        db.current.background_compaction_counts(),
        (0, 0),
        "the worker compacted during recovery"
    );
    assert!(db.adjacency_stats().is_fully_compacted());
}

/// The WAL-only branch (no index persistence) also holds and settles.
#[test]
#[serial_test::serial(adjacency_recovery)]
fn wal_only_recovery_holds_and_settles() {
    if disabled_by_env() {
        return;
    }
    let tmp = TempDir::new().expect("tempdir");
    write_fixture(tmp.path(), false);

    let _ = test_hooks::take_settle_held();
    let db = reopen(tmp.path(), eager(), false);
    assert_eq!(test_hooks::take_settle_held(), Some(true));
    assert_eq!(db.current.background_compaction_counts(), (0, 0));
    let stats = db.adjacency_stats();
    assert!(stats.is_fully_compacted(), "not settled: {stats:?}");
    assert_eq!(stats.outgoing.frozen_edges, LIVE_EDGES);
}

/// Recovery must release its hold: new writes after `open()` get compacted
/// by the worker again.
#[test]
#[serial_test::serial(adjacency_recovery)]
fn the_worker_resumes_after_recovery() {
    if disabled_by_env() {
        return;
    }
    let tmp = TempDir::new().expect("tempdir");
    write_fixture(tmp.path(), true);

    let db = reopen(tmp.path(), eager(), true);
    let fresh = make_nodes(&db, 2, "Fresh");
    db.create_edge(
        fresh[0],
        fresh[1],
        "KNOWS",
        PropertyMapBuilder::new().build(),
    )
    .expect("create_edge");

    // The worker counts a compaction after it publishes the compacted index,
    // so the counts can lag behind `is_fully_compacted`: wait for both.
    let resumed = || {
        let (out, inc) = db.current.background_compaction_counts();
        db.adjacency_stats().is_fully_compacted() && out >= 1 && inc >= 1
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while !resumed() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        resumed(),
        "the worker did not resume: {:?}, counts: {:?}",
        db.adjacency_stats(),
        db.current.background_compaction_counts()
    );
}
