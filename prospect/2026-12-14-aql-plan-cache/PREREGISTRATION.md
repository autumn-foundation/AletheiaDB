# ⛏️ Prospect assay 2026-12-14: would a prepared-plan cache pay for AQL?

APPARATUS BRANCH. NON-PRODUCTION. NEVER MERGES.
This file is committed before any apparatus code exists and before any
measurement. The numbers below do not move after data exists.

## Question (falsifiable)

On the repository's own small-AQL statement shapes, does skipping the AQL front
end (lex + parse + AST-to-Query conversion + planning) cut per-statement wall
time by at least 20%, even under a perfect (100% hit rate) cache?

It can come back *no*: if an ideal cache saves under 20%, no real cache (which
also pays for hashing, lookup, invalidation and misses) can clear the floor.

## Decision that consumes the answer

- **Decider:** Mark.
- **Decision:** whether to charter a prepared-statement / plan cache for
  `AletheiaDB::execute_aql` (and the MCP `query` tool, whose default language
  is AQL). Ledger's run log lists it as the next target "ask Mark first";
  `docs/performance/ledger/asof-traversal.md` says "Only the front end (no
  prepared-plan cache) is a single mechanism large enough to clear the floor,
  and that is a feature decision."
- **On yes (pursue):** charter the cache as a real build (Keystone ADR for
  invalidation, then Ledger/Bolt implement behind the usual gates).
- **On pursue-embedded-only:** charter only an embedded API (e.g. a
  `prepare()`/`execute_prepared()` pair), not an MCP-path cache.
- **On no (kill):** close the plan-cache idea; front-end costs are handled, if
  at all, by individual micro-optimizations (lexer `to_uppercase`, planner
  rule clones) that each must clear the floor on their own.

## Arms (same process, same fixture, same statement sequence)

- **C (control, incumbent):** `db.execute_aql(text)`, as shipped.
- **P (parsed-Query cache, upper bound):** `parse_query(text)` done before the
  timed region; timed region is `db.execute_query(query.clone())`.
- **PP (plan cache, upper bound):** `parse_query` + `QueryPlanner::plan` done
  before the timed region; timed region is a clone of the `PhysicalPlan`, the
  same limit resolution and executor construction `execute_query` does, then
  `QueryExecutor::execute`. This needs an apparatus-only hook in `src/db/query.rs`.
- **MCP (control on the agent path):** `AletheiaMcpServer::dispatch_tool_json`
  with tool `query`, `language: "aql"`, default `QueryLimitsConfig` (what ships).

Every arm drains every result row into a digest. Per statement, C, P and PP
must produce the same digest, or the run is invalid.

## Statement classes (6)

On the Ledger AS OF traversal fixture shape (skewed many-version graph):

1. `MATCH (n {id: X}) RETURN n.name` (current point lookup)
2. `MATCH (n {id: X})-[:KNOWS]->(f) RETURN f.name` (current 1-hop)
3. `AS OF 't' MATCH (n {id: X})-[:KNOWS]->(f) RETURN f.name`
4. `AS OF 't' MATCH (n {id: H})<-[:KNOWS]-(f) RETURN f.name` (hub in-edges)
5. `AS OF 't' MATCH (n {id: X})-[:KNOWS]->(m)-[:KNOWS]->(f) RETURN f.name`
6. `MATCH (n:Person) WHERE n.age = A RETURN n.name LIMIT 10` (label scan + filter)

Probe node, hub and day rotate per iteration exactly as the Ledger harness
does, so the literal text differs per call (a cache keyed by text would see
no repeats; the PP arm is therefore an upper bound, not a hit-rate model).

## Measurement

- `cargo build --profile bench`, single thread, this sandbox (4 vCPU Intel
  Xeon @ 2.30 GHz, rustc 1.97.0), `LEDGER`-shaped fixture with 3000 nodes,
  Async WAL fixture build (flush 100 ms) finished before timing.
- 7 runs. Each run: for every class, 200 statements per arm, arms interleaved
  per statement in rotating order (C, P, PP / P, PP, C / PP, C, P) to cancel
  drift. 1 untimed warm-up pass over all statements first.
- Per class and arm: total ns per run; the class value is the median over 7
  runs. Saving_X(class) = 1 - t_X / t_C.
- MCP: same statements, 7 runs, median. Estimated MCP saving(class) =
  (t_C - t_PP) / t_MCP (front-end cost is the same code on both paths).

## Criteria (set now)

- **Primary number M** = median over the 6 classes of Saving_PP.
- **Secondary number K** = median over the 6 classes of the estimated MCP saving.
- **Pursue:** M >= 20% and K >= 10%.
- **Pursue-embedded-only:** M >= 20% and K < 10%.
- **Kill:** M < 20%.
- **Shape note (not a gate):** if median Saving_P >= 0.8 * M, the cheaper
  text-to-Query cache captures most of the win and is the shape to build.
- **Validity:** C, P, PP digests equal for every statement. Control
  run-to-run coefficient of variation per class must be <= 10%; if two or more
  classes exceed it, the verdict is *undetermined* and the assay re-charters
  with instruction counts (callgrind) instead of wall time.
- **Worst cases reported:** the class with the largest and the smallest
  Saving_PP, both reported regardless of verdict.

The 20% floor is the same floor Ledger and Bolt apply to their own changes.

## Riskiest assumption first

That the front end is a large share of a small AQL statement. Prior art
predicts it is borderline: Ledger's callgrind profile of the AS OF traversal
mix put parse at 13.8% and plan at 5.8% of instructions (19.6% together).
So the ideal-cache upper bound is measured first; hit rate (no MCP AQL
parameters exist, so literal-varying text rarely repeats) is only examined if
the upper bound clears the floor.

## Time box and budget

One session (this run, 2026-12-14), about 4 hours. No model or embedding spend.
No real user data: a synthetic in-process fixture in a temp directory.

## Containment

Branch `claude/project-thread-2gm3qn`, directory `prospect/`. The apparatus
hook in `src/db/query.rs` is `#[doc(hidden)]` and apparatus-only. No pull
request is opened for this branch; it never merges.

## Prior art checked

- No plan, statement or query cache in `src/` (grep for plan cache / prepared /
  query_cache: only import and storage hits).
- `parse_query_with_params` doc comment says parameters "enable query plan
  caching", but no cache exists, and the MCP `query` tool only binds params
  for Cypher.
- GitHub issues and PRs: no plan-cache issue. #3831/#3832 (Bolt) note
  `execute_cypher` has no prepared-statement cache but measured evaluator
  costs, not the front end. Ledger `asof-traversal.md` (parse 13.8%, plan 5.8%).
- Cypher's front end is out of scope (separate parser and planner path).
