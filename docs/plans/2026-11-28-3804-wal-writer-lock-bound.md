# Plan: bounded WAL writer lock for foreground callers (Issue #3804)

## Problem

`FlushCoordinator` holds its segment writer lock during all segment I/O: open,
write, flush, fsync, and rotation. Foreground callers (`flush`, `append_sync`,
Synchronous `append_batch` and `commit`, key rotation) call an untimed
`lock()`. If a holder is in an fsync on a hung volume, the caller waits with
no limit at zero CPU. Nothing tells the operator why.

## Brainstorming

1. Bounded acquisition: fast `try_lock`, then a timed wait.
   `parking_lot::Mutex::try_lock_until` gives this without a poll loop.
2. Record the holder: phase (`locked`, `open`, `write`, `fsync`, `rotate`),
   phase start time, holder site, and holder thread token.
3. Forensic error that names the blocked site, the wait, the holder phase,
   and the time in that phase.
4. Lock before drain: a foreground caller takes the writer lock first, then
   drains the ring buffer.
5. Do key rotation (flush, seal, advance, reopen) in one acquisition.
6. Re-entrancy check: refuse a second acquisition on the holder thread.
7. Counter `writer_acquire_timeouts()` for health checks.
8. Move fsync out of the critical section (rejected for now, see Green hat).

## Reverse brainstorming (how to make it worse)

| Bad idea | Result | Counter-measure |
|----------|--------|-----------------|
| Time out after the drain | Drained entries of other callers are lost or falsely acked | Lock before drain |
| Bound the background flusher too | A slow disk fails group-commit epochs | Background stays unbounded; heartbeat (#3798) covers it |
| Short default | False alarms on a slow fsync | Reuse `acquire_timeout_ms` (120 s), deadlock detection only |
| Phase not reset on an error path | A later error blames a stale `fsync` | RAII guard resets the phase on drop |
| Clock read on the fast path | Slower flushes | One clock read per phase change; no deadline on the fast path |
| `u64::MAX` budget | `Instant` overflow panic | Overflow falls back to an unbounded lock |
| Message says "not durable" | Wrong: entries can still reach disk | Message says the status is UNKNOWN; constraint paths buffer a compensating record |
| Rotation in two acquisitions | Gap between flush and seal | One acquisition |

## Six thinking hats

- **White (facts):** `writer` guards `Option<BufWriter<File>>`; `sync_handle`
  is only taken under `writer`. Synchronous mode has no flush thread.
  `acquire_timeout_ms` is already plumbed from `WalConfig`. `parking_lot` is
  already a dependency.
- **Red (feeling):** the worst risk is lost entries on timeout. Keep the
  change small and local.
- **Black (risks):** new order `writer` -> ring-buffer stripes on foreground
  paths. No path holds a stripe lock and then takes `writer`, so no cycle.
  `parking_lot` has no poisoning; the old code ignored poisoning already.
- **Yellow (benefits):** a stall becomes an error that names the phase. No
  entry is stranded. A small, fixed cost: one clock read per phase change.
- **Green (alternatives):** fsync outside the lock needs a new design for the
  phantom-commit rollback (`set_len` needs the writer). Follow-up, not here.
- **Blue (process):** RED tests -> GREEN code -> REFACTOR -> docs -> agent
  review -> PR.

## Spec (invariants)

- P1: While a `WriterGuard` exists, `phase != Idle` and `holder == token`.
- P2: After the guard drops, `phase == Idle` and `holder == 0`.
- P3: A bounded acquisition returns within `budget + epsilon`.
- P4: A failed foreground acquisition drains nothing.
- P5: `budget == 0` keeps the legacy unbounded wait.

Verus is not available in this environment and the repository has no Verus
specs, so a property test checks P1 and P2, and unit tests check P3 to P5.
P1 and P2 are I1 and I2 in `writer_lock.rs`.

## Tests (RED)

- `writer_lock`: fast path, timeout with forensic text, budget `0`,
  overflow budget, re-entrancy refusal, phase reset (proptest).
- `flush_coordinator`: a stalled fsync holder makes `flush_drained` time out
  and the drain closure is not called.
- `concurrent_system`: a stalled fsync blocks a foreground `flush()` only up
  to the bound; the entry stays buffered and a later flush writes it.
