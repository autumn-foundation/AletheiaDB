# ADR-0035: Mutation Testing with cargo-mutants

**Status:** Accepted
**Date:** 2026-02-07
**Deciders:** madmax983, Claude
**Categories:** Testing, CI/CD, Quality Assurance

## Context

AletheiaDB has 2,490 tests and 86.45% line coverage, meeting our quality thresholds. However, code coverage only measures whether code was *executed* during tests — it does not measure whether tests actually *assert correctness*. A test that calls a function but never checks its return value achieves 100% coverage while catching zero bugs.

Mutation testing addresses this gap by introducing small changes (mutants) to source code — flipping conditions, replacing return values, removing statements — and checking whether at least one test fails. A surviving mutant reveals a test gap: code that is executed but not meaningfully validated.

Key motivations:

1. **Test quality validation**: Coverage says "this code ran", mutation testing says "this code is actually tested"
2. **Correctness-critical domain**: Bi-temporal invariants, ACID guarantees, and graph consistency require tests that truly verify behavior, not just exercise paths
3. **Regression confidence**: Surviving mutants in WAL, MVCC, or temporal logic could mask real bugs
4. **CI integration need**: Must be practical for both PR feedback and comprehensive weekly analysis

## Decision

We will adopt **cargo-mutants** for mutation testing with a two-tier CI strategy:

### Tool Choice: cargo-mutants

