# ADR-0079: A Frame Larger Than One Stripe Bypasses the Ring

**Status:** Accepted
**Date:** 2026-12-24
**Deciders:** AletheiaDB Core Team
**Categories:** wal, concurrency, durability
**Related:** Issue #4106, ADR-0065, Issue #3805 (membership lock), Issue #3800
(typed backpressure errors)

## Context

A transaction accepts up to 50,000 operations. Its WAL frame goes into one
stripe ring, which has 1,024 slots by default. In GroupCommit and AsyncBatched
modes, nothing can drain the ring while a commit places its frame. In
Synchronous mode, nothing drains it until the append returns. So a frame with
more than 1,024 entries could not go in, and the commit failed with
`CapacityExceeded` after all the work was done.

The frame must stay whole: one drain, one epoch (#3805, ADR-0065).

## Decision

`ConcurrentWal` has one extra slot, `OversizedFrameSlot`. When the drainer
cannot drain during the append and the frame has more entries than the ring has
slots, the append puts the whole frame into the slot. `drain_all` takes the
slot together with the rings and sorts by LSN.

- Each drainer already calls `drain_all` under the `writer` lock, and the
  group-commit drainers also hold `commit_membership`. Epochs, failed writes
  and `flush()` need no new code.
- The slot holds one frame. A second oversized frame waits for a drain, with
  the same rules as a full ring (ADR-0065): no membership lock during the wait,
  the flusher is woken, and `max_append_block_ms` bounds the wait.
- The frame goes in whole or not at all. A timeout leaves no prefix.
- `close()` closes the slot. A frame that is already in it stays for the final
  drain.

## Alternatives rejected

- **Write the frame to the segment under the `writer` lock.** The commit would
  do disk I/O while it holds `current_timestamp`. It must also open and finish
  its own epoch, and drain the ring first to keep the LSN order in the segment.
- **Size the stripe from the operation limit.** Each of the 16 stripes would
  allocate 50,000 slots at startup. A lower `stripe_capacity` in the
  configuration would bring the failure back.
- **Refuse the operation when the buffer passes the ring size.** This keeps the
  low limit and only reports it earlier.
- **A queue of frames.** AsyncBatched commits do not wait for durability, so a
  dead flusher would let the queue grow with no bound.

## Consequences

- `stripe_capacity` no longer limits the size of a transaction. The WAL does
  not return `CapacityExceeded` for the number of entries in a batch.
- Memory: at most one oversized frame is held on top of the rings. The
  committer already holds the same operations in its write buffer.
- Commits that fit the ring take the same path as before. A drain takes one
  more uncontended lock.
- Concurrent oversized commits go one per drain. They already serialize on
  `current_timestamp`.
- `Async` mode is unchanged: its flusher drains the ring while the batch goes
  in.
- No WAL format change.
