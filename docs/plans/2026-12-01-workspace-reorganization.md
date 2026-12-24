# Plan: Reorganize the Workspace to the Rust Project-Organization Defaults

**Status:** In progress (Phases 0–2 done)
**Date:** 2026-12-01
**Baseline:** `25a03a7` (release v0.3.0 + #3934)
**Reference:** the `rust-project-organization` skill (defaults measured from
tokio, tower, axum, ripgrep, regex, jiff, rust-analyzer), matklad's "Large
Rust Workspaces" and "Delete Cargo Integration Tests".

## Problem

The `aletheiadb` package is one crate with 432 source files and 435,860 lines.
Rustc compiles one crate as one unit, so every change rebuilds all of it. Each
of the 233 files in `tests/` is a separate test binary, and each binary links
that whole library. Most source files are larger than the size budget, and
about half of the lines in `src/` are test code. The lint configuration covers
one rust lint and no clippy lints. The CI clippy gate runs with the default
clippy lints only.

This plan gives the order of the changes, the rules for each change, and the
decisions that need an ADR. It does not change behavior. Each step is a
move-only commit followed by an edit commit.

## Audit (measured at the baseline)

### Crate and workspace

| Item | Measured | Default in the skill |
|------|----------|----------------------|
| Root manifest | `[package]` + `[workspace]`, `default-members = ["."]` | Virtual manifest, `crates/*` |
| Members | `crates/{aletheia-server, aletheia-eval, aletheia-bench-ldbc, autumn-spike}` | Folder name = package name (true for 3 of 4: `autumn-spike` holds `aletheia-autumn-spike`) |
| `[workspace.package]` | None. Each member sets its own `edition`, `rust-version`, `license` | Members inherit |
| `[workspace.dependencies]` | None. `autumn-web`, `axum`, `tower-http`, `tokio` are each declared in two or three manifests | One version for the workspace |
| `[workspace.lints]` | None. Root: `unexpected_cfgs` only. Members: empty `[lints.rust]` or `missing_docs` | Shared lints, `[lints] workspace = true` in every member |
| `lib.rs` lints | `#![warn(missing_docs, rust_2018_idioms)]` | Also `unreachable_pub`, clippy pedantic/nursery, `unwrap_used` |
| Root `Cargo.toml` | 1,052 lines: 31 features, 58 `[[bench]]`, 12 `[[example]]`, 1 `[[test]]` | — |

### Files

| Item | Measured | Budget |
|------|----------|--------|
| `src/**/*.rs` files | 432 | — |
| Median / p90 lines per file | 514 / 2,203 | tower p90 = 252, tokio p90 = 669 |
| Files > 500 lines | 225 (52%) | Review at 500 |
| Files > 800 lines | 156 (36%) | Split at 800 |
| Files > 5,000 lines | 9 | — |
| Lines in inline `mod tests { … }` | ~107,900 in 254 files | Tests in a sibling `tests.rs` |
| Lines in files named `*test*` | 81,686 | — |
| Files > 800 lines **without** their test modules | 79 | — |

Largest files (total lines; the second number excludes the trailing test module):

| File | Total | Without tests |
|------|------:|--------------:|
| `src/mcp/tests.rs` | 20,935 | (all tests) |
| `src/mcp/server.rs` | 14,630 | 12,434 |
| `src/cypher/tests.rs` | 10,080 | (all tests) |
| `src/query/executor/iterators.rs` | 8,912 | 5,344 |
| `src/db/rotation.rs` | 8,060 | 1,847 |
| `src/storage/historical/tests.rs` | 6,564 | (all tests) |
| `src/storage/wal/segment_reader.rs` | 6,216 | 2,365 |
| `src/bin/aletheia.rs` | 5,049 | 5,049 |
| `src/storage/historical/mod.rs` | 4,610 | 4,608 |
| `src/storage/current/mod.rs` | 3,737 | 3,380 |

### Module style

- 45 `mod.rs` files and 3 `foo.rs` + `foo/` pairs. There is no lint for the
  style.
- 4 `#[path = "..._tests.rs"]` attributes (`auth/store.rs`,
  `index_persistence/{operations,graph,tracker}.rs`). Contributors used them
  to put tests out of a leaf file without making a `mod.rs` directory. This is
  a sign that the `mod.rs` style is in the way (see D1).

### Tests

| Item | Measured |
|------|----------|
| `tests/*.rs` (each is a test binary) | 233 |
| `.rs` files under `tests/` | 311 (98,984 lines) |
| Top-level files with a file-level `#![cfg(...)]` | 57 |
| Files that use `#[serial]` | 18 |
| Files that use `CARGO_BIN_EXE_*` | 8 |
| Files that use `cfg(loom)` | 7 |
| Files that call `set_var` / `remove_var` | 1 |
| `[[test]]` targets with `required-features` | 1 (`lost_write_persist_race`) |

### Dependency direction between top-level modules

Counts of `crate::<module>` paths. A crate split must follow these edges.

| Module | Lines | Depends on (count) |
|--------|------:|--------------------|
| `core` | 36,512 | storage 21, observability 19, sql 13, cypher 9, db 8, encryption 4. The code edges upward are the `From` impls in `core/error.rs` and `core/error_code.rs`. The `db`/`tenant` counts are rustdoc links. `observability` has no dependencies, so it can sit below `core`. |
| `storage` | 102,537 | core 823, index 94, encryption 86, db 20 |
| `index` | 30,519 | core 140, storage 6 |
| `api` | 31,396 | core 325, storage 35, db 10 |
| `query` | 41,749 | core 329, storage 44, index 29, mcp 8 (doc links only) |
| `db` | 51,858 | core 477, storage 255, encryption 170, api 79, cypher 41, query 33, … |
| `cypher` | 21,977 | core 101, query 35, api 10 |
| `sql` | 5,894 | core 10, query 8 |
| `mcp` | 46,459 | core 209, db 36, experimental 24, query 19, api 19, … |
| `http` | 8,154 | core 101, observability 16, auth 13 |
| `encryption` | 6,088 | core 3, storage 1, config 1 |
| `observability` | 1,950 | none |
| `provenance_chain` | 3,396 | core 22 |
| `audit` | 2,310 | core 16, db 1 |

Facts that limit a crate split:

1. `core::error::Error` holds the error types of `sql`, `cypher`, `storage`,
   `encryption`, and `config` (`From` impls). These are the only code edges
   from `core` upward.
2. `AletheiaDB` has inherent methods that call subsystems (`execute_cypher`
   calls `cypher`, `tenant::TenantHandle::mcp_server` builds an MCP server).
   An inherent method cannot move to a crate above `AletheiaDB`.
3. `aletheia-server`, `python/`, `fuzz/`, and two member crates use
   `aletheiadb` by path. Public paths (`aletheiadb::mcp::AletheiaMcpServer`,
   `aletheiadb::Error`, …) must stay.

### Toolchain

- MSRV (`rust-version`): 1.92 (root), 1.97 (`aletheia-server`, required by
  autumn-web 0.11).
- The container used for this audit has rustc/clippy 1.97.
  `clippy::definition_in_module_root` (1.99) and the Cargo
  `unused_dependencies` lints (1.100) are not available there. CI uses
  `stable`.

### Lint debt

Measured with `cargo clippy --lib` (default features only, so `mcp`, `http`,
`cypher`, `sql` and the semantic cohorts are not in these counts) and
`-W clippy::pedantic -W clippy::nursery -W clippy::unwrap_used
-W clippy::expect_used -W clippy::mod_module_files -W unreachable_pub`:

| Finding | Count |
|---------|------:|
| All warnings | 6,226 |
| Fixable by `cargo clippy --fix` | 4,473 |
| `use_self` (structure name repeated) | 1,199 |
| `doc_markdown` (missing backticks) | 1,005 |
| `must_use_candidate` / `return_self_not_must_use` | ~650 |
| `missing_const_for_fn` | 519 |
| `uninlined_format_args` | 487 |
| `missing_errors_doc` / `missing_panics_doc` | ~520 |
| `unwrap_used` / `expect_used` in library code | ~170 |
| Casts that can truncate, lose sign, or lose precision | ~300 |
| `unreachable_pub` + `redundant_pub_crate` | ~180 |
| `too_many_lines` (> 100 lines per function) | 39 |
| `mod_module_files` | 30 |

The `--all-features` counts will be higher. Phase 1 measures them.

### Build and test baseline (Phase 0)

Measured on 2026-12-01 at `a9d42a7`, in a 4-core Linux container with
rustc 1.97.0, default features, `dev`/`test` profiles from the root
`Cargo.toml`. Cold numbers start from `cargo clean`.

| Measure | Result |
|---------|-------:|
| `cargo build --lib`, cold (all dependencies) | 142 s |
| — of which the `aletheiadb` crate | 31.4 s |
| — of which the `numkong` build script (C code) | 86.0 s |
| `cargo test --no-run` after the cold lib build | 510 s |
| Test executables built | 235 (232 `tests/*.rs`, lib unit tests, `aletheia` bin unit tests, 1 skipped by `required-features`) |
| Size of the test executables | 40.8 GB (median 229 MB, largest 412 MB) |
| **Incremental:** `touch src/core/id.rs`, then `cargo build --lib` | 12 s |
| **Incremental:** `touch src/core/id.rs`, then `cargo test --no-run` | **158 s** |
| Tests listed by `cargo test -- --list` | 7,216 |
| — library unit tests | 4,926 |
| — `aletheia` binary unit tests | 68 |
| — integration tests (`tests/`) | 1,687 |
| — doctests | 535 |

The incremental rows show the main cost: a one-line change rebuilds the
library in 12 s, and then 233 test binaries relink it in about 146 s more.
Phase 4 (one integration binary) targets that number, and the 40.8 GB of disk
the binaries take. Each later phase repeats these measurements in its PR.

## Goals and non-goals

**Goals**

- Faster builds and test runs: fewer test binaries, smaller units of
  compilation.
- Files that a reader can hold in mind: ≤ 300 code lines as the target,
  split above 800.
- One lint policy for every crate, enforced by CI.
- A crate map that shows the layers.

**Non-goals**

- No behavior change. No change to the WAL, `.albk`, or sidecar formats.
- No change to public paths in this plan, except where a decision below says
  so and the CHANGELOG records it.
- No rewrite. Moves and splits only.

## Rules for every step

1. **Move-only commit first.** Use `git mv`. Change only `mod` lines, `use`
   lines, and visibility (`pub(super)` / `pub(crate)`) as the move needs. Then
   make a second commit for any edit. A reviewer can check a pure move with
   `git diff -M --stat` and `git show --color-moved`.
2. **Keep public paths.** When a public item moves, add
   `pub use new::path::Item;` at the old location.
3. **Green after each PR:** `cargo fmt --all --check`,
   `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test`,
   the CI feature matrix, and `just coverage-check`. Coverage must not go
   down.
4. **One area per PR.** Do not move `storage` and `mcp` in the same PR. This
   keeps conflicts with concurrent feature work small.
5. **Record the effect.** Each phase records `cargo build --timings` and
   `cargo test --no-run` time before and after it, in the PR description.

## Decisions (each gets an ADR in Phase 0)

### D1. Module style: `foo.rs` + `foo/`, enforced by `clippy::mod_module_files`

The repository mostly uses `mod.rs` today (45 vs 3). But Phase 3 puts the
tests of about 250 leaf files into a sibling file. In the `mod.rs` style, each
leaf `bar.rs` must become `bar/mod.rs` + `bar/tests.rs`, which adds about 250
new `mod.rs` files. The four `#[path]` attributes above show that
contributors already avoid that. In the `foo.rs` + `foo/` style, `bar.rs`
stays and `bar/tests.rs` is added. Changing the 45 existing `mod.rs` files is
45 `git mv` commands in one move-only PR. Unique file names also help fuzzy
file search across 400+ files.

*Alternative:* keep `mod.rs` and enforce it with
`clippy::self_named_module_files` + `clippy::definition_in_module_root`
(1.99+). Not chosen: it gives 250 more `mod.rs` files.

### D2. Tests: sibling `tests.rs`, one integration binary

- Unit tests: `#[cfg(test)] mod tests;` in a sibling `foo/tests.rs`. Large
  test files split by subject in `foo/tests/` (as axum's `routing/tests/`).
  The 4 `#[path]` attributes go away.
- Integration tests: `autotests = false` and one `[[test]] name = "integration"`
  with `path = "tests/integration/main.rs"`. A file that needs a feature keeps
  its `#![cfg(feature = "...")]` as an inner attribute of its module file.
- A second binary, `tests/isolated/main.rs`, for tests that need their own
  process: `set_var`, process-wide counters that a test reads as exact values,
  and the process-wide adjacency-maintenance registry. Each module in it
  states why in one line.
- Tests that spawn the CLI (`CARGO_BIN_EXE_*`) and `loom` tests can be
  modules of the integration binary. `#[serial]` works across modules because
  `serial_test` locks are per process.
- `*.proptest-regressions` files move with their test files.

### D3. Lints: workspace lints with a ratchet

`[workspace.lints]` gets the set from the skill: `unreachable_pub`,
`missing_docs`, clippy `pedantic` and `nursery` (priority -1),
`unwrap_used`, `mod_module_files`, `unexpected_cfgs` with the existing
`loom`/`fuzzing` cfgs. CI uses `-D warnings`, so a lint at `warn` with any
current finding breaks CI. So each crate root starts with an allow list of the
lints that have findings today:

```rust
// Ratchet (docs/adr/0071): remove one entry per PR, never add one.
#![allow(clippy::too_many_lines, reason = "ratchet: Phase 5 splits these")]
```

One PR removes one entry and fixes its findings. Start with the entries that
`cargo clippy --fix` fixes (4,473 of the 6,226 findings), each in its own
commit, so a reviewer checks only the mechanical rewrite.

Two nursery lints are allowed in the workspace table, not ratcheted:

- `clippy::redundant_pub_crate`: it asks for `pub` where `unreachable_pub`
  asks for `pub(crate)`. The two lints contradict each other. tokio and axum
  keep `unreachable_pub`.
- `clippy::significant_drop_tightening`: it moves lock-guard drops. The
  lock-order contract in `CLAUDE.md` depends on where guards drop, so a
  mechanical fix is not safe. Review those sites by hand, not by lint.

`unsafe_code` stays
unrestricted at the workspace level (SIMD and lock-free code use it); add
`clippy::undocumented_unsafe_blocks` so each `unsafe` block has a `SAFETY:`
comment, as `CLAUDE.md` requires.

### D4. Workspace shape: virtual manifest + flat `crates/`

When the first crate is extracted (Phase 6), the root `Cargo.toml` becomes a
virtual manifest and the `aletheiadb` package moves to `crates/aletheiadb/`.
Folder name = package name: `crates/autumn-spike` becomes
`crates/aletheia-autumn-spike`. `fuzz/`, `python/`, and `vendor/` stay out of
the workspace. `default-members` keeps bare `cargo` commands scoped as they
are today, so CI gates do not change in meaning.

### D5. Crate split targets and order

Split only where the skill's triggers apply and the dependency direction
allows it. Leaves first:

| Order | Crate | Contents | Trigger | Blocker |
|------:|-------|----------|---------|---------|
| 1 | `aletheiadb-observability` | `observability/` | Heavy optional deps (OTel) | None (no outbound edges) |
| 2 | `aletheiadb-encryption` | `encryption/` | Heavy optional deps (AWS KMS, Vault) | 5 outbound edges to `core`/`storage`/`config` |
| 3 | `aletheiadb-cli` | `src/bin/*` + CLI-only deps (`clap`, `rustyline`) | Binary + library | `aletheia.rs` split first (Phase 5) |
| 4 | `aletheiadb-core` | IDs, temporal, property, interning, commit clock | Compile time; a small stable contract; Verus candidate | Fact 1: `core::error` must stop holding subsystem errors |
| 5 | `aletheiadb-mcp`, `aletheiadb-http` | `mcp/`, `http/`, `auth/` | Compile time; heavy deps (`rmcp`, autumn-web) | Facts 2 and 3: needs an `aletheiadb-engine` + thin `aletheiadb` facade so that `aletheiadb::mcp` still resolves |

`cypher` and `sql` stay in the engine for now. `AletheiaDB::execute_cypher` is
an inherent method, so a separate crate changes it to an extension trait. That
is a breaking change for a later minor release, with its own ADR.

## Phases

Each phase lands as one or more PRs. A later phase does not start before the
earlier one is green on trunk, except Phase 5 PRs, which can run in parallel
by area.

### Phase 0 — Decisions, baseline, and cleanup (1 PR)

- [x] ADR-0071 "Workspace and module organization": D1–D5.
- [x] Record the baseline in this file: `cargo build --timings` (lib, default
      features), `cargo test --no-run` wall time, number of test binaries,
      test count from `cargo test -- --list`.
- [x] Delete tracked files that are not source: `coverage.lcov` (2 MB) and
      the 9 `examples/*.rs.tmp` files. Add them to `.gitignore`.
- [x] Add a crate map section to `docs/ARCHITECTURE.md` and `CLAUDE.md`
      (updated by every later phase).
- [x] Add a test that fails when a Markdown file under `docs/` or `CLAUDE.md`
      names a `src/…` path that does not exist. Later moves then cannot leave
      dead references.

### Phase 1 — Workspace inheritance (1 PR)

- [x] `[workspace.package]`: `edition`, `license`, `repository`, `authors`.
      `rust-version` stays per crate (1.92 root, 1.97 server).
- [x] `[workspace.dependencies]` for every dependency that two or more
      members declare (`autumn-web`, `axum`, `tower-http`, `tokio`, `serde`,
      `serde_json`, `thiserror`, …). Set `default-features = false` at the
      workspace level where any member needs it.
- [x] `[workspace.lints]` from D3, with the ratchet as `"allow"` entries in
      the same table (see ADR-0071 D3), so the PR has zero new findings.
- [x] `[lints] workspace = true` in all members. Move the root's
      `[lints.rust]` content into the workspace table.
- [x] `clippy.toml`: `allow-unwrap-in-tests = true`,
      `allow-expect-in-tests = true`.
- [x] CI: clippy runs with `--workspace`.

### Phase 2 — Module style (1 PR, move-only)

- [x] `git mv` each of the 45 `foo/mod.rs` to `foo.rs`, plus
      `crates/aletheia-server/src/security/mod.rs`. No other change.
      `tests/{havoc,regressions,warden}/mod.rs` are loaded through `#[path]`
      and move in Phase 4.
- [x] Enable `clippy::mod_module_files` (remove it from the ratchet).
- [x] Replace the 4 `#[path = "..._tests.rs"]` with `foo/tests.rs`.

### Phase 3 — Tests out of production files (about 20 PRs, one per top-level module)

- [x] For each file with an inline `#[cfg(test)] mod tests { … }`, move the
      block to `foo/tests.rs` and leave `#[cfg(test)] mod tests;`. This
      removes about 108,000 lines from production files. (Done: 348 modules
      in `src/` and `crates/*/src`, about 121,000 lines.
      `tests/module_layout.rs` keeps new ones out.)
- [ ] Split the large test files by subject: `mcp/tests.rs` (20,935) by tool
      category, `cypher/tests.rs` (10,080) by clause,
      `storage/historical/tests.rs` (6,564), `api/transaction/write/tests.rs`
      (5,297).
- [ ] Order: `observability`, `audit`, `provenance_chain`, `encryption`
      (small, to prove the script), then `core`, `index`, `query`, `cypher`,
      `storage`, `db`, `mcp`.
- [x] A script (`scripts/` today, `xtask` later) does the mechanical move, so
      each PR is reproducible: `scripts/move_inline_tests.py`. A dry run over
      `src/` finds 337 inline test modules (about 120,000 lines). A trial run
      over all of `src/` kept the lib test list identical; one test that scans
      its own module's source (`flush_coordinator`) needs its boundary moved.
- Progress: `observability`, `audit`, `provenance_chain`, `encryption`
  (#3944); `core`, `index`, `query`, `cypher` (#3945); `storage`, `db`
  (#3946); the rest of `src/` and the member crates.

### Phase 4 — One integration binary (about 6 PRs)

- [ ] Add `autotests = false`, `[[test]] integration`, and
      `[[test]] isolated` (D2).
- [ ] Move `tests/*.rs` into `tests/integration/` in batches by area (cli,
      mcp, temporal, wal/recovery, vector, havoc/warden/regressions). The
      existing directories `tests/havoc/`, `tests/recovery/`, … become
      submodules.
- [ ] `lost_write_persist_race`: becomes a module with
      `#![cfg(feature = "testing")]`; remove its `[[test]]` entry.
- [x] After each batch: the test count from `cargo test -- --list` equals the
      count before the batch. A CI check fails if a file under
      `tests/integration/` is not declared as a `mod` (the `autotests = false`
      trap).
- Progress (2026-12-21): `tests/integration/main.rs` exists and holds the
  first batch of fourteen (query, AQL, reopen, CLI lock tests). Cargo discovers it
  as the `integration` binary, so `autotests = false` waits until the last
  top-level file has moved. `tests/module_layout.rs` caps the top-level files
  at 259 (`TOP_LEVEL_TEST_FILE_BUDGET`, lowered by each batch) and fails on
  an undeclared file in `tests/integration/`. Why the cap came first: the
  top-level files grew from 232 at Phase 0 to 273 on 2026-12-24 (none
  removed), about one per feature PR. Spike on a 4-core container, test
  profile, the same ten files: after `touch src/core/id.rs`,
  `cargo test --no-run` took 8.8 s as ten binaries and 5.8 s as one
  (one binary alone: 5.7 s, so about 0.33 s per extra binary); after a
  change to the test files only, 3.4 s and 1.1 s; disk 2.4 GB and 0.27 GB;
  `--list` showed 54 tests both ways, all passing. On CI (trunk run
  50723564583, ubuntu stable) the test-binary phase took about 7.7 of the
  14.1 build minutes.
- [ ] Move the 58 `[[bench]]` entries to one `benches` crate in Phase 6 if
      their build time is a problem. Not before.

### Phase 5 — Split large files (many PRs, parallel by area)

Budget: ≤ 300 code lines target; split above 800; functions ≤ 100 lines
(`clippy::too_many_lines`). Exempt, with a `// size-exempt: <reason>` line:
generated code, uniform registries (the MCP tool table), lookup tables.

Priority (lines without tests):

| File | Lines | Split |
|------|------:|-------|
| `mcp/server.rs` | 12,434 | One file per tool category, as in the MCP tool table in `CLAUDE.md` (`nodes`, `edges`, `temporal`, `changefeed`, `vector`, `semantic`, …); `server.rs` keeps the struct, routing, and `ServerHandler` |
| `query/executor/iterators.rs` | 5,344 | One iterator type per file in `executor/iterators/` |
| `bin/aletheia.rs` | 5,049 | ripgrep pattern: `flags/` (definitions, parsing) and `commands/` (one file per subcommand); `main.rs` only parses and maps errors to an exit code |
| `storage/historical/mod.rs` | 4,608 | By role: versions, reconstruction, supersession, migration hooks |
| `storage/current/mod.rs` | 3,380 | Nodes, edges, delete/cascade |
| `mcp/tools.rs` | 2,616 | Schemas by category, same names as `server/` |
| `cypher/converter.rs`, `query/converter.rs` | 2,482 / 2,336 | By clause |
| `storage/wal/segment_reader.rs`, `concurrent_system.rs` | 2,365 / 2,236 | By role (header, frame decode, scan) |
| 71 more files over 800 | — | Same techniques |

- [ ] Long doc comments (> 50 lines) move to `docs/` Markdown through
      `#[doc = include_str!(...)]`. The examples still run as doctests.
- [ ] Each PR removes the files it fixes from a size-allow list that a CI
      script checks, so the count can only go down.

### Phase 6 — Crate extraction (one PR per crate, in D5 order)

- [ ] 6a. Virtual manifest; `git mv` the root package to
      `crates/aletheiadb/` (move-only PR). Rename `crates/autumn-spike`.
      Update `justfile`, CI paths, `python/` and `fuzz/` path deps, Docker,
      and `cargo llvm-cov` excludes.
- [ ] 6b. `aletheiadb-observability`. Re-export as `aletheiadb::observability`.
- [ ] 6c. `aletheiadb-encryption`. Re-export as `aletheiadb::encryption`.
- [ ] 6d. `aletheiadb-cli` with the three binaries. Binary names do not
      change. `cargo install aletheiadb` users: record the new install
      command in the CHANGELOG.
- [ ] 6e. Break the `core` cycle: each subsystem error stays in its subsystem;
      `aletheiadb::Error` is defined above them; `core` gets its own error
      type. Then extract `aletheiadb-core`. Measure with `--timings` first;
      stop if the gain is small.
- [ ] 6f. `aletheiadb-engine` + facade, then `aletheiadb-mcp` and
      `aletheiadb-http`. Needs its own ADR (facade pattern, how
      `TenantHandle::mcp_server` moves).
- [ ] Each extracted crate gets `publish = false` until a release decides
      otherwise.
- The edges a split must remove are counted by
  `upward_layer_edges_stay_within_the_ratchet` in `tests/module_layout.rs`
  (added 2026-12-14 at 134 edges in 12 pairs; the count grew from 82 in
  March 2026). A crate can move out when no budgeted pair starts in it.

### Phase 7 (optional) — Verified core

If Phase 6e lands, `aletheiadb-core` can opt in to Verus
(`[package.metadata.verus] verify = true`). Candidates with clear
invariants: `commit_clock` (HLC monotonicity), `BiTemporalInterval`
(`from < to`, the open-end sentinel), ID validation (`MAX_VALID_ID`), and the
WAL LSN hole ledger. This needs its own plan.

## Reverse brainstorming (how can this go wrong?)

| Way to fail | Control |
|-------------|---------|
| A big move PR conflicts with every open feature PR. | One area per PR. Announce the area before the move. Move-only commits rebase easily with `git rebase -X rename-threshold`. |
| A test file is not declared as a `mod` after `autotests = false`, so it never runs. | Test count check after each batch; CI check for undeclared files. |
| Tests that passed in separate binaries fail in one process (global counters, interner, env). | The `isolated` binary. Run the merged binary with `--test-threads=1` and with the default once each before merging the batch. |
| A public path breaks after a move. | `pub use` at the old path. `cargo public-api` diff (or `cargo semver-checks`) in the PR. |
| `unreachable_pub` and pedantic give thousands of findings. | The ratchet. Never `-A` in CI. |
| Coverage tools lose files after the moves. | Coverage paths in `Cargo.toml`/`codecov.yml` updated in the same PR; `just coverage-check` must pass. |
| `proptest` stops finding its regression files. | Integration tests: move each `tests/*.proptest-regressions` file with its test file. Unit tests: the root `proptest-regressions/` tree mirrors source paths (`src/index/vector/hnsw.rs` → `proptest-regressions/index/vector/hnsw.txt`), so a test moved to `hnsw/tests.rs` needs its file moved to `hnsw/tests.txt` in the same commit. |
| The crate split makes compile time worse (more crates, no parallelism). | Measure with `--timings` before 6e and 6f. Stop if there is no gain. |
| Docs, `CLAUDE.md`, and ADR links point at old source paths. | `tests/documentation_validation.rs` and `adr_documentation.rs` check content, not links. Add a link check for `src/…` paths in Markdown (in Phase 0), then run it in each PR. |

## Expected results

| Measure | Now | After Phase 5 |
|---------|-----|---------------|
| Test binaries in `tests/` | 233 | 2 |
| Production files > 800 lines | 156 | 0, except exempt files |
| Inline test lines in production files | ~108,000 | 0 |
| Lints | 1 rust lint | Workspace lints, ratchet empty |
| Module style | mixed, no lint | one style, lint-enforced |

## First PR

Phase 0. Then Phase 1. Both are small and make every later phase safer.
