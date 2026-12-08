# Plan: split long functions (Issue #3927)

Status: done in the PR for #3927.

## Goal

Split the long functions on the write path, the MCP batch path, and the
query executor. Do not change behavior.

| Function | File | Lines before |
|---|---|---|
| `detect_conflicts` | `src/api/transaction/write/conflict.rs` | 198 |
| `prevalidate_batch` | `src/mcp/batch.rs` | 275 |
| `execute_batch` | `src/mcp/batch.rs` | 260 |
| `build_op` | `src/query/executor.rs` | 293 |
| `add_node_version_with_interval` | `src/storage/historical.rs` | 139 |
| `add_edge_version_with_interval` | `src/storage/historical.rs` | 189 |
| `rebuild_version_chains` | `src/storage/historical.rs` | 200 |

Lines are code lines (no blank lines, no comments).
`rebuild_version_chains` is not in the issue. It is a node/edge duplicate in
the same file, so we split it with the same generic helper.

## Brainstorm

- `detect_conflicts`: one helper for each concern.
  `check_cas_preconditions` is the CAS fast path. `SameTxCreates` lists the
  same-transaction creates. `check_snapshot_isolation` and `check_entity`
  apply First-Committer-Wins. The issue also names `check_orphan_edges`.
  The orphan-edge check is not in `detect_conflicts` on trunk, so there is
  nothing to extract.
- `batch.rs`: `BatchPlanner` holds the phase-1 state. Its `plan` method is a
  short `match` over the op kinds. `BatchRun` holds the transaction and the
  batch ledger. Its `apply` method calls one method for each op kind.
  `WriteFields` holds the parsed properties, valid time, and provenance.
- `build_op`: build the input first, then call `build_pipe`. Call
  `build_source` for an operator with no input. Some operators get their own
  `build_*` method.
- `historical`: `chain.rs` holds the generic helpers. `ChainSlot::pick` and
  `pick_slot` decide anchor or delta. `supersede` closes the old head.
  `ChainTables::store` stores a version. `rebuild_chain` rebuilds one chain
  after a restore.
- Add a `clippy::too_many_lines` guard. CI runs clippy with `-D warnings`,
  so a guarded function that grows past 100 lines fails CI.
  `conflict.rs` and `batch.rs` get `#![warn]` on the module.
  `executor.rs` and `historical.rs` get `#[warn]` on the `impl` block,
  because their child modules have long functions that are out of scope.

## Reverse brainstorm: how can this refactor break things?

| Failure | Prevention |
|---|---|
| A check runs in a different order and an error changes. | Keep the order of checks and of the first error. |
| The anchor counter changes before a failed delta read. | Write the counter only after the version is built. |
| The executor builds a child of an unsupported operator. | Reject unsupported operators before the child is built. |
| The profile registry is not in pre-order. | Reserve the slot before the child is built. |
| A new lock site or a different lock order. | Helpers take only the locks the old code took. |
| A batch result JSON changes shape. | Keep each `json!` literal. Existing MCP tests pin the shape. |
| The legacy chain rebuild overwrites persisted links. | Keep the `has_persisted_links` rule in the generic code. |

## Six thinking hats

- **White (facts):** The issue lists 5 functions. All have tests through
  public APIs (MCP, transactions, query, recovery).
- **Red (feelings):** The write path and recovery are sensitive. A
  mechanical lift is low risk. A redesign is high risk.
- **Black (risks):** Silent behavior drift. A generic helper that hides
  node/edge differences (the edge temporal adjacency index).
- **Yellow (benefits):** Each helper has one concern. Reviewers can read
  the lock order and temporal rules in one screen.
- **Green (ideas):** A clippy guard stops the regrowth. Pure helpers get
  unit tests.
- **Blue (process):** RED: add the clippy guard and the helper tests, and
  see them fail. GREEN: extract the helpers. REFACTOR: tidy, then run clippy,
  fmt, and the full tests. Then do a multi-angle agent review.

## TDD steps

1. RED: add the clippy guards and the unit tests for the new helpers.
   Clippy fails and the tests do not compile.
2. GREEN: extract the helpers until clippy and the tests pass.
3. REFACTOR: remove duplication. Run the full gates.
