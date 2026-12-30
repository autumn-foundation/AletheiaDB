# AletheiaDB Architecture & Development Guidelines

## ⚠️ CRITICAL: NEVER COMMIT DIRECTLY TO TRUNK ⚠️

**TRUNK IS A PROTECTED BRANCH. YOU MUST ALWAYS USE WORKTREES AND PULL REQUESTS.**

Before making ANY code changes:
1. Check current branch: `git branch --show-current`
2. If on `trunk`, STOP and create a worktree: `just worktree-new feature/your-feature-name`
3. Work in the worktree, commit there, push, and create a PR
4. NEVER use `git commit` when on trunk - there is a pre-commit hook to prevent this

**The ONLY acceptable commits to trunk are automated merges from approved PRs.**

This is enforced by a pre-commit hook that will block direct commits to trunk.

## Project Overview

AletheiaDB is a high-performance bi-temporal graph database written in Rust. It tracks both **valid time** (when facts were true in reality) and **transaction time** (when facts were recorded in the database), while maintaining performance comparable to regular graph databases for current-state queries.

**Primary Use Case - LLM Integration**: Enable reasoning LLMs to query not just current knowledge, but see how that knowledge evolved over time. This allows LLMs to understand temporal context, track when facts changed, reason about causality, and detect contradictions through provenance tracking.

## Quick Architecture Reference

### Core Principles

1. **Performance First**: Current-state queries <1µs single-hop, temporal queries <10ms reconstruction
2. **Storage Efficiency**: Anchor+delta compression, <2X overhead vs non-temporal storage
3. **Correctness**: ACID guarantees via WAL, MVCC snapshot isolation, crash recovery with checkpoint-based replay

### Hybrid Storage

```
Query Engine
     │
     ├─→ Current Storage (fast path, no temporal overhead)
     └─→ Historical Storage (temporal path, anchor+delta compressed)

Recovery Flow:
   Startup → Load Checkpoint → Replay WAL → Restore Indexes → Ready
```

**Durability & Recovery:**
- **Synchronous Mode**: fsync on every commit, no data loss
- **GroupCommit Mode**: batched fsync with waiting, ACID-compliant, up to ~40K/sec (default: 1 ms wait, 200 commits)
- **Async Mode**: background fsync, eventual consistency, ~500K+/sec
- **Recovery**: Checkpoint-based WAL replay, <5s for 10K nodes/50K edges
- **Checkpoints**: Periodic snapshots for fast startup without full WAL replay

**See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for complete architecture documentation.**

### Crate Map and Layout Rules (ADR-0071)

| Package | Path | Role |
|---------|------|------|
| `aletheiadb` | `.` (root, published) | The library + `aletheia`, `aletheia-mcp`, `aletheia-server` binaries |
| `aletheia-server` | `crates/aletheia-server` | autumn-web server + `aletheia-daemon` (`-p aletheia-server`) |
| `aletheia-eval` | `crates/aletheia-eval` | Retrieval-eval harness |
| `aletheia-bench-ldbc` | `crates/aletheia-bench-ldbc` | LDBC-style benchmarks |
| `aletheia-autumn-spike` | `crates/autumn-spike` | autumn-web migration spike |
| `xtask` | `crates/xtask` | CI task runner: `cargo xtask` (ADR-0074) |

