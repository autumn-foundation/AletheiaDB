{
  "lastUpdate": 1796134068392,
  "repoUrl": "https://github.com/autumn-foundation/AletheiaDB",
  "entries": {
    "AletheiaDB Benchmarks": [
      {
        "commit": {
          "author": {
            "email": "markmasterson@gmail.com",
            "name": "Mark Masterson",
            "username": "madmax983"
          },
          "committer": {
            "email": "noreply@github.com",
            "name": "GitHub",
            "username": "web-flow"
          },
          "distinct": true,
          "id": "c2a33b03004d556f91e305aa3c065961fa4c12c9",
          "message": "release: v0.3.0 — version bump, changelog, 0.2→0.3 migration guide (#3933)\n\n## Summary\n\nThis PR prepares the **0.3.0** release. It does not tag or publish\nanything.\n\nThe 71 commits since `v0.2.0` include breaking public-API and wire\nchanges. Under 0.x SemVer that makes this a **minor** bump: 0.2.0 →\n0.3.0.\n\n## Version bump\n\n| Package | Before | After |\n|---|---|---|\n| `aletheiadb` (crate, `Cargo.toml` + `Cargo.lock`) | 0.2.0 | **0.3.0**\n|\n| `aletheiadb-py` / `aletheiadatabase` (Python SDK) | 0.1.3 | **0.3.0**\n|\n| `@aletheiadb/client` (TS SDK) | 0.2.0 | 0.2.0, unchanged: no SDK code\nchanged since v0.2.0 |\n\nThe Python SDK has changed since v0.2.0: errors now carry\n`code`/`retriable` (#3899), and it moved to pyo3 0.29. It was still at\n0.1.3, even though a `python-v0.2.0` tag exists. It now follows the\ncrate version, so the next tag can be `python-v0.3.0`.\n\n## CHANGELOG\n\n- `[Unreleased]` becomes a dated `## [0.3.0] - 2026-12-01` section, with\nan upgrade summary and highlights.\n- The old Unreleased block had duplicate `Added`/`Fixed` headings and\nBEHAVIORAL items filed under \"Known issues\". These are merged into one\nBreaking / On-disk & wire format / Added / Changed / Performance / Fixed\n/ Known issues layout.\n- **About 20 merged changes had no entry.** They are now written up from\ntheir PR bodies:\n  - ADR-0061 append-only valid-time supersession (#3852)\n  - lock-free snapshot reads / `CommitClock` (#3811)\n  - WAL fixes: #3801, #3802, #3805, #3898, #3908, #3804, #3803\n- backup format v8 with vector configs, plus the path-traversal guard\n(#3890)\n  - label index (#3924)\n  - #3885, #3884, #3886, #3925, #3582, #3855, #3807\n  - a performance roll-up of the Bolt PRs\n- **Corrected a stale known issue.** The GroupCommit append→register\nmisattribution is closed by #3805 and #3898 (ADR-0065), so it moves to\nFixed.\n- **Added breaking changes the old entry missed.** These were found by\ndiffing `pub` items `v0.2.0..HEAD`:\n  - `TransactionSnapshot::active_transactions` is now `Option<Arc<…>>`\n  - `ConcurrentWal::shutdown_graceful` now returns `ShutdownOutcome`\n  - `FlushCoordinatorConfig::writer_acquire_timeout_ms` is a new field\n  - ADR-0061 changes read results\n  - rmcp 1.7 → 3.12, opentelemetry 0.30 → 0.33, sqlparser 0.40 → 0.63\n- **Corrected one claim.** The old entry said `crate::config::WalConfig`\nstruct literals break. It was already `#[non_exhaustive]`, so they never\ncompiled from outside the crate.\n\n## Migration guide (new)\n\n`docs/guides/migration-0.2-to-0.3.md` covers:\n\n- **Data safety:**\n- A 0.2.0 directory opens in place. This is compatible at the format\nlevel but not covered by a cross-version fixture test, and the guide\nsays so.\n  - Do not downgrade after `AbortTx` records or a v8 `.albk` exist.\n  - Upgrade replicas before the primary (protocol v2).\n- Rust API breaks, with a fix for each.\n- Dependency majors on the public surface, and MSRV (1.92; 1.97 with\n`http-server`).\n- Behavior changes: ADR-0061, new default caps, temporal vector rebuild,\nbounded WAL waits.\n- HTTP/MCP surface changes and the Python SDK.\n\n## Other docs\n\n- **Install snippets:** `aletheiadb = \"0.3\"` in README, installation,\nobservability, embeddings, encryption, parquet, otel, workflow-journal,\nthe semantic guides, `CONFIGURATION.md`, and crate-level rustdoc\n(`cypher`, `sql`, `semantic_search`, `experimental`,\n`sharding::rpc_client`, `examples/story_demo.rs`).\n- **Migration guide links:** README docs table, `docs/README.md`,\n`docs/guides/README.md`, and a new \"Release & Upgrade\" list in\n`CLAUDE.md` and `AGENTS.md`.\n- **MSRV note:** README and installation guide now say Rust 1.97 for\n`http-server`.\n- **`VECTOR_SEARCH_DESIGN.md`:** the temporal vector retention default\nis now `KeepAll` / 10,000 snapshots (#3888). It still said `KeepN(100)`.\n- **TS SDK `COMPATIBILITY.md`:** the 0.2.x SDK works unchanged against a\n0.3.0 server (framework errors now use the nested envelope).\n- **Compat test comments:** \"trunk (0.2.0)\" → \"trunk (0.2.0+)\".\n\n## Verification\n\n- `cargo test --locked --test release_workflow`: 8 passed, including\n`changelog_documents_the_current_crate_version`\n- `cargo metadata --locked` for the root workspace and `python/`: both\nlockfiles are consistent\n- `cargo fmt --all -- --check`: clean\n- Relative links in the new and edited docs: all resolve. One old link\nin the CHANGELOG footer, `CONTRIBUTING.md`, was already broken and is\nleft as is.\n- `cargo publish -p aletheiadb --dry-run --locked`: ✅ `aletheiadb\nv0.3.0`, 1156 files, 26.9 MiB (6.1 MiB compressed, under the 10 MiB\ncrates.io limit). The first run warned that `sha2 0.11.2` in\n`Cargo.lock` is yanked. A second commit updates it to 0.11.3 (lockfile\nonly, semver-compatible). After that the dry run is clean, and `cargo\ncheck --locked` passes for\n`http-server,mcp-server,audit-export,encryption` and for `-p\naletheia-server`.\n\n## Release steps (maintainer)\n\nAfter merge:\n\n1. `cargo publish -p aletheiadb`\n2. Tag `v0.3.0` (the `release.yml` preflight checks the tag against\n`Cargo.toml` and the CHANGELOG)\n3. Tag `python-v0.3.0` for the wheels\n\nhttps://claude.ai/code/session_01RqYuCa2V2kJ4s1e5A6m3fS\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-01T07:56:49-06:00",
          "tree_id": "3a309f72a75587c163aee4f90207e27745404750",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/c2a33b03004d556f91e305aa3c065961fa4c12c9"
        },
        "date": 1796134068391,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 112.01031441084609,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.968852923407912,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 141.44396889539502,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 120.1720987436123,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 141.35240391493565,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 311154.40917144495,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}