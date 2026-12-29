# ADR-0074: CI Commands in a `cargo xtask` Crate on smop

**Status:** Accepted
**Date:** 2026-12-11
**Deciders:** AletheiaDB Core Team
**Categories:** devops, build, testing
**Related:** [ADR-0071](0071-workspace-and-module-organization.md), [ADR-0035](0035-mutation-testing.md)

## Context

CI was 19 workflows. What each step ran was written inline in YAML: bash
blocks with `awk`, `grep`, `case` and arithmetic, plus Python and shell
scripts the steps called (the mutation gate and its tests, the uncovered-code
listings, the container smoke test). Feature sets and thresholds were
repeated between workflows, the `justfile` and the docs. Three problems
followed:

- A failing job could not be reproduced locally without copying the YAML by
  hand, and `${{ }}` expressions do not run outside Actions.
- Logic in YAML had no tests. The mutation gate had Python tests, but they
  ran only inside the mutants workflow.
- The same values lived in several places: the coverage feature set in two
  steps, `JOBS_PER_WEEK` in an env block and a matrix, the feature matrix in
  the `justfile`.

## Decision

### D1. One `xtask` crate holds every command CI runs

`crates/xtask` is a workspace member, never published, run with
`cargo xtask <command>` (an alias in `.cargo/config.toml`). A workflow job
sets up the runner (checkout, toolchain, caches, artifacts, uploads, GitHub
API actions) and calls one `cargo xtask` command per step. The command, its
features, thresholds and exit-code handling live in Rust.

- **Lanes** (`src/lanes.rs`) are the ordered command lists of the plain CI
  jobs: `test`, `lint`, `features`, `coverage`, `coverage-gate`, `docs`,
  `eval`, `nightly`, `miri`, and others. `cargo xtask ci <lane>` runs one;
  `--only`, `--skip` and `--dry-run` select and preview steps;
  `cargo xtask list` prints them all.
- **Tasks** with logic are modules: `mutants` (plan, shard, gate,
  summarize), `release` (preflight, notes, assets, publish, bump type),
  `bench`, `fuzz`, `coverage` (uncovered functions and lines),
  `docker_smoke`, `quickstart`, `disk`.
- Under GitHub Actions each lane step is a log group, a failure is an error
  annotation, and the lane writes a summary table to the job summary.

It lives in `crates/` like every other member (ADR-0071), follows the same
layout and lint rules, and uses `anyhow` for errors.

### D2. smop for the scripting layer

[smop](https://crates.io/crates/smop) 0.4 with `default-features = false`
and only `sh` and `fs`. `sh` is a command builder with echo, tee to a file
(`log_stdout`), `capture`, and errors that name the command line; `fs` gives
file errors with the path. `sh` adds no dependency, and `fs` adds `tempfile`,
already in the lockfile. The autumn workspace uses the same crate and feature
set for its xtask, so both repositories script the same way.

The other dependencies are `clap` (derive, env), `serde_json` and `toml`, all
already in the lockfile. xtask builds at the start of every job, so its
dependency list stays short.

### D3. Ported, wrapped, and left in YAML

Ported to Rust, with tests, and the originals deleted:

- `.github/scripts/mutants_gate.py` and its test file. Every Python test case
  is a Rust test in `src/mutants/gate/tests.rs`.
- `scripts/uncovered_functions.py`, `scripts/uncovered_lines.py`.
- `scripts/docker-smoke.sh`.
- Every inline bash block: release preflight and notes, mutants planning and
  exit-code mapping, weekly rotation, LDBC summary, Pages assembly, quickstart
  TTFQ timing, fuzz summary, disk reclaim, bump type.
- The `just check-features` list (the recipe now calls the lane).

Called through xtask but still Python, to port in later PRs:
`scripts/generate_benchmark_tables.py` (`cargo xtask bench tables` and
`report`), `scripts/onramp/clean_room_snippets.py`
(`cargo xtask quickstart snippets`),
`scripts/onramp/clean_room_typescript.py`
(`cargo xtask quickstart typescript`), and the incumbents' `run_all.sh`
(`cargo xtask bench incumbents`). They are report generators and Docker
orchestration, not gates.

Left in YAML on purpose:

- Bot and orchestration workflows (`auto-merge`, `autonomous-dev`, `claude`,
  `code-health-scan`). They call the GitHub API through `gh` and actions, and
  have nothing to run locally.
- `python-wheels.yml` (maturin-action) and `ts-sdk.yml` (npm scripts). Their
  build tools are already the task runners for those languages, and a Rust
  build in front of a Node or Python job adds time and nothing else. The
  exception is the `first-use-docs` job in `ts-sdk.yml`, which builds the
  server anyway.
- `security` in `ci.yml`: the rustsec action posts check annotations.
- Tool installs (`cargo binstall`, `taiki-e/install-action`), caches,
  artifact uploads and downloads, and release-asset uploads.

### D4. Tests keep the workflows and xtask in step

`src/tests.rs` reads `.github/workflows/*.yml` and fails when a
`cargo xtask` call does not parse, a workflow names an unknown lane, a lane is
in no workflow, the weekly mutants matrix disagrees with `JOBS_PER_WEEK`, the
fuzz matrix disagrees with `fuzz::TARGETS`, or a workflow still calls a
deleted script. Other tests check every `semantic-*` feature is in the
feature matrix, every bench xtask names is a `[[bench]]`, the committed gate
config parses, and the tree passes its own release preflight.

### D5. xtask is not mutated

`.cargo/mutants.toml` excludes `crates/xtask/**`. It drives cargo-mutants
itself, and it has none of the features in the mutants feature set, so a
mutant build of it fails before any test runs.

## Consequences

- `cargo xtask ci <lane>` reproduces a CI job locally, with the same
  commands and features.
- Each job compiles xtask first, about 30 to 60 seconds cold. The cargo
  caches keep it warm in the jobs that have them. Jobs that had no Rust step
  (`docker` smoke, release preflight and notes, the mutants gate and
  aggregate jobs) now install the stable toolchain.
- `cargo clippy --workspace` lints xtask with the workspace lint policy.
- A change to a feature set, a threshold or a bench list is a Rust change
  with a test, in one place.

## Alternatives considered

- **xshell** or plain `std::process::Command`: smop covers the same ground
  with tee, capture and contextual errors built in, and the autumn workspace
  already uses it.
- **Keep `just` as the entry point**: `just` is another tool to install on
  every runner, its recipes are shell, and they cannot be unit tested.
- **Keep the logic in YAML and test it with actionlint**: catches syntax,
  not behavior.