`python/` and `fuzz/` are outside the workspace. Layers inside `aletheiadb`
and the known upward edges: [docs/ARCHITECTURE.md#crate-map](docs/ARCHITECTURE.md#crate-map).

The workspace is being reorganized in phases
([plan](docs/plans/2026-12-01-workspace-reorganization.md),
[ADR-0071](docs/adr/0071-workspace-and-module-organization.md)). For new code:

- A new module with children is `foo.rs` + `foo/`, not `foo/mod.rs`.
- Unit tests go in `foo/tests.rs` (`#[cfg(test)] mod tests;`), not inline and
  not through `#[path]`. `tests/module_layout.rs` fails on an inline test
  module; `scripts/move_inline_tests.py <file>` moves it.
- Moves land as a move-only commit (`git mv`) before any edit commit. A moved
  public item keeps its old path through `pub use`.
- Docs that describe current code must name `src/` files that exist
  (`living_docs_reference_existing_source_paths` in
  `tests/documentation_validation.rs`).
- Members inherit `[workspace.package]`, `[workspace.dependencies]`, and
  `[workspace.lints]` from the root `Cargo.toml` (`field.workspace = true`,
  `[lints] workspace = true`). A dependency used by two or more members goes
  in `[workspace.dependencies]`.
- The lint ratchet is the `"allow"` block in `[workspace.lints]`. Never add an
  entry; delete one when you fix that lint everywhere.
- The layer ratchet is `UPWARD_EDGE_BUDGET` in `tests/module_layout.rs`: a
  `crate::` path that points up the layer map fails unless its pair has
  budget. Never add a pair or raise a count; lower the count when you remove
  edges.
- A new integration test is a module in `tests/integration/` (declared in
  its `main.rs`), not a new `tests/*.rs` binary. `TOP_LEVEL_TEST_FILE_BUDGET`
  in `tests/module_layout.rs` only goes down.

## Rust Coding Standards

**See [docs/CODING_STANDARDS.md](docs/CODING_STANDARDS.md) for comprehensive coding guidelines.**

### Quick Reference

| Guideline | Rule | Why |
|-----------|------|-----|
| **Type Safety** | Use newtype wrappers for IDs (NodeId, EdgeId) | Prevents ID mix-ups |
| **ID Security** | Always validate IDs, keep `new_unchecked()` as `pub(crate)` | Prevents overflow/DoS attacks |
| **Error Handling** | Never `.unwrap()` in production | Prevents panics |
| **Allocations** | Reuse buffers, pre-allocate when size known | Reduces GC pressure |
| **Concurrency** | Lock-free structures for hot paths | Maximizes throughput |
| **Async** | Only for I/O, not CPU-bound work | Avoid overhead |
| **Unsafe** | Document safety invariants with `// SAFETY:` | Required for correctness |

**Critical**: IDs exceeding `MAX_VALID_ID` (u64::MAX - 1000) are rejected to prevent DoS attacks.

### Lock Acquisition Order

When code needs more than one AletheiaDB write-path synchronization primitive, always acquire them in this order to prevent deadlocks:

1. `current_timestamp`
2. `wal`
3. `historical`
4. `temporal_indexes`
5. `id generators`
6. `outgoing`
7. `incoming`

Current implementation notes: `wal` is a `ConcurrentWalSystem`, `temporal_indexes` uses internal DashMap sharding, and `node_id_gen`, `edge_id_gen`, and `version_id_gen` are atomic `IdGenerator`s rather than Mutexes. The order still defines the contract for future changes: never acquire an earlier primitive while holding a later one.

Inside `wal`, the flush coordinator's segment `writer` lock comes before the
ring-buffer stripes (foreground callers drain while they hold it) and before
`sync_handle`. Foreground waits for `writer` are bounded by
`acquire_timeout_ms` (Issue #3804, ADR-0064).

A group-commit commit holds `commit_membership` while it places its frame and
registers. If the ring has no room for the whole frame, the commit releases
the lock, wakes the flusher, and waits for room. It places no entry without the
lock, so a frame is never split across epochs (Issue #3898, ADR-0065).

`flush()` and the key-rotation seal also drain the ring. They take the
`writer` lock, then `commit_membership`, to drain and open the epoch. After the
write, they give the outcome to the epoch through `finish_flush`. A failed
write fails every transaction they drained (Issue #3908).

A frame with more entries than one stripe ring goes whole into the
oversized-frame slot (`src/storage/wal/oversized.rs`, Issue #4106, ADR-0082).
`drain_all` takes it with the ring entries. The slot holds one frame; its mutex
is a leaf lock.

The background flusher drains the same way: `writer`, then
`commit_membership`, and it holds `writer` until the drained entries are
written. Every drainer drains under `writer`. A drained entry is in neither
the ring nor the segment until it is written, so a drain outside `writer` lets
`flush()` find the ring empty and return `Ok` before an earlier append is on
disk (`tests/havoc_loom_wal_flush_durability.rs`).

If code must acquire both adjacency indexes, acquire `outgoing` before `incoming`. Neither adjacency index may call back into `historical`, `wal`, or `current_timestamp` while held.

Two primitives sit **below** the adjacency indexes in this order (Issue #3810):
each `IncrementalAdjacencyIndex`'s `compaction_lock` (taken only by compaction,
CSR import, and the consistent CSR-pair export -- never on a read or insert
path), and the process-global adjacency-maintenance registry mutex (taken by
`register()` and by the maintenance worker's tick, and never while holding any
other AletheiaDB lock). A thread must not take an adjacency *shard* guard (a
`MergedAdjacencyGuard` / `OutgoingEdgesIter`) and then take that index's
`compaction_lock` on the same thread: compaction's retire pass needs the same
shard.

A history flush (`src/db/history_flush.rs`, ADR-0089) holds its `pass_lock` for
the whole pass. That lock comes before every lock in the list. A key change of the
cold tier takes it too. A flush syncs the WAL before the cold commit, and removes
a version from memory only after that commit.

The WAL's LSN hole ledger (`lsn_holes.rs`, Issue #3897) has two leaf mutexes,
`persist` before `state`. Code that holds them takes no other lock.

## Testing Requirements

**See [TESTING.md](TESTING.md) for detailed testing instructions.**

### Coverage Requirements

- **Minimum 88% line coverage** (current: 90.44%)
- **Minimum 88% function coverage** (current: 88.65%)
- **Minimum 88% region coverage** (current: 88.13%)

Coverage counts production code only: cargo-llvm-cov does not count
`tests.rs` and `*_tests.rs` files, so test functions are not counted as
covered functions.

### Quick Commands

```bash
just test              # Run all tests
just coverage          # Generate HTML coverage report
just coverage-check    # Verify coverage meets thresholds
just bench             # Run benchmarks (includes recovery benchmarks)
just check-all         # Full quality check (tests, coverage, lint)
```

### Mandatory Benchmarks

All performance-critical features must include benchmarks:

- **Current-state queries**: <1µs single-hop traversal
- **Temporal queries**: <10ms reconstruction
- **WAL operations**: Throughput targets per durability mode
- **Recovery operations**: <5s for medium datasets (10K nodes, 50K edges)
  - Checkpoint creation/loading
  - WAL replay with various entry counts
  - Full crash recovery scenarios
- **Vector search**: <10ms k-NN (k=10, 1M vectors)
- **Hybrid queries**: <30ms graph+vector+temporal

### Miri - Undefined Behavior Detection

All `unsafe` code must be validated with [Miri](https://github.com/rust-lang/miri).

**Quick Commands:**
```bash
just miri-setup        # Install miri (one-time)
just miri              # Run the miri CI lane (modules with unsafe code)
just miri-test name    # Run the library tests that match name
```

**When to run Miri:**
- Before committing any changes to `unsafe` blocks
- After modifying SIMD, lock-free, or concurrent code
- When working with raw pointers, transmute, or FFI

**See [docs/MIRI.md](docs/MIRI.md) for complete guide, configuration, and troubleshooting.**

## Features

[docs/FEATURES.md](docs/FEATURES.md) has a short note on each feature, and the
guide linked below is the full reference. Read the guide before you change a
feature.

| Feature | Guide |
|---------|-------|
| Write-ahead log, durability modes, batch append | [docs/WAL.md](docs/WAL.md) |
| Persistence: WAL, index persistence, cold storage, `.albk` backup | [PERSISTENCE.md](docs/guides/PERSISTENCE.md), [backup-restore.md](docs/guides/backup-restore.md) |
| Tiered storage (hot / warm / cold), history flush | [tiered-storage-guide.md](docs/guides/tiered-storage-guide.md), [ADR-0089](docs/adr/0089-history-flush-to-cold-tier.md), [ADR-0094](docs/adr/0094-old-history-in-sorted-files.md) |
| Vector indexes, temporal vector indexes | [vector-search-integration.md](docs/guides/vector-search-integration.md), [ADR-0072](docs/adr/0072-temporal-vector-snapshot-tiers.md) |
| Hybrid queries (graph + vector + time) | [hybrid-query-guide.md](docs/guides/hybrid-query-guide.md) |
| Background adjacency maintenance | [ADR-0060](docs/adr/0060-background-adjacency-maintenance.md), [ADR-0068](docs/adr/0068-buffer-reuse-adjacency-reads.md) |
| MCP server and its tools | [mcp-query-tool.md](docs/guides/mcp-query-tool.md) |
| Daemon mode (`aletheia-daemon`, `ALETHEIADB_DAEMON_URL` relay) | [daemon-mode.md](docs/guides/daemon-mode.md) |
| Authentication and RBAC | [security-quickstart.md](docs/guides/security-quickstart.md), [access-control-matrix.md](docs/guides/access-control-matrix.md) |
| AQL and Cypher | [query-language-design.md](docs/query-language-design.md), [Cypher plan](docs/plans/2026-03-26-cypher-query-language.md) |
| Query resource limits | [query-resource-limits.md](docs/guides/query-resource-limits.md) |
| Sharding | [sharding-guide.md](docs/guides/sharding-guide.md) |
| Replication and promotion | [replication-guide.md](docs/guides/replication-guide.md), [promotion-runbook.md](docs/guides/promotion-runbook.md) |
| Changefeed (`list_changes`, subscriptions, SSE) | [reacting-to-change.md](docs/guides/reacting-to-change.md) |
| Named snapshots | [snapshot-pin.md](docs/guides/snapshot-pin.md) |
| Derivation lineage, trust propagation | [derivation-lineage.md](docs/guides/derivation-lineage.md), [trust-propagation.md](docs/guides/trust-propagation.md) |
| Property indexes (equality, ordered) | [property-indexes.md](docs/guides/property-indexes.md), [ADR-0088](docs/adr/0088-ordered-property-indexes.md) |
| Schema constraints | [schema-constraints.md](docs/guides/schema-constraints.md) |
| Multi-tenancy, namespaces | [multi-tenancy.md](docs/guides/multi-tenancy.md), [namespaces-guide.md](docs/guides/namespaces-guide.md) |
| Encryption at rest, crypto-shred | [encryption.md](docs/guides/encryption.md), [crypto-shred.md](docs/guides/crypto-shred.md) |
| Valid-time supersession | [ADR-0061](docs/adr/0061-append-only-valid-time-supersession.md) |
| Embeddings | [docs/EMBEDDINGS.md](docs/EMBEDDINGS.md) |
| Configuration | [docs/CONFIGURATION.md](docs/CONFIGURATION.md) |
| Feature flags (stable and experimental cohorts) | [ADR-0050](docs/adr/0050-experimental-feature-categorization.md) |

### Rules that span features

- **One error-code table.** `Error::classify` in `src/core/error_code.rs` maps
  database errors to the `{code, message, retriable, details}` envelope. MCP,
  HTTP, and the Python SDK use it. Do not copy it. HTTP status codes for errors
  the framework answers come from `classify_status` in
  `src/http/framework_errors.rs`; do not copy that either.
- **One list per tool class.** `BUDGETABLE_READ_TOOLS` and
  `RESOURCE_LIMITED_READ_TOOLS` decide which MCP tools take token budgets and
  resource limits. The access class of every tool and route must match
  `docs/guides/access-control-matrix.md`; CI checks it.
- **Adjacency read order is a contract.** Fast path: counters, then frozen CSR.
  Merged path: delta, then frozen, then the publish window. Each reader
  documents its order (ADR-0060).
- **The changefeed broadcast runs outside every write-path lock**, after the
  write is visible and its flush wait is over. A commit that fails after
  `publish_applied` still broadcasts, keeps its constraint reservations and its
  quota, and only then returns the error (Issue #4183). A subscription registers under
  `current_timestamp`, so no commit is in flight at that moment (Issue #3375,
  Issue #4063). On a replica the applier delivers each batch, and the token
  comes from the feed frontier, not the commit clock (Issue #4184). Its lock
  (`lock_replica_frontier`) goes after `current_timestamp` and before
  `historical`.
- **A history version can be on disk.** Code that reads a version by id uses the
  `*_any_tier` readers of `HistoricalStorage`, not the maps in memory, unless it
  wants the head. Code that changes a version recalls it first (ADR-0089). The cold
  tier is behind `ColdStore` (`src/storage/cold_store.rs`, ADR-0094): a database
  uses sorted files in `cold.redb.sorted/`, and copies a Redb file at the open.
- **Structural versions** (`VersionId::is_structural`) are skipped by history,
  `list_changes`, and the version cap (ADR-0061).
- **The log can be the only copy.** The WAL deletes a segment only below the
  saved manifest LSN, and keeps the last record of each unique constraint
  (ADR-0090). State that recovery reads only from the log needs the same care. A
  manifest LSN comes from `InFlightLsns::applied_watermark`, not `current_lsn()`. Each
  manifest save deletes the segments that it covers (ADR-0093).
- **A save copies, then converts.** `copy_state` holds the locks; nothing that
  converts or writes an index file does. Every save holds
  `IndexPersistenceManager::lock_saves` from before it reads the watermark; it
  comes before every lock in the list. A change that writes no WAL record and is
  in an index file must call `PersistenceTracker::record_mutation`, or the next
  save can skip it.
- **A save can be incremental** (`incremental_saves`, ADR-0091). It finds changed
  nodes and edges through their changed versions. Code that changes or removes a
  version goes through `VersionMap`, or the next save misses it. The merge rule
  is proved in `formal/verus/merge_rule.rs`; change both in one commit.
- **One live handle per directory.** Every open takes `writer.lock`
  (`src/storage/dir_lock.rs`, ADR-0077). Code that writes to a data directory
  before it opens the database takes the lock first. A crash test calls
  `db.simulate_crash()`, not `std::mem::forget(db)`.
- **Replicas are read-only.** Every write or admin surface except
  `POST /admin/promote` answers `FAILED_PRECONDITION` with
  `details.reason: "read_only_replica"`.
- **An older build must refuse newer files.** A build that ignores an index file
  loses its data at the next save. A new index format needs a new manifest
  version, and the open refuses one that it does not know (ADR-0095).
- **Every release's files must open.** `tests/integration/release_compat.rs`
  opens a data directory and a backup from each published release since 0.2.0.
  If a change fails it, add a format version and keep the old reader. Never edit
  a fixture. A round-trip test does not find a moved or added field.
- **Encryption is opt-in.** A default build has no encryption code on the write
  path.
- `just check-features` (`cargo xtask ci features`) must pass: each
  `semantic-*` feature compiles alone.

## Development Workflow

### ⚠️ MANDATORY: Pre-Commit Quality Checks

**BEFORE EVERY COMMIT, you MUST run these commands in order:**

```bash
# 1. Run clippy with ALL warnings as errors
cargo clippy --workspace --all-targets --all-features -- -D warnings

# 2. Format all code
cargo fmt --all

# 3. Verify tests pass
cargo test
```

**These checks are NON-NEGOTIABLE:**
- `cargo clippy` ensures code quality and catches potential bugs
- `cargo fmt` maintains consistent code style
- Both MUST pass before committing

**Quick command:** `just pre-commit` runs all checks.

### CI runs on `cargo xtask`

Every command a CI job runs is in `crates/xtask` (ADR-0074): workflows set up
the runner and call `cargo xtask ...`, one line per step. To reproduce a job,
run the same command (`cargo xtask list` shows the lanes, for example
`cargo xtask ci lint` or `cargo xtask ci coverage-gate`).

- Feature sets, thresholds and bench lists are constants in xtask, not YAML.
  Change them there, with a test.
- A new CI step is a lane step (`src/lanes.rs`) or a subcommand, never an
  inline bash or Python block. Scripting uses smop (`sh` and `fs` only).
- `cargo test -p xtask` fails when a workflow's `cargo xtask` call does not
  parse, names an unknown lane, or a matrix disagrees with an xtask constant.

### Worktree-First Development

**When starting ANY implementation task, you MUST:**

1. Create a worktree first: `just worktree-new feature/descriptive-name`
2. Navigate to worktree: `cd agents/feature-descriptive-name`
3. Work, commit, and create PR: `just worktree-pr "Title" "Description"`

This enables multiple Claude instances to work in parallel without conflicts.

**Skip worktree creation only if:**
- You're already in a worktree (check with `git worktree list`)
- The task is read-only (exploration, answering questions)
- The user explicitly asks you to work in the main repo

### Feature Development Process

1. **Design First**: Document design in issue/PR description
2. **API Before Implementation**: Define public API surface
3. **Test-Driven**: Write tests before implementation
4. **Benchmark**: Add benchmarks for performance-critical code
5. **Document**: Update docs if architecture changes

**See [docs/DEVELOPMENT_WORKFLOW.md](docs/DEVELOPMENT_WORKFLOW.md) for complete workflow documentation.**

### Code Review Checklist

- [ ] **Clippy passes**: `cargo clippy --workspace --all-targets --all-features -- -D warnings` with no errors
- [ ] **Code formatted**: `cargo fmt --all` applied
- [ ] **Tests pass**: All tests passing
- [ ] **Coverage maintained**: Meets coverage thresholds
- [ ] **Miri passes** (if unsafe code changed): `just miri-test <affected_module>`
- [ ] Temporal invariants preserved
- [ ] No performance regression on benchmarks
- [ ] Error handling is comprehensive (no unwrap/expect)
- [ ] Tests cover edge cases
- [ ] Documentation updated
- [ ] No unsafe without safety comments (SAFETY: comments required)
- [ ] Strong typing used (no raw primitives for IDs)
- [ ] Code follows [CODING_STANDARDS.md](docs/CODING_STANDARDS.md)

## Development Tools

All common tasks via `just`:

```bash
just test              # Run tests
just coverage          # Generate coverage report
just lint              # Run clippy
just fmt               # Format code
just pre-commit        # Quick pre-commit checks
just check-all         # Full quality check
just bench             # Run benchmarks
just doc               # Generate docs
just worktree-new      # Create worktree
just worktree-pr       # Create PR from worktree
```

See `justfile` for complete list of commands.

## Profiling and Performance

### Tracy Profiler

```bash
# 1. Download Tracy from releases
# 2. Build with profiling
cargo build --release --features tracy
# 3. Run profiled build
just profile-tracy
```

**Instrumenting code:**
```rust
#[cfg(feature = "tracy")]
use tracy_client::span;

pub fn hot_path_function() {
    #[cfg(feature = "tracy")]
    let _span = span!("hot_path_function");
    // Function body
}
```

## Known Limitations

### Orphaned Edges on Node Deletion

The **low-level Rust** `delete_node` (`src/storage/current.rs`) removes only the
node itself -- any edges where the deleted node is the source or target **and that
existed at the deleting transaction's snapshot** remain in storage as **orphaned
edges**. This edge-preserving behavior is intentional and is retained for
audit/history use cases where callers manage edge cleanup themselves or need to
preserve edge records. A query, `find_neighbors`, or path search skips an endpoint
that no longer exists, and queries do not hop through it (Issue #4263): the live
rows come back, as with `AS OF` now. Use `existing_node` (`src/core/error.rs`) for a
new read that follows edges. The MCP `traverse` tool also leaves the deleted node out,
but a current-state read there still follows the edges behind it.

**Concurrent-write exception (Issue #3416)**: the orphan-preserving behavior applies
only to *pre-existing* edges. Under snapshot isolation, a `delete_node`/`retract_node`
(and symmetrically a `create_edge`) that would orphan an edge **committed by a
concurrent transaction after the deleter's snapshot** now **aborts at commit** with
`TransactionError::ValidationFailed` (MCP `FAILED_PRECONDITION`, non-retriable),
first-committer-wins. The check is symmetric under the commit-serialization
(`historical` write) guard: whichever of the concurrent delete-node / create-edge
pair applies second aborts, so neither ordering can commit a new dangling edge. A
single transaction that both creates an edge and deletes its endpoint is unaffected
(that is the caller's own buffered decision), as are pre-existing edges deleted with
no concurrent writer.

**Recommended (Rust API)**: Use `delete_node_cascade` instead, which atomically
deletes the node and all connected edges, preventing orphans. To decide before acting,
call `db.count_connected_edges(node_id)` to learn how many edges reference a node
(DISTINCT edges -- a self-loop counts once, Issue #3416).

**MCP surface is safe-by-default (Issue #3209)**: The MCP `delete_node` tool mirrors
Cypher's `DETACH DELETE` contract -- it never silently orphans edges:

- If the node has connected edges and `detach` is not `true`, the deletion is
  **refused** and the JSON response reports `connected_edges` (the number of edges
  that would be orphaned), so an LLM/caller can decide.
- Passing `detach: true` performs a cascade-equivalent delete and reports
  `edges_removed`.
- A node with no connected edges deletes cleanly (`edges_removed: 0`).

This guarantees zero silent orphan-creating successes through the MCP surface: an LLM
never receives a `success` response that breaks referential integrity.

Valid-time retraction follows the same contract: `retract_node` (MCP and Rust API,
Issue #3230) refuses with `connected_edges` (distinct edges; a self-loop counts once)
unless `detach: true` / `retract_node_detach` co-retracts the connected edges.

## Quick Reference Documentation

### Core Documentation
- **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)** - Architecture principles, design patterns, system design
- **[docs/CONFIGURATION.md](docs/CONFIGURATION.md)** - All configuration options, presets, tuning
- **[docs/DEVELOPMENT_WORKFLOW.md](docs/DEVELOPMENT_WORKFLOW.md)** - Complete development workflow
- **[docs/CODING_STANDARDS.md](docs/CODING_STANDARDS.md)** - Rust coding standards
- **[TESTING.md](TESTING.md)** - Testing requirements and coverage
- **[docs/MIRI.md](docs/MIRI.md)** - Undefined behavior detection for unsafe code

### Language Bindings
- **[clients/typescript/README.md](clients/typescript/README.md)** - TypeScript SDK (`npm install @aletheiadatabase/client`; the npm scope is `@aletheiadatabase` because `aletheiadb` is taken there too)
- **[python/README.md](python/README.md)** - Python SDK (PyO3 bindings, `pip install aletheiadatabase`; the PyPI *distribution* is `aletheiadatabase` because `aletheiadb` there belongs to an unrelated project, but the *import* name is still `aletheiadb`)

### Feature Documentation
- **[docs/WAL.md](docs/WAL.md)** - Write-ahead log internals
- **[docs/VECTOR_SEARCH_DESIGN.md](docs/VECTOR_SEARCH_DESIGN.md)** - Vector search architecture and roadmap
- **[docs/EMBEDDINGS.md](docs/EMBEDDINGS.md)** - Embedding generation guide
- **[docs/query-language-design.md](docs/query-language-design.md)** - Query language grammar and semantics
- **[docs/guides/derivation-lineage.md](docs/guides/derivation-lineage.md)** - Derivation lineage between facts (Issue #3371)
- **[docs/guides/provenance-hash-chain.md](docs/guides/provenance-hash-chain.md)** - Tamper-evident provenance hash chain: `aletheia verify`, `verify_chain`/`export_chain_head` MCP tools, external anchoring (Issue #3351)

### Release & Upgrade
- **[CHANGELOG.md](CHANGELOG.md)** - Release notes (current release: 0.7.0)
- **[docs/guides/migration-0.6-to-0.7.md](docs/guides/migration-0.6-to-0.7.md)** - Upgrading a 0.6.x deployment to 0.7.0 (no downgrade after the first open, `segments_to_retain` 2, history flush on by default with cold storage, 1 ms group commit, unknown MCP arguments refused, TypeScript SDK 0.3.0)
- **[docs/guides/migration-0.5-to-0.6.md](docs/guides/migration-0.5-to-0.6.md)** - Upgrading a 0.5.x deployment to 0.6.0 (integers and floats compare by value, one row per edge, labels on every node, SQL label case, `ORDER BY` aliases, index metric for vector ranks, bootstrap restarted replicas again)
- **[docs/guides/migration-0.4-to-0.5.md](docs/guides/migration-0.4-to-0.5.md)** - Upgrading a 0.4.x deployment to 0.5.0 (no downgrade after the first write, one live handle per directory, AQL reads the named variable, exact float `=` in `WHERE`, encrypted backups, audit-export format 3)
- **[docs/guides/migration-0.3-to-0.4.md](docs/guides/migration-0.3-to-0.4.md)** - Upgrading a 0.3.x deployment to 0.4.0 (openCypher null rules in `WHERE`, `with_config` is ephemeral)
- **[docs/guides/migration-0.2-to-0.3.md](docs/guides/migration-0.2-to-0.3.md)** - Upgrading a 0.2.x deployment to 0.3.0 (replicas before primary, no downgrade, new default caps)
- **[docs/guides/migration-0.1-to-0.2.md](docs/guides/migration-0.1-to-0.2.md)** - Upgrading a 0.1.x deployment to 0.2.0

### User Guides
- **[docs/guides/vector-search-integration.md](docs/guides/vector-search-integration.md)** - Complete vector search API
- **[docs/guides/vector-search-performance.md](docs/guides/vector-search-performance.md)** - Performance tuning
- **[docs/guides/hybrid-query-guide.md](docs/guides/hybrid-query-guide.md)** - Hybrid query API reference
- **[docs/guides/index-persistence-guide.md](docs/guides/index-persistence-guide.md)** - Index persistence details
- **[docs/guides/tiered-storage-guide.md](docs/guides/tiered-storage-guide.md)** - Tiered storage configuration and usage
- **[docs/guides/sharding-guide.md](docs/guides/sharding-guide.md)** - Graph sharding and distributed deployment
- **[docs/guides/query-pipeline-guide.md](docs/guides/query-pipeline-guide.md)** - Query execution pipeline
- **[docs/guides/security-quickstart.md](docs/guides/security-quickstart.md)** - Authentication, RBAC roles, API-key lifecycle
- **[docs/guides/access-control-matrix.md](docs/guides/access-control-matrix.md)** - Canonical role/operation authorization matrix
- **[docs/guides/derivation-lineage.md](docs/guides/derivation-lineage.md)** - Fact-to-fact derivation lineage: version-pinned upstream/downstream closures (Issue #3371)
- **[docs/guides/trust-propagation.md](docs/guides/trust-propagation.md)** - Computed confidence over lineage: combinators, per-label policy, trust_breakdown explainability, retraction/valid-time rules (Issue #3382)
- **[docs/guides/namespaces-guide.md](docs/guides/namespaces-guide.md)** - Agent-scoped namespaces: shared knowledge base + private agent scratch, isolated-by-default read scoping (Issue #3349)
- **[docs/guides/multi-tenancy.md](docs/guides/multi-tenancy.md)** - Multi-tenant isolation: one fully-separate `AletheiaDB` per tenant, per-tenant resource quotas + O(1) usage accounting, hard data isolation by construction (Issue #3365)
- **[docs/guides/daemon-mode.md](docs/guides/daemon-mode.md)** - Daemon-owned database: one `aletheia-daemon` process serving REST + MCP-over-HTTP, `ALETHEIADB_DAEMON_URL` stdio relays, Windows/Codex client setup (Issue #2905)

### Architecture Decision Records (ADRs)
See `docs/adr/` for all architectural decisions.
