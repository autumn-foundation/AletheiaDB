# ⛏️ Prospect assay pre-registration: persistent worker pool for the MCP timeout race

Date: 2026-12-21. Base: trunk 6ef1340. Branch: `claude/project-thread-e38kc9` (apparatus,
NON-PRODUCTION, never merges). This file is committed before any apparatus code or measurement.

## Question (falsifiable)

Under the shipped default `QueryLimitsConfig` (30 s timeout), every call to the `query` tool and
to the 13 `RESOURCE_LIMITED_READ_TOOLS` runs `race_deadline` (`src/mcp/server.rs`), which spawns
one fresh OS thread per call. Does replacing that spawn with a persistent, lazily grown worker
pool (bounded by the same `max_in_flight_queries` cap) cut the **wall-clock latency** of a cheap
MCP read by at least 30%, without losing throughput under concurrent callers and without
changing the timeout / in-flight-slot semantics?

It can come back **no**: a pool still hands each call to another thread (channel send, futex
wake, context switch). If that handoff costs about what the spawn costs, the 26.8k Ir/call that
Bolt measured in callgrind (#3839/#3840, user-space only) does not become wall time.

## Decision that depends on it

- Decision: whether Bolt (or a Nova/maintenance PR) implements a persistent worker pool for
  `race_deadline`, the "needs a human decision" next step of #3839 (closed when the #3840 harness
  merged; the pool was never decided).
- Decider: Mark.
- Yes: file a build brief (pool bounded by `max_in_flight_queries`, same slot semantics), with
  the gates below. No: record that per-call spawn is not the latency problem; MCP read latency
  work goes elsewhere (JSON, dispatch) and nobody re-digs the pool.

## Arms (same binary, same process, same fixture, interleaved)

- **S (control, incumbent):** shipped default config, `std::thread::spawn` per call.
- **P (treatment):** default config, `race_deadline` hands the closure to a persistent pool.
- **I (ceiling, reference only):** `QueryLimitsConfig::disabled()`, inline call, no timeout. Not
  shippable as a fix (it drops the timeout); it bounds what any handoff design can recover.

## Workloads

- **W1 (primary):** `get_node_at_time` through `dispatch_tool_json`, one caller thread.
  Fixture: Bolt's `bolt_mcp_read_overhead_workload` dataset (800 `Person` nodes, 4 extra
  versions each).
- **W2 (informational, no line):** `query` tool, Cypher `MATCH (n:Person {name: 'PersonK'})
  RETURN n.age` (label scan of 800 nodes, no index), one caller. Shows dilution on a heavier call.
- **W3 (worst case, concurrency):** W1 from 4 caller threads at once (= vCPU count), throughput
  in calls/s over a fixed call count.
- **W4 (semantics probe, pass/fail):** unit-level, with sleeping closures and cap = 2:
  (a) a call that times out still holds its in-flight slot until its closure finishes;
  (b) at the cap, the next call is refused (`try_acquire_in_flight` = None) in both arms;
  (c) after the slow closures finish, new calls succeed and the pool has no more than `cap`
  threads; (d) a panicking closure yields `WorkerDied`, and the pool still serves the next call.

## Conditions

- Cloud sandbox VM, 4 vCPU, 15 GB RAM, shared tenancy; rustc 1.97.0; `--profile bench`,
  features `mcp-server`. Deterministic fixture, no RNG.
- 5 separate processes. Each process: 1 warm-up round (discarded), then 20 rounds. In each round,
  each arm runs a block of 1,000 W1 calls (W2: 200 calls); the arm order rotates every round
  (S,P,I / P,I,S / I,S,P). Every call timed with `Instant`. W3: per process, 5 rounds of
  4 threads x 2,000 calls per arm, arm order rotating.
- Per-call CPU time (user+sys from `getrusage(RUSAGE_SELF)` around each block) reported as a
  secondary measure.
- All runs logged and reported, none dropped.

## Metrics and lines (fixed now, do not move)

- `med_X(p)` = median per-call wall latency of arm X over all calls in process p.
- **R_med** = 1 - median_p(med_P) / median_p(med_S) (W1).
- **R_worst** = 1 - max_p(med_P) / min_p(med_S) (W1), the worst pairing across processes.
- **T_worst** = min_p(throughput_P) / max_p(throughput_S) (W3).

**PURSUE** if all hold: R_worst >= 30% on W1; T_worst >= 0.95 on W3; W4 passes (a)-(d).

**KILL** if any holds: R_med < 15% on W1; or median_p(throughput_P)/median_p(throughput_S)
< 0.95 on W3; or W4 fails in a way a pool bounded by `max_in_flight_queries` cannot fix.

**UNDETERMINED** otherwise (e.g. R_med >= 15% but R_worst < 30%), with a re-charter.

Spread rule: if any arm's within-process median varies by more than 25% across the 5 processes,
the wall-time result is reported as undetermined-noise for that workload (lesson from the
2026-12-14 assay: 15-30% CV on this VM), unless the worst-pairing line is still cleared.

## Riskiest assumption first

That the pool's handoff (send + wake + context switch) is much cheaper than spawn + join +
malloc-arena setup. W1 is run first; if R_med < 15% the assay stops there (KILL) and W3 is
skipped.

## Control

Arm S, the shipped incumbent, in the same process with the same harness.

## Time box

This run (one working day, 2026-12-21). No extension without asking Mark.

## Containment and budget

Branch `claude/project-thread-e38kc9`, files under `prospect/` plus an apparatus toggle in
`race_deadline` marked `PROSPECT APPARATUS`. No PR (apparatus never merges). Ephemeral in-memory
database, synthetic data only. No model or embedding spend. No change to `autumn-*` crates.

## Prior art checked

- #3839 (Bolt perf finding) and #3840 (merged harness `examples/bolt_mcp_read_overhead_workload.rs`):
  callgrind wrapped 148.2M vs inline 94.6M Ir for 2,000 calls (36.2%, ~26.8k Ir/call);
  strace: one `clone3` + ~19 thread-lifecycle syscalls per call. Wall time NOT measured; a pool
  NOT built or measured. Pool left as "needs a human decision".
- `src/mcp/server.rs` `dispatch_read_tool_limited` doc: "a quantifying micro-benchmark is a
  deferred (Lane-2) follow-up".
- Prospect ledger 2026-12-14 (#4046): MCP point lookup 88.5 us wall vs engine 3.2 us; the
  per-call worker named as a candidate; wall CV 15-30% on this VM.
- Searched open issues/PRs for a worker pool on the MCP timeout race: none.
