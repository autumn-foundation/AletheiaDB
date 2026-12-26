# ADR-0081: Timed MCP Reads Run on a Per-Server Worker Pool

**Status:** Accepted
**Date:** 2026-12-24
**Deciders:** AletheiaDB Core Team
**Categories:** performance, concurrency, api
**Related:** Issue #4104, Issue #3368, Issue #3839

## Context

The `query` tool and the `RESOURCE_LIMITED_READ_TOOLS` have a wall-clock
timeout (Issue #3368), 30 seconds by default. The read runs on a second thread
while the caller waits with a deadline. That thread was started for each call.

For a cheap read, the thread start was most of the cost. Starts also serialize
in the kernel, so four concurrent callers got no more reads per second than one
caller did. The assay in Issue #4104 measured a pool at 6 times the throughput
with four callers, and about a third less latency with one.

## Decision

1. **A finished worker parks and takes the next timed read.** A thread starts
   only when no worker is parked. The code is `src/mcp/server/worker_pool.rs`.
2. **Each `AletheiaMcpServer` has its own pool**, shared by its clones, like
   its in-flight count. The threads end when the last clone drops, so a pool
   does not outlive its database.
3. **`max_in_flight_queries` bounds the pool.** A worker parks before it frees
   its in-flight slot, so there are never more workers than slots. There is no
   second setting to tune.
4. **A worker that is idle for 10 seconds ends.** The most recently parked
   worker is used first, so the extra workers of a burst are the ones that end.
5. **A panic ends its thread.** The slot is freed, the caller gets the same
   non-retriable `INTERNAL` error, and the next read starts a fresh thread. No
   thread-local state from the panicked read is reused.

The timeout and in-flight rules do not change: a timed-out read runs to its end
and keeps its slot until then.

## Consequences

`benches/mcp_timed_reads.rs`, `get_node_at_time`, 4-vCPU cloud VM, range of two
runs per build (a third pair overlapped a compile and is not counted):

| Callers | Thread per call | Pool |
|---------|-----------------|------|
| 1 | 80 to 85 µs per read | 38 to 41 µs per read |
| 4 | 13,400 to 13,600 reads/s | 69,700 to 80,600 reads/s |

- A timed read still costs two thread wakeups, so it stays about 10 times
  slower than an inline read (4 µs). Only the caller's own thread can avoid
  that cost.
- If the OS refuses a new thread, the caller gets the `INTERNAL` error. Before,
  the calling thread panicked.

## Alternatives considered

- **One pool for the process.** Slots are counted per server, so no one cap
  would bound it, and one tenant's reads could hold another tenant's workers.
- **A fixed number of workers with a queue.** A queued read would spend its
  timeout waiting. The in-flight cap already refuses the excess at once.
- **Run the read on the caller's thread with cooperative checks.** This is the
  only way to reach inline cost, but a tool with no check in its loop would no
  longer time out. It changes what the timeout promises, so it needs its own
  decision.
- **The HTTP `/query` surface** already runs its timed reads as tokio tasks,
  which reuse threads. It does not change.
