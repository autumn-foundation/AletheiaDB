# ADR-0065: Wait for WAL Ring Room Without the Membership Lock

**Status:** Accepted
**Date:** 2026-11-29
**Deciders:** AletheiaDB Core Team
**Categories:** wal, concurrency, durability
**Related:** Issue #3898, Issue #3805 (membership lock), Issue #3800
(typed backpressure timeout), Issue #3413 (transaction framing)

## Context

A group-commit commit holds `commit_membership` across its append and its
registration (#3805). The flusher must take the same lock to drain the ring.
If the ring is full, the commit waits for a slot while it holds the lock. The
flusher cannot drain, so the wait lasts the full `max_append_block_ms` bound
(30 s) and fails. The commit also holds `current_timestamp`, so all writers
wait.

## Decision

`ConcurrentWalSystem::lock_membership_with_room` runs before the append:

1. Take the lock. If the ring of the calling thread has room for the whole
   frame (`ConcurrentWal::has_room_for`), keep the lock and continue.
2. Else release the lock, wake the flusher, and wait for room
   (`ConcurrentWal::wait_for_room`). Then go to step 1.
3. Under the lock, place the whole frame and register.

One deadline (`max_append_block_ms`) covers all retries. It measures time
without progress: more free slots restart it. The commit wakes the flusher
before each nap. A timeout places nothing.

The room count is read under the lock. Every flusher drain holds the lock, so
no drain runs during the read. A raw (non-transactional) append can still take
slots between the check and the placement. The commit then waits under the
lock, as before this change. That case is rare and stays bounded.

## Why not release the lock in the middle of the frame

The first version of this fix released the lock when a slot was not free,
also after part of the frame was placed. The flusher could then put the prefix
`[BeginTx, op1..k]` into epoch X and the rest into epoch Y. A wait over all of
`X..=Y` stopped a false acknowledgement. But if the fsync of X failed and Y
succeeded, recovery saw `op k+1..n` and `CommitTx` without a `BeginTx`. It
applied those ops one by one: a torn transaction. This design never splits a
frame, so recovery and its "one frame in one flush" rule do not change.

## Other alternatives rejected

- **The commit drains and flushes itself under the lock.** It must copy the
  flusher's error handling (pending finishes, carried failures), and it does
  disk I/O under the lock.
- **Hand drained entries to the flusher in a queue.** The queue has no bound
  when the flusher is dead.

## Consequences

- A commit on a full ring waits until the flusher drains, not for the bound.
- A frame larger than one ring still fails at once with `CapacityExceeded`
  (#3800). It can never be placed whole under the lock. Superseded by
  [ADR-0079](0079-oversized-frames-bypass-the-ring.md): such a frame now goes
  into a separate slot.
- The healthy path adds one room check under the lock: two atomic loads.
- No public API change.
- The commit still holds `current_timestamp` while it waits for room. Other
  writers wait until the flusher drains.
