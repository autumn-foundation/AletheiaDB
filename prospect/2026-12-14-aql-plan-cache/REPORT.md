# ⛏️ Prospect: would a prepared-plan cache pay for AQL? (undetermined: M_worst 26.0% vs 20% cleared, MCP share unresolved)

APPARATUS BRANCH `claude/project-thread-2gm3qn`. NON-PRODUCTION. NEVER MERGES.

## 🎯 Question

Does skipping the AQL front end (lex, parse, convert, plan) cut per-statement
cost by at least 20% on the repo's small-AQL shapes, even with a perfect cache?
And is that saving still at least 10% of a call through the MCP `query` tool?

- **Decision:** charter a prepared-statement / plan cache for `execute_aql` and
  the MCP `query` tool (Ledger's "ask Mark first" target), an embedded-only
  `prepare`/`execute_prepared` API, or close the idea.
- **Decider:** Mark.

## ⚖️ Pre-registration

- `PREREGISTRATION.md`, commit `4266770` (before any apparatus or measurement).
- Lines: pursue if M >= 20% and K >= 10%; embedded-only if M >= 20% and K < 10%;
  kill if M < 20%. M = median over 6 classes of the ideal plan cache's saving.
  K = that saving as a share of an MCP `query` call.
- `RECHARTER.md` (commit `cda9a8f`): run 1 in wall time failed the noise check
  (control CV > 10% in 5 of 6 classes), so the measurement moved to callgrind
  instruction counts, as the pre-registration says.
- `RECHARTER-2.md` (commit `6807b36`): callgrind set 1 failed its own 2% spread
  check on 2 controls. **Disclosure:** re-charter 2 was written after seeing
  set 1 (median M 27.4%). The lines did not move, and the new rule is
  stricter: it takes the worst run pairing (M_worst), not a median, and it
  measures the shipped MCP path for K, which set 1 lacked.

## 🔍 Prior art

- No plan, statement or query cache exists in `src/`. The
  `parse_query_with_params` doc says params "enable query plan caching", but
  nothing uses them for that, and MCP binds `params` only for Cypher.
- Ledger `docs/performance/ledger/asof-traversal.md`: parse 13.8% and plan 5.8%
  of the AS OF traversal mix (prediction: borderline). Bolt #3831/#3832 looked
  at the Cypher evaluator, not the front end.
- Bolt #3840: the MCP default-limits wrapper spawns one OS thread per read
  call, about 26,800 user-space instructions per call plus about 18 syscalls.
- No GitHub issue or PR proposes a plan cache.

## 🧪 Apparatus

- `examples/prospect_aql_plan_cache_assay.rs`: fixture copied from the Ledger
  AS OF traversal harness (3000 nodes, 36,697 writes, 10,957 edges, skewed
  versions, retractions, deletes). 6 classes × 200 statements, with probe, hub
  and day rotating per statement.
- Arms: **C** `execute_aql(text)` (control, as shipped); **P** a parsed `Query`
  cached; **PP** a `PhysicalPlan` cached, run through a hidden
  `__prospect_execute_planned` hook in `src/db/query.rs` that mirrors
  `execute_query` (same limits and executor construction); **MCP**
  `dispatch_tool_json("query", aql)`.
- Validity: C, P and PP rows have equal digests for all 1,200 statements
  (checked once per wall-time process before timing; exit 2 on mismatch; never hit).

**Stubs list (the limits of what was proved):**

1. The cache is ideal: a 100% hit rate, with no hashing, lookup, eviction or
   miss cost.
2. Plans are planned once on fresh statistics. A real cache must invalidate
   them when stats, indexes, schema constraints or namespaces change. No
   stale-plan cost or invalidation cost was measured.
3. The plan is cloned per call. An `Arc`-shared plan might be cheaper, but the
   executor takes the plan by value.
4. There is no namespace scope and no per-call limit override.
5. One thread only, with no concurrent writers. The Async WAL fixture build
   finished before timing.
6. The callgrind MCP arm ran inline (`QueryLimitsConfig::disabled()`).
   `--toggle-collect` does not follow the shipped path's worker thread, so
   that path was measured in wall time only.
7. AQL only. Cypher has its own front end and was not measured.
8. **Hit rate is not modelled.** These statements differ in their literals, so
   a cache keyed on query text gets 0 hits in 5 of 6 classes. The label-scan
   class gets about 60%, because `age` repeats every 80 statements. Real hits
   need AQL `$params` on MCP, or literal auto-parameterization.
9. `label_where_limit` returns rows for only 100 of 200 statements. The arms
   agree on every row, so this is a fact about the fixture, not about the arms.

## 📊 Assay

Conditions: `cargo build --profile bench --features mcp-server`, rustc 1.97.0,
4 vCPU Intel Xeon @ 2.30 GHz (shared cloud VM), trunk `fa9e3d7`.

### Instructions per statement, callgrind, 5 runs (re-charter 2, carries M)

| class | C Ir/stmt (min-max) | P | PP (min-max) | MCP inline | save P | save PP mid | worst | best | K upper (inline) |
|---|---|---|---|---|---|---|---|---|---|
| cur_point | 34,749 (34,749-35,237) | 24,174 | 16,617 (16,580-16,623) | 101,473 | 30.4% | 52.2% | 52.2% | 52.9% | 17.9% |
| cur_1hop | 78,845 (75,994-79,175) | 61,332 | 50,284 (49,755-50,503) | 181,244 | 22.2% | 36.2% | 33.5% | 37.2% | 15.8% |
| asof_1hop | 88,098 (86,032-89,502) | 67,153 | 57,914 (56,937-58,257) | 188,651 | 23.8% | 34.3% | 32.3% | 36.4% | 16.0% |
| asof_hub_in | 832,785 (830,745-835,917) | 814,458 | 804,383 (799,517-806,100) | 1,635,269 | 2.2% | 3.4% | 3.0% | 4.4% | 1.7% |
| asof_2hop | 186,608 (185,832-188,056) | 161,852 | 148,569 (146,617-149,309) | 375,679 | 13.3% | 20.4% | 19.7% | 22.0% | 10.1% |
| label_where_limit | 606,575 (604,665-629,113) | 592,600 | 573,438 (571,688-575,458) | 752,041 | 2.3% | 5.5% | 4.8% | 9.1% | 4.4% |

**M_worst = 26.0%**, M_mid = 27.3%, M_best = 29.2% (line 20%). The median
saving from caching only the parse step is 17.7%, below 0.8 × M_mid = 21.9%, so
planning is a real part of the win: a text-to-`Query` cache alone would not be
enough. The K upper bound on the inline MCP path is 12.9%.

Worst cases: the point lookup saves the most (52.2% even in the worst pairing).
The hub in-edge scan saves the least (3.0%). Heavy statements barely notice the
front end.

### Shipped MCP path, wall time, 7 runs × 2,000 statements (re-charter 2, carries K)

| class | C µs | P µs | PP µs | MCP shipped µs | CV C | CV MCP | save PP (wall) | K_ship |
|---|---|---|---|---|---|---|---|---|
| cur_point | 3.21 | 2.45 | 1.77 | 88.54 | 6.4% | 15.8% | 44.9% | 1.6% |
| cur_1hop | 8.98 | 7.23 | 5.88 | 119.10 | 18.7% | 7.9% | 34.5% | 2.6% |
| asof_1hop | 12.47 | 10.93 | 8.77 | 127.30 | 31.8% | 13.4% | 29.7% | 2.9% |
| asof_hub_in | 105.24 | 99.87 | 97.18 | 467.28 | 18.7% | 17.1% | 7.7% | 1.7% |
| asof_2hop | 32.95 | 28.61 | 25.47 | 206.70 | 20.2% | 20.9% | 22.7% | 3.6% |
| label_where_limit | 152.21 | 144.26 | 138.79 | 395.93 | 18.5% | 21.4% | 8.8% | 3.4% |

K_ship median = 2.8%, but all 6 classes break the 10% CV line, so under the
registered rule **K_ship is undetermined**. Whole runs drift together on this
shared VM. In the most favourable cross-run pairing K reaches 15.3% (median),
so the noise could in principle hide a 10% share.

### All other runs (variance is a result)

- Run 1 (`runs.tsv`, wall time, 200 statements per class): median M 22.3%,
  K 1.7%. Invalid: control CV over 10% in 5 classes.
- Callgrind set 1 (`callgrind.tsv`, 2 runs): median M 27.4%, K upper bound
  12.5%. Invalid: controls cur_1hop (3.9%) and asof_1hop (2.4%) were over the
  2% spread line. Callgrind is not fully deterministic here, probably because
  of per-process `HashMap` seeds.
- Not registered, descriptive only: adding Bolt #3840's 26,800 Ir per call for
  the wrapper to the inline MCP denominator gives about 11.6% median in
  instructions. So in instructions, the MCP share sits near the 10% line. In
  wall time it is far below it, because thread creation and syscalls (which
  callgrind does not count) make the shipped call about 28× the engine call on
  a point lookup (88.5 µs against 3.2 µs).

## 🏁 Verdict: **undetermined**

By the re-charter-2 rule, M_worst = 26.0% clears the 20% line, and K_ship is
undetermined. So the overall verdict is undetermined. The one number:
**26.0% vs 20%** (the embedded front end is worth caching on small statements).
The MCP share is unresolved: 2.8% in wall time on a noisy VM, against a 12.9%
upper bound in instructions.

What is decided, and what is not:

- **Decided:** on small embedded AQL statements, an ideal plan cache saves at
  least a quarter of the instructions (52% on point lookups). Caching the parse
  alone is not enough. On heavy statements (hub scans, label scans) it is
  irrelevant (3-5%).
- **Not decided:** whether that matters on the MCP path. Even if it did, a
  text-keyed cache would get roughly 0 hits there, because MCP AQL has no
  `$params` and agents vary literals (stub 8). So an MCP plan cache is
  **two** features: AQL params on MCP (or auto-parameterization), plus the
  cache and its invalidation (Keystone ADR).

## Re-charter / shelf

- **Re-charter 3 (cheap, about 30 min of machine time):** run re-charter 2's
  wall-time half unchanged on a quiet host (the self-hosted benchmark runner,
  or Mark's machine) until each class's CV is at or below 10%. That settles
  K_ship. If K_ship < 10%, the verdict becomes pursue-embedded-only. If it is
  at least 10%, it becomes pursue, conditional on a hit-rate plan.
- **Shelf trigger:** revisit if MCP gains AQL `$params`, or if an embedded user
  asks for `prepare()`.
- **Larger lever seen on the way (a separate question, not this verdict):** on
  the shipped MCP path, a point lookup costs 88.5 µs, of which the engine
  (front end included) is 3.2 µs. The per-call worker thread (Bolt #3840) and
  JSON shaping dominate. "Does a pooled or reused timeout worker cut MCP
  point-lookup latency by at least 50%?" is the next assay candidate.

## 💰 Cost to productionize

Not applicable (no pursue). If re-charter 3 resolves to pursue-embedded-only,
the line items come from the stubs: a `Prepared` handle (stubs 1 and 3), plan
invalidation on stats, index and constraint epochs (stub 2, Keystone ADR), scope
and limits rebinding at execute time (stub 4), a concurrency test (stub 5), and
a bench pinned by Ledger and Bolt.

## 🔬 Reproduce

```text
git checkout claude/project-thread-2gm3qn
cargo build --profile bench --features mcp-server --example prospect_aql_plan_cache_assay
# wall time, shipped MCP path (K_ship)
PROSPECT_REPEAT=10 target/release/examples/prospect_aql_plan_cache_assay > runs-2.tsv
python3 prospect/2026-12-14-aql-plan-cache/analyze_wall2.py runs-2.tsv
# instruction counts (M), 5 runs, about 21 min
RUNS=5 OUT=callgrind-2.tsv prospect/2026-12-14-aql-plan-cache/run_callgrind.sh
python3 prospect/2026-12-14-aql-plan-cache/analyze_callgrind2.py callgrind-2.tsv
```

Apparatus is archived on the branch. It has no pull request and never merges.
