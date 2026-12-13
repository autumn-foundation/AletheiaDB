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

## Change

`ConcurrentWalSystem::new` installs a drain waker on the `ConcurrentWal` in
`Async` mode: `FlushNotifier::notify`. An append whose drainer is
`WalDrainer::BackgroundFlusher` calls it before each nap on a full stripe
(`WalRingBuffer::append_blocking_until_waking`). `notify` takes only the
notifier's own leaf mutex, which the flusher does not hold while it drains, so
a writer that holds `current_timestamp` adds no lock-order edge. The
group-commit modes are unchanged: their commit frames already wake the
flusher (`lock_membership_with_room`), and their flush cycle fsyncs.

## Measurement (`LEDGER_MODE=write`, same harness and fixture)

Before: trunk `9b41b36` plus the counter. After: the fix. One writer thread.

| Nodes | `flush_ms` | Writes | WAL entries | Naps before | Naps after | Flush cycles before / after | Wall before / after |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 1000 | 11,963 | 35,889 | 30,258 | 37 | 35 / 35 | 34.0 s / 0.09 s |
| 1,000 | 100 | 11,963 | 35,889 | 3,291 | 35 | 36 / 36 | 3.5 s / 0.08 s |
| 3,000 | 1000 | 36,697 | 110,091 | 95,120 | 108 | 108 / 108 | 107.0 s / 0.34 s |
| 3,000 | 100 | 36,697 | 110,091 | 9,936 | 119 | 108 / 108 | 10.7 s / 0.40 s |
| 6,000 | 100 | 73,928 | 221,784 | 19,964 | 228 | 217 / 218 | 21.7 s / 0.73 s |

Before, flush cycles tracked wall time (one per tick) and each drained one
full stripe. After, the same number of cycles runs, each woken by a full
stripe: about one cycle per 1,024 entries. Naps fall by 99.6% to 99.9%;
the remaining naps are the one wait per stripe-full while the woken flusher
drains. The writer's time inside the append with the commit lock held falls
with them: wall time is 39x to 390x lower (context only; the counter is the
evidence).

## Equivalence

- `LEDGER_MODE=dump` at 1,000 nodes: 200,508 traversal statements over every
  day, valid-time-only and at 12 transaction-time marks plus now, 1,530,445
  rows; digest `d803beba4d3e795f` before and after.
- `LEDGER_MODE=verify` after the fix: 7,722 statements, 0 mismatches.
- Durability only gets earlier: entries reach the segment no later than
  before. WAL lib tests (457), `durability_modes`, `recovery`,
  `wal_stall_diagnosability`, `wal_backpressure_retry`, `wal_tx_framing`,
  `wal_torn_tail_replay`, `wal_group_commit_recovery` and the other WAL test
  files pass unchanged.
- `tests/havoc_loom_wal_async_wake.rs` checks every interleaving of a writer
  that holds the commit lock and overfills a 1-slot ring against a flusher
  with no timer: every entry is drained once, in order, and nothing
  deadlocks. Without the wake, loom fails the model (the writer spins
  forever).

## Reproduce

```text
cargo build --profile bench --features cypher --example ledger_asof_traversal_workload
LEDGER_MODE=write LEDGER_NODES=1000 LEDGER_FLUSH_MS=1000 \
    target/release/examples/ledger_asof_traversal_workload
LEDGER_MODE=write LEDGER_NODES=1000 LEDGER_FLUSH_MS=100 \
    target/release/examples/ledger_asof_traversal_workload
```
