# ADR-0065: Replication Feed Skips Settled LSN Holes

**Status:** Accepted
**Date:** 2026-11-29
**Deciders:** AletheiaDB Core Team
**Categories:** wal, distributed, durability
**Related:** Issue #3897, Issue #3355 (replication), Issue #3798 and
Issue #3800 (append bound), Issue #3414 (serialize failure)

## Context

An append reserves its LSNs before it places any entry. When the append
fails, the unplaced LSNs stay empty for good:

- a backpressure timeout leaves the tail of its batch empty;
- a serialization failure leaves the whole batch empty;
- a single-op timeout leaves one LSN empty.

Recovery ignores these holes. The replication feed did not. It shipped only
the dense prefix from the requested LSN, because a gap can also be an entry
that is still in a stripe ring. So a permanent hole stopped each replica at
that LSN, with no error. The primary kept accepting writes, and RPO grew
without a limit.

## Decision

1. **Hole ledger** (`src/storage/wal/lsn_holes.rs`). `ConcurrentWal` keeps an
   in-memory set of *settled* LSNs. A gap is settled when each LSN in it is:
   - below the **floor**: the allocator seed from `set_next_lsn`. This process
     never allocated it. This covers each hole from before a restart.
   - in a **recorded hole**: an RAII `LsnReservation` records each LSN that an
     append reserved and did not place. It also does this on a `?` return and
     on a panic.
2. **The feed skips only settled gaps.** It stops at the first gap that a
   write can still fill, as before. It skips a gap only when an entry follows
   it. A trailing hole is never skipped: after a restart the allocator can
   hand out those LSNs again.
3. **Explicit skips on the wire.** `FetchOutcome::Entries` has a new field,
   `skipped: Vec<LsnRange>`. TCP sends it as an optional `"skipped"` header
   key, only when it is not empty. A dense batch is byte-identical to before.
4. **The replica checks each skip.** A batch must be dense except for the
   declared skips. Each skip must be non-empty, in order, and end at an entry
   of the batch. Else the replica drops the batch, as before. The applier
   now tracks the next LSN to request directly. `last_applied + pending.len()`
   is not correct when a batch has skips.
5. **Bounded memory.** The feed removes holes below the lowest retained LSN.
   The ledger keeps at most 4096 holes. When it is full, it removes the lowest
   hole and logs one diagnostic.

## Alternatives rejected

- **Durable gap record in the WAL.** It needs a WAL format change. A crash
  between the failure and the record still leaves a hole, so the floor is
  necessary anyway.
- **Filler entries at the empty LSNs.** The append failed because the ring
  was full, so a filler has the same problem. Reusing an existing op type as
  a filler gives it a second meaning.
- **Skip when no appender is active.** Under constant load there is always an
  active appender, so the replica stays stuck. A flusher can also hold
  drained entries that are not yet on disk.
- **Health signal only.** It reports the stop but does not prevent it.

## Consequences

- A timed-out or failed append no longer stops a replica.
- A hole from before a primary restart no longer stops a replica. This
  includes an entry lost in an Async-mode crash below the last durable LSN:
  the primary's own recovery does not have it either.
- An old replica with a new primary sees a non-contiguous batch at a hole and
  waits there, as before. A new replica with an old primary sees no skips.
  No protocol version change is necessary.
- The append hot path gains one struct and one compare per append. The ledger
  mutex is taken only on a failed append and when the feed meets a gap.
- `FetchOutcome::Entries` has a new field. Code that builds it must set
  `skipped`.
- Residual: entries that a failed flush drops are not recorded as holes. A
  replica waits at them until the primary restarts.
