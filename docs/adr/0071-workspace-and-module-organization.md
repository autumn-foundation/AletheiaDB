# ADR-0071: Workspace and Module Organization

**Status:** Accepted
**Date:** 2026-12-01
**Deciders:** AletheiaDB Core Team
**Categories:** build, tooling, testing, architecture
**Related:** [Plan: workspace reorganization](../plans/2026-12-01-workspace-reorganization.md)

## Context

The `aletheiadb` package is one crate: 432 source files and 435,860 lines at
`25a03a7`. Rustc compiles a crate as one unit, so a change to any file
rebuilds all of it. Other facts from the audit in the plan:

- Each of the 233 files in `tests/` is its own test binary. Each binary links
  the whole library.
- The median source file has 514 lines, and 156 files have more than 800.
  About 108,000 lines of `src/` are inline `mod tests { … }` blocks.
- The module style is mixed: 45 `mod.rs` files and 3 `foo.rs` + `foo/` pairs.
  Four `#[path = "..._tests.rs"]` attributes exist so that a single-file
  module can keep its tests in another file without becoming a `mod.rs`
  directory.
- There are no `[workspace.package]`, `[workspace.dependencies]`, or
  `[workspace.lints]` tables. `autumn-web`, `axum`, `tower-http`, and `tokio`
  are declared in two or three manifests each. The root crate configures one
  rust lint and no clippy lints.
- `core::error::Error` holds the error types of `storage`, `sql`, `cypher`,
  `encryption`, and `config`. So `core` depends on the modules above it.

The defaults we compare against come from measured Rust projects (tokio,
tower, axum, ripgrep, regex, jiff, rust-analyzer), the Cargo and Rust
references, and matklad's "Large Rust Workspaces" and "Delete Cargo
Integration Tests".

## Decision

### D1. Module style: `foo.rs` + `foo/`

A module with children is `foo.rs` plus a `foo/` directory. There are no
`mod.rs` files. `clippy::mod_module_files` enforces this.

The repository mostly uses `mod.rs` today, but the change of test layout (D2)
decides it. To put the tests of a single-file module `bar.rs` in their own
file:

| Style | Change |
|-------|--------|
| `mod.rs` | `git mv bar.rs bar/mod.rs`, add `bar/tests.rs` |
| `foo.rs` + `foo/` | add `bar/tests.rs`; `bar.rs` stays |

About 250 files have inline tests. The `mod.rs` style would add about 250
`mod.rs` files and move every one of those files. The `foo.rs` style moves
only the 45 existing `mod.rs` files, once. File names are also unique in the
`foo.rs` style, which helps file search in a tree of 400+ files.

### D2. Test layout

- **Unit tests** are in a sibling file: `#[cfg(test)] mod tests;` in
  `foo.rs`, with the tests in `foo/tests.rs`. A large test file is split by
  subject into `foo/tests/`. `#[path]` is not used for tests.
- **Integration tests** are in one binary. The root manifest sets
  `autotests = false` and declares `[[test]] name = "integration"` with
  `path = "tests/integration/main.rs"`. A test file that needs a feature
  starts with `#![cfg(feature = "...")]`, which applies to its module.
- **Tests that need their own process** are in a second binary,
  `tests/isolated/main.rs`. Examples: a test that calls `set_var`, or one that
  reads a process-wide counter as an exact value. Each module there states the
  reason in one line.
- **`*.proptest-regressions` files** move in the same commit as the test that
  owns them. For unit tests, the root `proptest-regressions/` tree mirrors the
  source path.

### D3. Lints: workspace table with a ratchet

The root manifest gets a `[workspace.lints]` table, and every member sets
`[lints] workspace = true`:

- rust: `missing_docs`, `unreachable_pub`, `rust_2018_idioms`, and
  `unexpected_cfgs` with the existing `loom` and `fuzzing` cfgs.
- clippy: `pedantic` and `nursery` (priority -1), `unwrap_used`,
  `expect_used`, `mod_module_files`, `undocumented_unsafe_blocks`.
- Allowed in the workspace table:
  - `clippy::redundant_pub_crate`: it contradicts `unreachable_pub`.
  - `clippy::significant_drop_tightening`: it moves lock-guard drops, and the
    lock-acquisition order in `CLAUDE.md` depends on where guards drop.
- `unsafe_code` is not denied. SIMD and lock-free code need it.
  `undocumented_unsafe_blocks` requires a `SAFETY:` comment on each block.
- `clippy.toml` sets `allow-unwrap-in-tests` and `allow-expect-in-tests`.

CI runs clippy with `-D warnings`. The audit found 6,226 findings with default
features, and 16,417 with `--workspace --all-targets` and every feature except
`embeddings-onnx`. So the workspace table starts with a **ratchet**: an
`"allow"` entry for each lint in the policy that has findings today. A PR may
remove an entry and fix its findings. A PR may not add an entry. Lints that
`cargo clippy --fix` fixes go first, one lint per commit.

The ratchet lives in `[workspace.lints]`, not in `#![allow]` lists at each
crate root as first planned. Workspace lints apply to every target, and the
workspace has about 300 crate roots (233 integration test files, 58 benches,
12 examples, the binaries). One list in one place is easier to review and can
only shrink. The cost: a lint stays allowed in every crate until every crate
is clean of it. `missing_docs` is the exception. Its findings are all in test,
bench, and example crate roots, so it is in the ratchet and each library root
keeps `#![warn(missing_docs)]`, which overrides the workspace entry.