We will use [cargo-mutants](https://mutants.rs/) as our mutation testing tool.

- Pure Rust, cargo-native — no JVM or external runtime
- Supports `--in-diff` for incremental testing of only changed code
- Supports `--shard` for parallelizing full runs across CI runners
- Configurable exclusions via `.cargo/mutants.toml`
- Active maintenance and Rust ecosystem alignment

### CI Strategy: Two Tiers

**Tier 1 — PR Diff (on every pull request):**
- Runs `cargo mutants --in-diff` against only the changed code
- Informational only (`continue-on-error: true`) — does not block merge
- Provides fast feedback on whether new/modified code has meaningful test coverage
- Results uploaded as artifacts and summarized in GitHub job summary

**Tier 2 — Full Sharded (weekly schedule + manual dispatch):**
- Runs full mutation testing sharded across 4 CI runners (`--shard k/4`)
- Comprehensive mutation score tracking for the entire codebase
- Per-shard artifacts uploaded for analysis
- Can be triggered manually via `workflow_dispatch`

### Exclusions

Low-value mutation targets are excluded via `.cargo/mutants.toml`:
- `benches/**`, `examples/**`, `tests/**` — not production code
- `src/mcp/**` — IO-heavy MCP server, validated via integration tests
- `Display`/`Debug` impls and `fmt` methods — formatting output rarely has correctness implications

### Local Recipes

Three `just` recipes for local mutation testing:
- `just mutants` — full run
- `just mutants-diff` — uncommitted changes only
- `just mutants-branch` — changes vs trunk

## Consequences

### Positive

- **Identifies weak tests**: Finds code where tests execute but don't assert, revealing false confidence from coverage metrics
- **Targeted PR feedback**: `--in-diff` keeps PR runs fast by only testing changed code
- **Scalable full analysis**: Sharding across 4 runners makes weekly full runs practical
- **Non-blocking adoption**: PR runs are informational, so adoption doesn't slow development velocity
- **Local developer workflow**: `just mutants-diff` enables pre-push mutation testing on changed code
- **Complements existing coverage**: Works alongside cargo-llvm-cov, not replacing it

### Negative

- **CI cost**: Weekly full runs consume significant runner minutes (4 parallel 90-minute jobs)
- **False positives**: Some surviving mutants are genuinely equivalent (e.g., changing `>=` to `>` in a context where equality never occurs) — requires triage
- **Slow local runs**: Full `just mutants` is impractical for quick iteration; use `mutants-diff` or `mutants-branch` instead
- **New tool dependency**: Adds cargo-mutants (via cargo-binstall) to CI toolchain

### Neutral

- **Informational-only on PRs**: Surviving mutants on PRs don't block merge — this is intentional during adoption but could be tightened later
- **Timeout tuning**: `timeout_multiplier = 3.0` may need adjustment as the test suite evolves
- **Exclusion scope**: MCP server exclusion may be revisited if integration test coverage improves

## Alternatives Considered

### Alternative 1: mutagen (Rust mutation testing)

An older Rust mutation testing tool using compiler plugin injection.

**Rejected because:**
- Requires nightly Rust compiler
- Less actively maintained than cargo-mutants
- No `--in-diff` support for incremental testing
- No built-in sharding for CI parallelization

### Alternative 2: Coverage-only (status quo)

Continue relying solely on line/function/region coverage thresholds.

**Rejected because:**
- Coverage does not validate assertion quality
- A test with zero assertions achieves full coverage while catching zero bugs
- For a database with ACID guarantees, "code was executed" is insufficient — "code was verified" is the bar

### Alternative 3: Blocking mutation testing on PRs

Require all mutants to be caught before merging.

**Rejected because:**
- Equivalent mutants create unavoidable false positives
- Would significantly slow PR velocity
- Better to adopt incrementally: informational first, then tighten thresholds as the team builds experience with triage
- Can revisit once baseline mutation score is established

### Alternative 4: Single full run (no sharding)

Run the full mutation test suite on a single runner.

**Rejected because:**
- Full runs on a large codebase easily exceed GitHub Actions' 6-hour job limit
- Sharding across 4 runners keeps each shard under 90 minutes
- Parallel execution provides results faster

## Implementation Notes

### Installation

cargo-mutants is installed via `cargo-binstall` in CI (pre-built binaries, no compilation):

```yaml
- uses: taiki-e/install-action@cargo-binstall
- run: cargo binstall --no-confirm cargo-mutants
```

Locally: `cargo install cargo-mutants` or `cargo binstall cargo-mutants`.

### Interpreting Results

Results are written to `mutants.out/` with these files:
- `caught.txt` — mutants killed by tests (good)
- `missed.txt` — mutants that survived (needs investigation)
- `timeout.txt` — mutants that caused test timeouts
- `unviable.txt` — mutants that failed to compile (neutral)

Focus on `missed.txt` — each entry indicates code where a behavioral change went undetected by tests.

### Future Considerations

- **Enforce mutation score**: Once a baseline is established, consider adding a minimum mutation score threshold
- **Per-module tracking**: Track mutation scores per module to identify weak areas
- **PR comments**: Add a bot that posts mutation results as PR comments for visibility
- **Revisit exclusions**: As MCP server tests mature, consider removing the `src/mcp/**` exclusion

## Addendum (2026-07-08): Weekly run was broken since inception; PR gate added

An audit found that the implementation shipped by PR #888 diverged from this
ADR in several ways, and that the weekly run had **failed on every scheduled
execution since it was introduced** (all 22 runs):

1. **0-indexed shard bug**: cargo-mutants shards are 0-indexed (`--shard 0/4`
   … `--shard 3/4`), but the workflow matrix passed `1..4`. Shard `4/4`
   errored immediately ("shard k must be less than n") and shard 0 never ran.
2. **Timeout far too small**: with ~12,000 mutants (~3,000 per shard at
   4 shards) and ~4–5 minutes per mutant on CI runners, the 90-minute
   timeout covered only ~20 mutants per shard. A true full run was never
   feasible in this shape.
3. **`.cargo/mutants.toml` never shipped**: the exclusions described in this
   ADR (benches/examples, `src/mcp/**`, `Display`/`Debug` fmt impls) were
   never actually in effect.

What changed (2026-07-08):

- **PR gate**: the PR-diff job is no longer informational. It computes a
  mutation score over the diff's mutants —
  `(caught + timeout) / (caught + timeout + missed) × 100` — and fails below
  the threshold in `.github/mutants-gate.toml` (with a `min_mutants` floor to
  avoid small-sample noise). This realizes the "enforce mutation score"
  future consideration above. The threshold now exists and is maintained in
  that one file.
- **Weekly run redesigned as a rotating sample**: 12 of 96 shards per week
  with `--sharding round-robin` (the default `slice` sharding is contiguous
  and would bias the sample), 0-indexed shard math, and a 350-minute
  timeout. The epoch week and rotating start are pinned once per run by a
  setup job (so shard re-runs across the epoch-week boundary stay in their
  window). An aggregate job combines the 12 shard artifacts into a published
  project-wide score estimate (`mutants-weekly-score` artifact), marked
  partial when shards are missing; the rotating window covers all 96 shards
  approximately every 8 weeks (cron pauses on repo inactivity, failed weeks
  skip their window, and code churn reassigns round-robin positions). The
  shard-count geometry is provisional pending measured per-mutant nextest
  timing.
- **`.cargo/mutants.toml` created**, excluding only `Display`/`Debug` `fmt`
  impls. Deliberate deviation from the original ADR text: `src/mcp/**` is
  **not** excluded — it is the actively developed LLM-facing surface and
  must stay under mutation pressure (the exclusion this ADR described never
  shipped anyway). Benches/examples/tests need no exclusion; cargo-mutants
  does not generate mutants there by default.
- Both CI paths now run tests via `--test-tool nextest`.

### Addendum (2026-12-28): weekly geometry from measured times (Issue #4268)

The tree grew from about 12,000 to 28,547 mutants, and a mutant costs 6 to 9
minutes on average, depending on the runner. With 96 shards each weekly job
had 289 mutants and tested 34 to 56 before the 350-minute limit cancelled it.
Shards test in module order, so `src/storage`, `src/mcp` and `src/cypher` were
never reached, and the score was still published as a full estimate.

- **1200 shards**, about 24 mutants each. The slowest runner needs about 4.3
  hours. That leaves room for timeouts, and for growth to about 40,000 mutants.
- **The 12 shards of a week are 100 apart**, not adjacent. Adjacent round-robin
  shards test groups of 12 neighbors: on this tree 28 files a week. Spaced
  shards test every 100th mutant: 210 files.
- **A shard that did not test its whole list makes the score partial.** The
  aggregate compares the outcomes with `mutants.json`.
- Cost: a full rotation takes 100 weeks. The runner time does not grow. More
  jobs per week (`JOBS_PER_WEEK`) shorten the rotation.

## References

- PR #888: Implementation
- [cargo-mutants documentation](https://mutants.rs/)
- [cargo-mutants exit codes](https://mutants.rs/exit-codes.html)
- [Mutation Testing overview (Wikipedia)](https://en.wikipedia.org/wiki/Mutation_testing)
- ADR-0015: CI/CD Automation Workflow
- TESTING.md: Testing and coverage guide
