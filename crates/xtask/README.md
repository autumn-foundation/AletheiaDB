# xtask

AletheiaDB's CI task runner. Every command a CI job runs is here, so a
failing job reproduces locally with the same command. Run it with
`cargo xtask` from anywhere in the tree. It is never published. Why:
[ADR-0074](../../docs/adr/0074-ci-on-xtask.md).

```bash
cargo xtask list                          # every lane and its commands
cargo xtask ci lint                       # ci.yml's lint job
cargo xtask ci test --only server         # one step of a lane
cargo xtask ci coverage-gate --dry-run    # print the commands, run nothing
cargo xtask coverage functions lcov.info  # what the coverage run never hit
cargo xtask mutants gate --mutants-out mutants.out
cargo xtask release preflight --tag v0.4.0
cargo xtask --help                        # everything else
```

## Lanes

A lane is the ordered command list of one CI job, in
[`src/lanes.rs`](src/lanes.rs). Feature sets and the coverage threshold are
constants there and nowhere else.

| Lane | Workflow job |
| --- | --- |
| `test` | ci.yml `test` (every OS and toolchain cell) |
| `cypher-compat` | ci.yml `cypher-compat` |
| `lint` | ci.yml `lint` (fmt, then clippy with `-D warnings`) |
| `features` | ci.yml `feature-matrix`; also `just check-features` |
| `wasm` | ci.yml `wasm-check` |
| `audit` | ci.yml `security`: every committed `Cargo.lock` matches its manifests, then `cargo audit` on each; also `just audit` |
| `coverage`, `coverage-gate` | ci.yml `coverage`, before and after the Codecov upload |
| `docs`, `docs-quality` | docs.yml |
| `eval` | eval-harness.yml |
| `nightly`, `miri`, `profile` | nightly.yml |

`--only` and `--skip` take step ids; an unknown id is an error. A step marked
informational reports a failure as a warning and does not fail the lane.
Under GitHub Actions each step is a log group, a failure is an `::error::`
annotation, and the lane writes a summary table to the job summary.

## Tasks

| Command | Module | Used by |
| --- | --- | --- |
| `free-disk [--aggressive]` | `disk.rs` | jobs with large builds (Linux runners only) |
| `lockfiles` | `lockfiles.rs` | the `audit` lane |
| `coverage functions\|lines` | `coverage.rs` | the `coverage-gate` lane |
| `mutants plan\|shard\|check-jobs\|gate\|weekly-setup\|weekly-shard\|summarize` | `mutants.rs`, `mutants/gate.rs` | mutants.yml |
| `release preflight\|notes\|asset\|check-token\|publish\|bump-type\|version` | `release.rs` | release.yml, version-bump.yml |
| `release edge plan\|stamp\|publish` | `release/edge.rs` | edge.yml, python-wheels.yml (ADR-0075) |
| `bench criterion\|curated\|provenance\|mcp\|ldbc\|ldbc-summary\|incumbents\|tables\|report\|pages` | `bench.rs` | benchmark.yml, benchmark-selfhosted.yml, ldbc-bench-nightly.yml |
| `fuzz <target>` | `fuzz.rs` | fuzz.yml |
| `verus` | `verus.rs` | verus.yml |
| `docker-smoke [image]` | `docker_smoke.rs` | docker.yml |
| `quickstart demo\|snippets` | `quickstart.rs` | quickstart.yml |
| `docs redirect` | `main.rs` | the `docs` lane |

Commands that are gates exit 2 when the gate fails and 1 on an
infrastructure error (`mutants gate`), so a workflow can tell them apart.

## Adding a CI step

1. Add the command to a lane in `src/lanes.rs`, or a subcommand in
   `src/main.rs` backed by a module. Test the logic in that module's
   `tests.rs`.
2. Call it from the workflow as `cargo xtask ...` on one line.
3. `cargo test -p xtask` checks that every workflow call parses, every lane
   it names exists, and every lane is in some workflow.

Scripting uses [smop](https://docs.rs/smop) with only `sh` and `fs`. Keep
the dependency list short: every CI job builds this crate first.