Each Rust release adds lints to the pedantic and nursery groups, so a floating
`stable` would turn CI red on a release day with no change in the repository.
The CI lint job pins its toolchain (1.100.1 at the time of writing). A bump is
its own PR that also updates the ratchet. Older local toolchains report the
newer ratchet entries as `unknown_lints` warnings, which do not fail the build.

### D4. Workspace shape: virtual manifest and flat `crates/`

When the first crate is extracted, the root `Cargo.toml` becomes a virtual
manifest (`[workspace]` only), and the `aletheiadb` package moves to
`crates/aletheiadb/`. Until then the root package stays where it is.

- Members are in `crates/`, with folder name = package name.
  `crates/autumn-spike` becomes `crates/aletheia-autumn-spike`.
- Shared fields are in `[workspace.package]`. `rust-version` stays per crate:
  `aletheia-server` needs 1.97 for autumn-web, and the library keeps its
  1.92 MSRV.
- A dependency that two or more members use is declared once in
  `[workspace.dependencies]`.
- Unpublished members set `publish = false`.
- `python/`, `fuzz/`, and `vendor/` stay outside the workspace. They have
  their own build workflows.
- `default-members` keeps bare `cargo` commands scoped to the library, as
  they are today.

### D5. When and how to split a crate

A crate is split out only for one of these reasons: an optional heavy
dependency set, compile time measured with `cargo build --timings`, a binary
that should be separate from its library, or a small stable contract that
other crates depend on. A long file is not a reason: split the module.

Order, leaves first:

1. `aletheiadb-observability`: no outbound edges; keeps the OpenTelemetry
   dependencies out of the core build.
2. `aletheiadb-encryption`: 5 outbound edges; keeps the AWS KMS and Vault
   dependencies out of the core build.
3. `aletheiadb-cli`: the three binaries and the CLI-only dependencies.
4. `aletheiadb-core`: only after `core::error` stops holding the subsystem
   errors. `aletheiadb::Error` is then defined above the subsystems, and
   `core` gets its own error type.
5. `aletheiadb-mcp` and `aletheiadb-http`: need an `aletheiadb-engine` crate
   and a thin `aletheiadb` facade, so that `aletheiadb::mcp::…` still
   resolves. This step gets its own ADR.

`cypher` and `sql` stay in the library. `AletheiaDB::execute_cypher` is an
inherent method, so moving Cypher to another crate makes it an extension
trait, which is a breaking change.

### Rules for every reorganization PR

1. A move-only commit (`git mv`, plus only the `mod`, `use`, and visibility
   lines the move needs) comes before any edit commit.
2. A public item that moves keeps its old path through `pub use`.
3. One area per PR, to keep conflicts with feature work small.
4. Record `cargo build --timings` and `cargo test --no-run` time before and
   after, in the PR description.
5. Docs that describe the code as it is now must name `src/` files that
   exist. `tests/documentation_validation.rs`
   (`living_docs_reference_existing_source_paths`) checks this. It resolves a
   reference by module, so `src/a/b.rs` and `src/a/b/mod.rs` are the same
   reference. ADRs, plans, specs, analyses, and spikes are historical records
   and are not checked.

## Alternatives considered

| Alternative | Why not chosen |
|-------------|----------------|
| Keep `mod.rs` and enforce it with `clippy::self_named_module_files` and `definition_in_module_root` | Gives about 250 new `mod.rs` files when tests move out (D1). `definition_in_module_root` needs clippy 1.99+. |
| Keep inline test modules | 108,000 lines of tests stay in production files, so most files stay over the size budget. A change to a test also rebuilds the library's normal build. |
| One test binary per area (`tests/mcp.rs`, `tests/wal.rs`, …) | Still about 15 links of the whole library, for no isolation benefit. Tests that need isolation have the `isolated` binary. |
| Turn on all lints at `deny` and fix everything in one PR | About 6,000 findings in one PR cannot be reviewed, and it conflicts with every open PR. |
| Split crates first | Crate boundaries follow the dependency direction, and that is not clean yet (`core` depends upward). Small files and one test binary give most of the gain at lower risk. |
| Virtual manifest now | Moves `src/` before any crate needs it. The move happens with the first extraction instead. |

## Consequences

### Positive

- The test build links the library 2 times instead of 233 times.
- Production files hold production code. The size budget can be checked.
- One lint policy for every member, which can only get stricter.
- References from living docs to source files cannot go dead without a test
  failing.

### Negative

- Many moves. Open PRs that touch moved files must rebase. One area per PR
  limits this.
- Phase 2 renames 45 files. `git log --follow` is needed to see their history
  before the rename.
- Tests that pass in separate binaries can interact in one process (global
  interner, process-wide counters). The `isolated` binary is the control.
- The ratchet allow lists are visible debt in each crate root until they are
  empty.

### Neutral

- Public API paths do not change. A later breaking change (Cypher as an
  extension trait, D5) needs its own ADR and a CHANGELOG entry.
