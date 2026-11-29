//! Flush-coordinator write path (Issue #3804).
//!
//! Measures `FlushCoordinator::flush` without fsync, so the result shows the
//! cost of the segment writer lock and phase tracking, not of the disk.

use aletheiadb::storage::wal::LSN;
use aletheiadb::storage::wal::flush_coordinator::{FlushCoordinator, FlushCoordinatorConfig};
use aletheiadb::storage::wal::ring_buffer::PendingEntry;
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;

fn bench_flush_no_sync(c: &mut Criterion) {
    let mut group = c.benchmark_group("wal_flush_coordinator_no_sync");
    for batch in [1_usize, 64] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = FlushCoordinatorConfig::new(dir.path());
        config.sync_on_flush = false;
        let coordinator = FlushCoordinator::new(config).expect("coordinator");
        let mut lsn = 0_u64;
        group.throughput(Throughput::Elements(batch as u64));
        group.bench_function(BenchmarkId::from_parameter(batch), |b| {
            b.iter_batched(
                || {
                    (0..batch)
                        .map(|_| {
                            lsn += 1;
                            PendingEntry::new_async(LSN(lsn), vec![0_u8; 64])
                        })
                        .collect::<Vec<_>>()
                },
                |entries| black_box(coordinator.flush(entries, false).expect("flush")),
                criterion::BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

criterion_group!(benches, bench_flush_no_sync);
criterion_main!(benches);
