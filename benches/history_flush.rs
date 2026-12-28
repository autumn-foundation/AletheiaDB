//! Benchmarks for moving history to the cold tier (ADR-0089).
//!
//! - `history_flush/flush`: versions per second of `flush_history`, with the
//!   WAL sync and the disk commit
//! - `history_flush/first_read`: read each old version once, from memory and
//!   from disk
//! - `history_flush/current_read`: a current-state read before and after a flush.
//!   The two must be equal: the current version never leaves memory.
//!
//! ```bash
//! cargo bench --bench history_flush
//! ```

mod common;

use std::hint::black_box;

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::core::id::NodeId;
use aletheiadb::core::temporal::{Timestamp, time};
use aletheiadb::{AletheiaDB, PropertyMapBuilder, WriteOps};
use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use tempfile::TempDir;

const FILES: usize = 200;
const REVISIONS: usize = 20;
/// Versions that a flush of the whole database moves.
const MOVED: usize = FILES * (REVISIONS - 1);

struct Repository {
    db: AletheiaDB,
    files: Vec<NodeId>,
    /// A transaction time after each revision.
    commits: Vec<Timestamp>,
    _dir: TempDir,
}

/// `FILES` files with `REVISIONS` versions each, all in memory.
fn repository() -> Repository {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut config = durable_config_for_data_dir(dir.path());
    config.historical.enable_cold_storage_in(dir.path());
    config.historical.auto_flush = false;
    let db = AletheiaDB::with_unified_config(config).expect("open");
    let text = |file: usize, revision: usize| {
        PropertyMapBuilder::new()
            .insert("path", format!("src/file_{file}.rs"))
            .insert(
                "text",
                format!("fn revision_{revision}() {{}} // ").repeat(16),
            )
            .build()
    };
    let files: Vec<_> = (0..FILES)
        .map(|file| db.create_node("File", text(file, 0)).expect("create"))
        .collect();
    let mut commits = vec![time::now()];
    for revision in 1..REVISIONS {
        db.write(|tx| {
            for (file, id) in files.iter().enumerate() {
                tx.update_node(*id, text(file, revision))?;
            }
            Ok::<_, aletheiadb::core::error::Error>(())
        })
        .expect("commit");
        commits.push(time::now());
    }
    Repository {
        db,
        files,
        commits,
        _dir: dir,
    }
}

fn flushed_repository() -> Repository {
    let repository = repository();
    let report = repository.db.flush_history().expect("flush");
    assert_eq!(report.versions_moved(), MOVED);
    repository
}

fn bench_flush(c: &mut Criterion) {
    let mut group = c.benchmark_group("history_flush");
    group.throughput(Throughput::Elements(MOVED as u64));
    group.bench_function("flush", |b| {
        b.iter_batched_ref(
            repository,
            |repository| repository.db.flush_history().expect("flush"),
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

fn read_each_version_once(repository: &Repository) {
    for commit in &repository.commits[..REVISIONS - 1] {
        for file in &repository.files {
            let node = repository.db.get_node_at_time(*file, *commit, *commit);
            black_box(node.expect("read"));
        }
    }
}

fn bench_first_read(c: &mut Criterion) {
    let mut group = c.benchmark_group("history_flush/first_read");
    group.throughput(Throughput::Elements(MOVED as u64));
    group.bench_function("memory", |b| {
        b.iter_batched_ref(
            repository,
            |repository| read_each_version_once(repository),
            BatchSize::PerIteration,
        );
    });
    group.bench_function("disk", |b| {
        b.iter_batched_ref(
            flushed_repository,
            |repository| read_each_version_once(repository),
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

fn bench_current_read(c: &mut Criterion) {
    let mut group = c.benchmark_group("history_flush/current_read");
    for (name, repository) in [("before", repository()), ("after", flushed_repository())] {
        let mut next = 0;
        group.bench_function(name, |b| {
            b.iter(|| {
                next = (next + 1) % FILES;
                black_box(
                    repository
                        .db
                        .get_node(repository.files[next])
                        .expect("read"),
                )
            });
        });
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = common::configure_criterion();
    targets = bench_flush, bench_first_read, bench_current_read
}
criterion_main!(benches);
