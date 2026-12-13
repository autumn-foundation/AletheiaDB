# Ledger: an Async write that fills its WAL stripe waits for the flusher's timer

Harness: `examples/ledger_asof_traversal_workload.rs`. Every mode first
builds the fixture through the public write API in `DurabilityMode::Async`
and prints the build's WAL work counters; `LEDGER_MODE=write` stops there.

Fixture: two labels, 60-version nodes every 50th node and 1 to 8 versions
otherwise, renames on day 5, valid-time node deletes on day 6, power-law
`KNOWS` edges created over 30 valid-time days, three `weight` updates on
every 5th edge, a retraction on every 7th edge and an outright delete on
every 11th of the rest. One thread writes, one transaction per call, in
valid-time order. Each write transaction is a frame of 3 WAL entries.

## Mechanism (trunk `9b41b36`)

A write transaction appends its WAL frame while it holds the
`current_timestamp` commit lock (`src/api/transaction/write.rs`). Each thread
appends to its own stripe (`ConcurrentWal::get_stripe`), a ring of
`stripe_capacity` = 1,024 entries. In `Async` mode only the background flusher
drains the ring, and it runs once per `flush_interval_ms`
(`BackgroundFlusher::run` waits on `FlushNotifier::wait_timeout`).

When the stripe is full, `WalRingBuffer::append_blocking_until` sleeps with
exponential backoff and retries. Nothing wakes the flusher, so the writer
sleeps until the next timer tick, still holding the commit lock, and every
other writer queues behind it. A single writer therefore commits at most one
stripe of entries per flush interval: about 340 transactions per second at
`flush_interval_ms = 1000`, and about 3,400 at 100 (the `bulk_import()`
preset). `DurabilityMode::Async` documents 10,000+ tx/sec at 10 to 100 µs per
commit.

The group-commit commit path already wakes the flusher when the ring has no
room (`lock_membership_with_room`, Issue #3898). The `Async` path does not.

## Counters

`backpressure_naps` counts every time a blocking append found its stripe full
and slept (or yielded) before it retried
(`ConcurrentWalSystem::backpressure_naps`, read through
`AletheiaDB::__test_wal_counters`). It does not depend on how long a nap
took. `flush_cycles` is the flusher's heartbeat count. Wall time is context
only.

## Baseline (trunk `9b41b36`, `LEDGER_MODE=write`)

| Nodes | `flush_ms` | Writes | WAL entries | `backpressure_naps` | Naps per write | Flush cycles | Wall |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 1000 | 11,963 | 35,889 | 30,258 | 2.53 | 35 | 34.0 s |
| 1,000 | 100 | 11,963 | 35,889 | 3,291 | 0.28 | 36 | 3.5 s |

Flush cycles track wall time, not work: the build is bound by the timer.

## Reproduce

```text
cargo build --profile bench --features cypher --example ledger_asof_traversal_workload
LEDGER_MODE=write LEDGER_NODES=1000 LEDGER_FLUSH_MS=1000 \
    target/release/examples/ledger_asof_traversal_workload
LEDGER_MODE=write LEDGER_NODES=1000 LEDGER_FLUSH_MS=100 \
    target/release/examples/ledger_asof_traversal_workload
```
