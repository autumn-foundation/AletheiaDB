# ⛏️ Prospect: does a persistent worker pool cut MCP read latency by 30%? (undetermined: R_worst 29.7% vs 30%; 4-caller throughput 6.05x vs 0.95x line)

## 🎯 Question

Under the shipped default `QueryLimitsConfig` (30 s timeout), `race_deadline` in
`src/mcp/server.rs` spawns one OS thread per call of the `query` tool and of the 13
`RESOURCE_LIMITED_READ_TOOLS`. Does a persistent worker pool, bounded by the same
`max_in_flight_queries` cap, cut the wall-clock latency of a cheap MCP read by at least 30%,
without losing throughput under concurrent callers and without changing the timeout and
in-flight-slot semantics?

- Decision: whether to build the pool, the "needs a human decision" step left open by #3839
  (closed when the #3840 harness merged).
- Decider: Mark.

## ⚖️ Pre-registration

Commit `81f5493` (`prospect/2026-12-21-mcp-worker-pool/PREREGISTRATION.md`), before any apparatus
code or measurement.

- PURSUE if all hold: W1 R_worst >= 30%; W3 T_worst >= 0.95; W4 passes (a)-(d).
- KILL if any holds: W1 R_med < 15%; W3 median throughput ratio < 0.95; W4 fails in a way a
  bounded pool cannot fix.
- UNDETERMINED otherwise.
- R_med = 1 - median_p(med_P) / median_p(med_S); R_worst = 1 - max_p(med_P) / min_p(med_S);
  T_worst = min_p(tput_P) / max_p(tput_S). 5 processes, arm order rotated each round.

## 🔍 Prior art

- #3839 and #3840 (Bolt): callgrind 148.2M vs 94.6M Ir for 2,000 `get_node_at_time` calls
  (36.2%, about 26.8k Ir per call), one `clone3` and about 19 thread-lifecycle syscalls per call.
  No wall time, and no pool built or measured.
- `dispatch_read_tool_limited` doc comment: the quantifying micro-benchmark is "a deferred
  (Lane-2) follow-up".
- Prospect ledger 2026-12-14 (#4046): MCP point lookup 88.5 us wall vs 3.2 us in the engine.
- No open issue or PR proposes a pool.

## 🧪 Apparatus

- `src/mcp/server/prospect_pool.rs`: process-global pool. A worker takes jobs from one
  crossbeam channel. `submit` reserves an idle worker or starts a new one. A panicking job is
  caught, and its result sender drops while it unwinds, so the caller still sees `WorkerDied`.
- `race_deadline`: the same job closure goes to `prospect_pool::submit` when arm P is on, and
  to `std::thread::spawn` otherwise. The caller side (mpsc `recv_timeout`) is unchanged.
- `src/mcp/server/prospect_pool_tests.rs`: W4 semantics probe, run once per arm.
- `examples/prospect_mcp_worker_pool_assay.rs`: W1, W2 and W3 timing harness, using the
  #3840 fixture (800 `Person` nodes, 4 extra versions each), with arms S, P and I in one process.

Stubs list (what this does not prove):
1. The pool is global to the process, not per server. A real build would make it per server
   or share it on purpose.
2. Idle workers never exit. Under bursts the pool grows past the number of concurrent
   callers (12 to 14 threads for 4 callers in W3, because a worker frees its in-flight slot
   before it marks itself idle). The in-flight cap (64) still bounds it.
3. OS threads only. #3839 also asked whether rmcp/autumn-web should use an async-aware pool;
   that was not measured.
4. Measured in-process through `dispatch_tool_json`, so stdio, HTTP and JSON-RPC framing are
   not counted. Wall share on the real transports is therefore lower than shown here.
5. The caller still waits on `std::sync::mpsc::recv_timeout`. A different handoff (for
   example a oneshot with a futex-only wait) was not tried.
6. The HTTP `/query` surface has its own spawn-per-call race. It was not touched.

## 📊 Assay

Conditions: cloud sandbox VM, 4 vCPU, 15 GB, kernel 6.18.44, shared tenancy; rustc 1.97.0;
`--profile bench`. W1 and W3 were built with `mcp-server`, W2 with `mcp-server,cypher` (W2's
Cypher query needs the feature; I found that at the first W2 run, and it is the one deviation).
Each process ran 1 warm-up round (discarded) and then 20 rounds of 1,000 calls per arm (W2: 200
calls). W3 ran 5 rounds of 4 threads x 2,000 calls per arm. All runs are in `runs.tsv`; none
were dropped.

### W1 (primary): `get_node_at_time`, one caller, median per-call wall (ns)

| proc | S (spawn) | P (pool) | I (inline) |
|---|---|---|---|
| 0 | 54,609 | 36,965 | 3,345 |
| 1 | 53,518 | 36,508 | 3,274 |
| 2 | 53,368 | 35,700 | 3,187 |
| 3 | 52,613 | 36,109 | 3,248 |
| 4 | 54,215 | 35,809 | 3,301 |

- **R_med = 32.5%** (line: >= 15% so not a kill). **R_worst = 29.7%** (line for pursue: >= 30%,
  missed by 0.26 points).
- The spread between processes is 3.5 to 5.0% per arm, well under the 25% noise rule.
- p99 for S is about 170 us and for P about 78 us. CPU time per call (user + sys, whole
  process) is 75.2 us for S, 39.9 us for P and 3.6 us for I.
- The pool recovers only **35%** of the gap between spawn and inline (17.4 of 50.2 us). Each P
  call still costs about 33 us more than inline: two cross-thread wakeups (job to worker,
  result to caller) on this VM.

### W2 (informational, no line): Cypher label scan through `query`, median ns

S 141,941 (range 120,534 to 146,093) · P 91,101 (85,758 to 91,616) · I 45,649 (42,980 to
46,956). R_med 35.8%, R_worst 24.0%. S spread was 21% (under the 25% rule). On this heavier
call the gap between spawn and inline is larger (96 us vs 50 us), which fits #3839's finding
that a fresh thread pays for a new malloc arena. The pool recovers 53% of it.

### W3 (worst case): 4 concurrent callers, calls per second (median of 5 rounds)

| proc | S | P | I |
|---|---|---|---|
| 0 | 15,772 | 102,605 | 810,866 |
| 1 | 15,785 | 103,239 | 801,342 |
| 2 | 14,168 | 95,503 | 543,264 |
| 3 | 15,241 | 96,845 | 732,372 |
| 4 | 15,135 | 104,889 | 749,591 |

- **T_worst = 6.05** (line: >= 0.95). The median ratio is 6.73.
- With 4 callers, spawning gives *less* throughput (about 15k calls/s) than one caller does
  (about 18.7k calls/s from W1's 53.5 us). Spawning threads serializes in the kernel, so the
  shipped MCP read path stops scaling at about 15k cheap reads per second on this host,
  whatever the number of callers.

### W4 (semantics probe): pass, both arms

`cargo test --features mcp-server --lib prospect_pool_w4 -- --test-threads=1`: 2 passed. With
cap 2: (a) a timed-out call keeps its slot until its closure ends; (b) a third call at the cap
is refused; (c) 50 later calls succeed and the pool grows by no more than 2 threads; (d) a
panic gives `WorkerDied`, the slot is released, and the pool serves the next call.

## 🏁 Verdict: UNDETERMINED, against the pre-set line

The latency line was missed at the worst pairing (29.7% vs 30%) and cleared at the median
(32.5%). The throughput line was cleared about 6 times over (6.05 vs 0.95), and the semantics
probe passed. Under the registered rule this is undetermined, not pursue.

What the decider can act on: the case for a pool is **throughput under concurrent callers**
(6x), not single-call latency (about a third). For single-call latency, a pool is the wrong
tool: it leaves about 33 us of the 50 us gap, and that cost is the cross-thread handoff itself.

Re-charter, choose one:
1. **Quiet-host rerun of W1 only** (same binary and lines): the self-hosted bench runner or
   Mark's machine, 5 processes. Pursue if R_worst >= 30% there, kill if R_med < 15%. Cost: one
   run of the reproduce commands below. Rerunning on this VM until it passes is banned.
2. **New question (separate pre-registration, Keystone at charter):** would running the call
   on the caller's thread recover >= 80% of the spawn-to-inline gap, with the timeout enforced
   cooperatively (the engine deadline in `ResourceGuardIterator` already exists for `query`)?
   This changes what the timeout guarantees for tools that have no cooperative check, so it is
   an architectural question, not a Bolt patch.

Shelf trigger if neither is chosen: a throughput complaint or load test against
`aletheia-daemon` / autumn-web MCP reads, or a request for more than 10k MCP reads/s.

## 💰 Cost to productionize

Not drafted, because the verdict is not pursue. If Mark picks the pool anyway on the W3
result, the stubs list above is the line-item list. A real build must pass these gates: Bolt
(wall and throughput bench in CI, not callgrind alone), Warden (in-flight cap and pool growth
cannot be used for DoS; stub 2), Keystone (per-server pool ownership; the HTTP `/query` race
should share the design).

## 🔬 Reproduce

```
git fetch origin claude/project-thread-e38kc9 && git checkout <report commit>
cargo test --features mcp-server --lib prospect_pool_w4 -- --test-threads=1
cargo build --profile bench --example prospect_mcp_worker_pool_assay --features mcp-server,cypher
for p in 0 1 2 3 4; do for w in w1 w2 w3; do
  PROSPECT_W=$w PROSPECT_PROC=$p target/release/examples/prospect_mcp_worker_pool_assay > /tmp/${w}_$p.tsv
done; done
grep -h summary /tmp/w*_*.tsv
```
