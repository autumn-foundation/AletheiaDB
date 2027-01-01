//! Benchmarks for index saves (ADR-0091).
//!
//! `index_save/<layout>/<nodes>`: one `persist_indexes()` after 100 updates.
//! With `incremental`, the time depends on the changes. With `full`, it grows
//! with the nodes and their history.
//!
//! ```bash
//! cargo bench --bench incremental_saves
//! ```

mod common;

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::core::id::NodeId;
use aletheiadb::{AletheiaDB, PropertyMap, PropertyMapBuilder, WriteOps};
use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use tempfile::TempDir;

const CHANGES: usize = 100;

fn properties(node: usize, revision: usize) -> PropertyMap {
    PropertyMapBuilder::new()
        .insert("path", format!("src/file_{node}.rs"))
        .insert("revision", revision as i64)
        .build()
}

/// A saved database with `count` nodes.
fn saved(count: usize, incremental: bool) -> (TempDir, AletheiaDB, Vec<NodeId>) {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut config = durable_config_for_data_dir(dir.path());
    config.persistence.incremental_saves = incremental;
    let db = AletheiaDB::with_unified_config(config).expect("open");
    let nodes = db
        .write(|tx| {
            (0..count)
                .map(|node| tx.create_node("File", properties(node, 0)))
                .collect::<Result<Vec<_>, _>>()
        })
        .expect("create");
    db.persist_indexes().expect("save");
    (dir, db, nodes)
}

fn bench_save(c: &mut Criterion) {
    for (layout, incremental) in [("full", false), ("incremental", true)] {
        let mut group = c.benchmark_group(format!("index_save/{layout}"));
        for count in [2_000, 50_000] {
            let (_dir, db, nodes) = saved(count, incremental);
            let mut revision = 0;
            group.bench_function(BenchmarkId::from_parameter(count), |b| {
                b.iter_batched(
                    || {
                        revision += 1;
                        db.write(|tx| {
                            for change in 0..CHANGES {
                                let node = (revision * CHANGES + change) % count;
                                tx.update_node(nodes[node], properties(node, revision))?;
                            }
                            Ok::<_, aletheiadb::core::error::Error>(())
                        })
                        .expect("update");
                    },
                    |()| db.persist_indexes().expect("save"),
                    BatchSize::PerIteration,
                );
            });
        }
        group.finish();
    }
}

criterion_group! {
    name = benches;
    config = common::configure_criterion();
    targets = bench_save
}
criterion_main!(benches);
