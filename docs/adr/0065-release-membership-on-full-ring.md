# ADR-0065: Release the Membership Lock While a Commit Waits for a Full Ring

**Status:** Accepted
**Date:** 2026-11-29
**Deciders:** AletheiaDB Core Team
**Categories:** wal, concurrency, durability
**Related:** Issue #3898, Issue #3805 (membership lock), Issue #3800
(typed backpressure timeout), Issue #3798 (bounded append)

## Context

A group-commit commit holds `commit_membership` across its append and its
registration (#3805). The flusher must take the same lock to drain the ring.
If the ring is full, the commit waits for a slot while it holds the lock. The
flusher cannot drain, so the wait lasts the full `max_append_block_ms` bound
(30 s) and fails. The commit also holds `current_timestamp`, so all writers
wait.

## Decision

1. `ConcurrentWal::append_batch_with_ring_full_hook` calls a `RingFullHook`
   once per batch, before the first wait for a slot.
2. `MembershipGate` (the hook on the commit path) reads the current epoch `E`
   while it holds the lock, releases the lock, and wakes the flusher.
3. After the append, the gate takes the lock again, and the commit registers
   into epoch `L` under the lock.
4. The commit returns `CommitEpochs { first: E, last: L }`.
   `GroupCommitCoordinator::wait_for_epochs` waits for `L` and fails if any
   epoch in `E..=L` failed, or if `E` left the error history.
5. If the epoch read fails, the gate keeps the lock. The old bounded wait
   (drainer `blocked_flusher`) applies.

## Why the #3805 race stays closed

While the lock is released, the flusher can drain a prefix of the frame into
an epoch `X` with `E <= X < L`. If `X` fails and `L` succeeds, a wait for `L`
only would acknowledge a lost prefix. The wait covers `E..=L`, so the failure
of `X` reaches the commit. `E` is read under the lock, so no drain of the
frame can come before it. A failure carried from a refused `start_flush` goes
to the next epoch that opens, which is in `E..=L`.

## Alternatives rejected

- **The commit drains and flushes itself under the lock.** It must copy the
  flusher's error handling (pending finishes, carried failures). A mistake
  there gives an acknowledged but lost commit. It also does disk I/O under the
  lock.
- **Hand drained entries to the flusher in a queue.** The queue has no bound
  when the flusher is dead.
- **Fail every transaction of epoch `L` when an earlier epoch fails.** Safe,
  but it reports false failures for transactions that are durable.

## Consequences

- A commit on a full ring waits for one flusher cycle, not for the bound.
- A group-commit batch larger than one ring now commits. `CapacityExceeded`
  for that case applies only to `Synchronous` mode.
- `append_batch_and_commit` returns `Option<CommitEpochs>`, not
  `Option<u64>`. `wait_for_flush(epoch)` is unchanged: it is
  `wait_for_epochs(CommitEpochs::single(epoch))`.
- The healthy path is unchanged: the hook runs only when a slot is not free.
- The commit still holds `current_timestamp` while it waits. Other writers
  wait for one flusher cycle.
