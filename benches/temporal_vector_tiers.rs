//! Commit latency and reopen time with the temporal vector index off, and with
//! 200 and 1,000 snapshots.
//!
//! Setup: `NODES` single-node write transactions, each adds one vector of
//! `DIMS` dimensions (cosine). Schedule `TransactionInterval(1)`,
//! `full_snapshot_interval = 32`, `KeepAll`. The snapshot count must not
//! change the commit time or the reopen time.
//!
//! The commit bench updates the vector of a fixed set of `NODES / 2` nodes,
//! so each mode measures the same node count.
//!
//! Environment overrides:
//! - `ALETHEIA_TIERS_BENCH_NODES` (default 3000)
//! - `ALETHEIA_TIERS_BENCH_DIMS` (default 1536)
//! - `ALETHEIA_TIERS_BENCH_DURABILITY`: `group` (default, as `open()`),
//!   `sync` or `async`. Fsync can hide the index cost; `async` shows it.

use std::path::Path;
use std::time::{Duration, Instant};

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::core::NodeId;
use aletheiadb::index::vector::temporal::{
    RetentionPolicy, SnapshotStrategy, SnapshotTierConfig, TemporalVectorConfig,
};
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::storage::wal::DurabilityMode;
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};

const PROPERTY: &str = "embedding";

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn nodes() -> usize {
    env_usize("ALETHEIA_TIERS_BENCH_NODES", 3000)
}

fn dims() -> usize {
    env_usize("ALETHEIA_TIERS_BENCH_DIMS", 1536)
}

/// `None` means no temporal index.
const MODES: [Option<usize>; 3] = [None, Some(200), Some(1000)];

fn label(mode: Option<usize>) -> String {
    mode.map_or_else(|| "off".to_string(), |n| n.to_string())
}

fn open(dir: &Path) -> AletheiaDB {
    let mut config = durable_config_for_data_dir(dir);
    match std::env::var("ALETHEIA_TIERS_BENCH_DURABILITY").as_deref() {
        Ok("sync") => config.wal.durability_mode = DurabilityMode::Synchronous,
        Ok("async") => {
            config.wal.durability_mode = DurabilityMode::Async {
                flush_interval_ms: 10,
            }
        }
        _ => {}
    }
    AletheiaDB::with_unified_config(config).expect("open")
}

fn vector(seed: usize, dims: usize) -> Vec<f32> {
    (0..dims)
        .map(|d| ((seed * 31 + d * 17) % 997) as f32 / 997.0 - 0.5)
        .collect()
}

fn write_one(db: &AletheiaDB, seed: usize, dims: usize) -> NodeId {
    db.create_node(
        "Episode",
        PropertyMapBuilder::new()
            .insert_vector(PROPERTY, &vector(seed, dims))
            .build(),
    )
    .expect("write")
}

fn update_one(db: &AletheiaDB, node: NodeId, seed: usize, dims: usize) {
    db.update_node_with_valid_time(
        node,
        PropertyMapBuilder::new()
            .insert_vector(PROPERTY, &vector(seed, dims))
            .build(),
        None,
    )
    .expect("update");
}

/// A database with `count` committed vectors, closed on return. Returns the
/// node ids.
fn prepare(dir: &Path, mode: Option<usize>, count: usize, dims: usize) -> Vec<NodeId> {
    let db = open(dir);
    let hnsw = HnswConfig::new(dims, DistanceMetric::Cosine);
    db.enable_vector_index(PROPERTY, hnsw.clone())
        .expect("vector index");
    if let Some(max_snapshots) = mode {
        db.enable_temporal_vector_index(
            PROPERTY,
            TemporalVectorConfig {
                snapshot_strategy: SnapshotStrategy::TransactionInterval(1),
                retention_policy: RetentionPolicy::KeepAll,
                max_snapshots,
                full_snapshot_interval: 32,
                hnsw_config: Some(hnsw),
            },
        )
        .expect("temporal index");
    }
    let nodes = (0..count).map(|seed| write_one(&db, seed, dims)).collect();
    db.persist_indexes().expect("persist");
    nodes
}

fn bench_commit(c: &mut Criterion) {
    let (nodes, dims) = (nodes(), dims());
    let mut group = c.benchmark_group("temporal_tiers/commit");
    group.sample_size(10);
    for mode in MODES {
        let dir = tempfile::tempdir().expect("tempdir");
        let ids = prepare(dir.path(), mode, nodes / 2, dims);
        let db = open(dir.path());
        let mut seed = nodes;
        group.bench_function(BenchmarkId::from_parameter(label(mode)), |b| {
            b.iter_custom(|iters| {
                let start = Instant::now();
                for _ in 0..iters {
                    update_one(&db, ids[seed % ids.len()], seed, dims);
                    seed += 1;
                }
                start.elapsed()
            });
        });
    }
    group.finish();
}

/// Wait until the background job has moved the rebuilt snapshots to disk.
fn wait_for_spill(db: &AletheiaDB) {
    let window = SnapshotTierConfig::default().recent_window;
    while db
        .temporal_vector_tier_stats(PROPERTY)
        .is_some_and(|s| s.recent_snapshots > window && s.spill_errors == 0)
    {
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn bench_reopen(c: &mut Criterion) {
    let (nodes, dims) = (nodes(), dims());
    let mut group = c.benchmark_group("temporal_tiers/reopen");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(20));
    for mode in MODES {
        let dir = tempfile::tempdir().expect("tempdir");
        prepare(dir.path(), mode, nodes, dims);
        group.bench_function(BenchmarkId::from_parameter(label(mode)), |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    let start = Instant::now();
                    let db = open(dir.path());
                    total += start.elapsed();
                    // Untimed: let the background spill of this open end,
                    // so it does not run during the next timed open.
                    wait_for_spill(&db);
                    drop(db);
                }
                total
            });
        });
    }
    group.finish();
}

criterion_group!(benches, bench_commit, bench_reopen);
criterion_main!(benches);
