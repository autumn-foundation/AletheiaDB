# ADR-0065: Replication Feed Skips Recorded LSN Holes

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

Recovery ignores these holes. The replication feed did not. It sent only the
dense prefix from the requested LSN, because a gap can also be an entry that
is still in a stripe ring. So a permanent hole stopped each replica at that
LSN, with no error. The primary kept accepting writes, and RPO grew without
a limit.

## Decision

1. **Hole ledger** (`src/storage/wal/lsn_holes.rs`). `LsnReservation`
   records the LSNs that an append reserved and did not place, when it drops.
   This includes an early return and a panic. A gap is *settled* only when
   recorded holes cover all of it.
2. **Durable holes.** The ledger writes its holes to `lsn_holes.json` in the
   WAL directory (atomic write). At startup it reads them back. Before the
   first allocation, the seal removes each restored LSN at or above the
   allocator seed, also from the file: this process can allocate those LSNs
   again. Until the seal, restored holes are not used. If the seal cannot
   rewrite the file, it deletes it.
3. **No other gap is settled.** An LSN below the seed is not settled because
   of the seed alone. After a promotion or a truncation, it can be history
   that this WAL does not hold. Promotion also clears the ledger: holes from
   an earlier life of the WAL are in the LSN space of the replicated history.
4. **The feed skips only settled gaps,** and only when an entry follows the
   gap. A gap that is not settled stops the batch, as before.
5. **Explicit skips.** `FetchOutcome::Entries` has a new field,
   `skipped: Vec<LsnRange>`. TCP protocol version 2 sends it as an optional
   `"skipped"` header key, only when it is not empty. The server uses the
   lower of its version and the client's. A version 1 client gets the dense
   prefix up to the first skip, as before.
6. **The replica checks each skip.** A batch must be dense except for the
   declared skips. Each skip must be non-empty, in order, and end at an entry
   of the batch. Else the replica drops the batch, as before. The applier
   tracks the next LSN to request. `last_applied + 1 + pending.len()` is not
   correct when a batch has skips.
7. **Fewer holes.** The size check runs before LSN allocation. An oversized
   entry takes no LSN.
8. **Bounded memory.** The feed removes holes below the lowest retained LSN.
   The ledger keeps at most 4096 holes. When it is full, it removes the
   lowest hole and logs one diagnostic.

## Alternatives rejected

- **Floor: settle each LSN below the allocator seed.** This was the first
  design. Review found that it skips history that this WAL does not hold.
  Example: a promoted replica's WAL starts after the replicated history, so a
  sibling replica would skip committed writes.
- **Durable gap record in the WAL.** It needs a WAL format change. The
  sidecar gives the same result without one.
- **Filler entries at the empty LSNs.** The append failed because the ring
  was full, so a filler has the same problem.
- **Skip when no appender is active.** Under constant load there is always an
  active appender, so the replica stays stuck.
- **Health signal only.** It reports the stop but does not prevent it.

## Consequences

- A timed-out append no longer stops a replica, also after a primary restart.
- Each append does one more atomic load (the seal check) and a counter
  update. On success there is no lock. The ledger mutex is taken on a failed
  append, when the feed meets a gap, and once per fetch to prune.
- A failed append writes the sidecar (a file and a directory fsync). This
  occurs only on the failure path, maybe while the commit path holds its
  locks. A timed-out append has already waited for its bound, so the extra
  fsync is small.
- `FetchOutcome::Entries` has a new field. Code that builds or destructures
  it without `..` must change.
- Residual: a crash between a failed append and its sidecar write loses that
  hole. Entries that a failed flush drops are not recorded. A replica waits
  at these gaps, as before.
