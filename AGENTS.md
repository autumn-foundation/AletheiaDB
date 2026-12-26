# AletheiaDB agent guide

**[CLAUDE.md](CLAUDE.md) is the full guide for agents working in this
repository. Read it before you change code.** This file keeps only the rules
that every change must follow, for tools that read `AGENTS.md` and not
`CLAUDE.md`.

## Rules

1. **Never commit to `trunk`.** Work on a branch or a worktree
   (`just worktree-new feature/<name>`) and open a pull request. A pre-commit
   hook blocks commits on `trunk`.
2. **Before every commit**, run:

   ```bash
   cargo clippy --workspace --all-targets --all-features -- -D warnings
   cargo fmt --all
   cargo test
   ```

   `just pre-commit` runs all three.
3. **No `.unwrap()` or `.expect()` in production code.** Use newtype IDs
   (`NodeId`, `EdgeId`), not raw integers.
4. **Every `unsafe` block has a `// SAFETY:` comment**, and changes to unsafe,
   SIMD, or lock-free code run under Miri (`just miri-test <name>`).
5. **Follow the lock acquisition order** in
   [CLAUDE.md](CLAUDE.md#lock-acquisition-order). Never take an earlier lock
   while you hold a later one.
6. **Workspace layout** ([ADR-0071](docs/adr/0071-workspace-and-module-organization.md)):
   new modules are `foo.rs` + `foo/`, unit tests go in `foo/tests.rs`, moves
   land as a move-only commit first, and the lint ratchet in the root
   `Cargo.toml` and the layer ratchet (`UPWARD_EDGE_BUDGET` in
   `tests/module_layout.rs`) may only shrink. A new integration test is a
   module in `tests/integration/`, not a new `tests/*.rs` binary
   (`TOP_LEVEL_TEST_FILE_BUDGET` may only shrink too).
7. **Coverage stays at or above** 88% lines, 88% functions, 88% regions
   (`just coverage-check`). Performance-critical changes need a benchmark.

## Where things are

- Architecture: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- Features and their guides: [docs/FEATURES.md](docs/FEATURES.md) and the
  Features table in [CLAUDE.md](CLAUDE.md#features)
- Coding standards: [docs/CODING_STANDARDS.md](docs/CODING_STANDARDS.md)
- Testing: [TESTING.md](TESTING.md)
- Decisions: `docs/adr/`
