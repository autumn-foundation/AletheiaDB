# ADR-0064: Bounded WAL Writer Lock for Foreground Callers

**Status:** Accepted
**Date:** 2026-11-28
**Deciders:** AletheiaDB Core Team
**Categories:** wal, concurrency, diagnosability
**Related:** Issue #3804, Issue #3798 (bounded group-commit lock),
Issue #3799 (commit-path abort record), Issue #3617 (WAL key rotation)

## Context

`FlushCoordinator` holds its segment writer lock (`writer`) during all
segment I/O: open, write, flush, fsync, and rotation. Foreground callers took
this lock with an untimed `lock()`:

- `ConcurrentWalSystem::flush` (unique constraints, PITR)
- `append_sync`, and Synchronous `append_batch` and `commit`
- `seal_active_segment_for_rotation` (WAL key rotation)

On a hung volume, an fsync does not return. A foreground caller then waits
with no limit at zero CPU, with no error. This is the #3798 stall, one layer down.

The old foreground paths also drained the ring buffer **before** they took
the lock. A timeout after the drain would drop entries of other callers.

## Decision

1. **`WriterLock`** (`src/storage/wal/writer_lock.rs`) wraps a
   `parking_lot::Mutex`. It records the holder site, thread token, phase
   (`locked`, `open`, `write`, `fsync`, `rotate`), and phase start time. An
   RAII guard resets these fields before it releases the mutex.
2. **Foreground callers use a bounded acquisition**: `try_lock`, then
   `try_lock_until(deadline)`. The bound is `acquire_timeout_ms` (default
   120 s, `0` = no bound). The knob already exists, so no new config.
3. **Lock before drain.** `flush_drained` and `rotate_drained` take the lock
   first and drain the ring buffer after. A timeout drains nothing, so all
   buffered entries stay for a later flush.
4. **Key rotation uses one acquisition** for flush, seal, advance, and reopen.
5. **The background flusher has no bound.** It is the thread that does the
   I/O. A timeout there would fail group-commit epochs on a slow disk. Its
   heartbeat (#3798) already reports a stall.
6. **Re-entrancy** on the same thread returns an error, not a self-deadlock.
7. **Counter** `writer_acquire_timeouts()` on the coordinator and the system.

The timeout error names the blocked site, the wait, the bound, the holder
site, the holder thread token, the holder phase, and the time in that phase.
It also says that the call drained no entries.

## Consequences

**Positive**

- A hung fsync becomes a diagnosable error after the bound.
- No entry is stranded or dropped by a timeout.
- The uncontended path computes no deadline.

**Negative**

- Each flush does a few atomic stores and clock reads to record the phase.
  `benches/wal_flush_coordinator.rs` (no fsync): a 1-entry flush goes from
  387 ns to 443 ns; a 64-entry flush shows no detectable change. A real
  flush includes an fsync, which is milliseconds.
- A timed-out call returns `Err`, but its entries can stay buffered and
  become durable later. The status is UNKNOWN, and the error says so. The
  unique-constraint enable and disable paths buffer a compensating record
  after a failed flush, so recovery cancels the record when both reach disk.
  A per-database DDL lock serializes these calls, so a compensating record
  cannot cancel a concurrent success.
- Synchronous mode has no flush thread, so `shutdown()` now does one bounded
  final flush. It writes entries that a timed-out call left buffered.
- An empty foreground `flush()` or Synchronous `commit()` now waits for the
  lock. It returns only after any in-flight write and fsync.
- In Synchronous mode a waiting caller no longer drains while it waits, so
  entries stay in the ring buffer a little longer. Total memory is the same.
- A Synchronous commit that times out appends an abort record (#3799). That
  record also needs the lock, so it can time out too. The status is then
  UNKNOWN, as #3799 documents.

## Alternatives considered

- **fsync outside the lock.** Foreground callers would never wait on fsync.
  But the phantom-commit rollback (`set_len` + `seek` after a failed fsync)
  needs the writer, and seal needs a strict order. Too large for this issue.
- **Probe ladder on `std::sync::Mutex`** (as #3798). `parking_lot` gives a
  timed wait with no polling, and the old code ignored poisoning already.
- **Bound the background flusher too.** Rejected, see decision 5.
