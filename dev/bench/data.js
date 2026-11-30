{
  "lastUpdate": 1795997669424,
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
          "id": "936c53764fdf1a3cfa86869528ffaa0aadb96c16",
          "message": "refactor(startup): split with_unified_config and WAL replay into phases (#3885) (#3914)\n\n## Summary\nFixes #3885. Pure refactor. Startup order and replay semantics do not\nchange.\n\n- `with_unified_config` (1,170 lines) is now a wrapper around\n`open_unified` (~50 lines). `open_unified` calls one helper per phase,\nin the old order. The helpers are in `src/db/config/startup.rs`.\n- The two copies of the replay code (snapshot + tail, and WAL only) are\nnow one helper, `replay_startup_entries`.\n- `replay_entries_into_storage_with_constraints` (780 lines) is now ~30\nlines. It sends each WAL operation to a `Replayer` method, one per\noperation kind (`src/storage/recovery/replay.rs`).\n- Code that was repeated in replay is now shared: head lookup,\ndelete/retract payload, \"logged id else synthesize\", structural id\nminting.\n- `config.wal` and `config.historical` are cloned, not moved, so each\nphase takes `&AletheiaDBConfig`.\n- Docs: new \"Startup Phases\" section with a Mermaid diagram in\n`docs/architecture/storage-layer.md`.\n\n## CI fixes added after the PR opened\nThese are not part of the refactor. They fix checks that were red for\nother reasons.\n- **Security Audit (RUSTSEC-2026-0620, `curve25519-dalek` AVX-512 bug,\npublished 2026-11-29):** bumped `ed25519-dalek` 2 → 3, so our crate now\nuses the patched `curve25519-dalek` 5.1. `autumn-web` 0.11.0 (its latest\nrelease) still pulls 4.1.3, and no patched 4.x exists. On 4.1.3 the\naffected backend is used only in nightly builds, so the advisory is\nignored in `.cargo/audit.toml` and in the CI audit step, with the\nreason. Remove the ignore once `autumn-web` moves to `ed25519-dalek` 3.\n- **`wal::concurrent::tests::wait_for_room_contract` (macOS):** it ran\n20 ms rounds against a 30 ms bound. A sleep that overshot on macOS\nreached 31 ms. It now runs 60 ms rounds against a 200 ms bound, so it\nstill checks the same behaviour: each gap is under the bound, and the\nwhole wait is over it.\n-\n**`mcp::server_unit_tests::traverse_wall_clock_timeout_is_resource_exhausted`\n(macOS):** it raced a 1 ms timeout against a real traverse, which takes\nabout 20 ms. A late timer wake let the traverse win. The test now holds\nthe historical write lock, so the worker blocks and the deadline always\nfires. It also seeds 10 nodes instead of 3,000, so it drops from about\n14 s to under 1 s.\n\n## Planning\n- Brainstorming: where the phase helpers go, how to keep `config` whole,\nhow to group the values passed between phases, and one exhaustive replay\nmatch with no catch-all arm.\n- Reverse brainstorming (ways to break it): fallible steps in a\ndifferent order, enable resolved before disable, the persistence worker\nstarted before WAL rotation finishes, the adjacency hold lost, a\n`continue` that no longer exits early, wasm/feature cfg drift.\n- Six hats: covered facts, risks, value, ideas (a size guard test), and\nprocess (red → green → refactor → review).\n\n## TDD\n- **Red:** `tests/startup_function_size.rs` failed:\n`with_unified_config` was 1,170 lines and\n`replay_entries_into_storage_with_constraints` was 780 (limit 100).\n`tests/startup_phase_characterization.rs` records the current startup\nbehavior and passed on the old code.\n- **Green:** I split out the phases and the replay methods. The guard\npasses.\n- **Refactor:** I removed the duplicate code and wrote the comments in\nshort ASD-STE100 style. I kept the rationale for ordering and safety\n(#3407, #3419, #3428, #3616, #3617, #3850).\n\n## Review\nThree review agents checked the change:\n- startup order and behavior,\n- replay semantics, variant by variant,\n- cfg, quality, tests, and docs.\n\nThey found no behavior changes. The one difference: the trust-policy and\ndrift-monitor registries now open before the struct is built. They still\nopen in the same order, and nothing can be observed. All findings were\nfixed:\n- the guard now also checks `open_unified`, and its brace counter is\nstronger;\n- fields are private;\n- comments that had lost their rationale are back;\n- the comment that groups Checkpoint with the framing markers is fixed;\n- test comments no longer point to old line numbers;\n- new tests: one for the edge count, one for replication without a token\nfailing fast.\n\n## Test plan\n- [x] All CI checks green on the head: Ubuntu, macOS, and Windows test\nsuites (stable + nightly), Code Coverage, codecov/patch (96.5%),\nSecurity Audit, Linting, WASM, Feature Matrix, Cypher, and Mutants (PR\ndiff, 13 shards)\n- [x] `cargo test --no-fail-fast --features\n\"config-toml,mcp-server,sharding-rpc,simulation,cypher\"` locally: 8,511\npassed, 2 failed. Both failures are in the container, not the change:\n`havoc_flush_deadlock::test_flush_deadlock_on_io_error` and\n`regression_flush_corruption::test_metadata_corruption_on_error` make\nthe WAL dir read-only with chmod, and the container runs as root, which\nignores that. Both pass on CI.\n- [x] `cargo clippy --all-targets -- -D warnings` with every feature\nexcept the ONNX/AWS SDK ones (their download is blocked here)\n- [x] `cargo clippy --lib --no-default-features -- -D warnings`\n- [x] `cargo check --target wasm32-unknown-unknown\n--no-default-features` (no warnings in the changed files)\n- [x] `cargo fmt --all`\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\nhttps://claude.ai/code/session_01MxDNjobYKxTeSKHG8xwi3X\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-11-29T18:04:41-06:00",
          "tree_id": "7731f0b84820e10bafff0c0ca3a1d9436c9abe0e",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/936c53764fdf1a3cfa86869528ffaa0aadb96c16"
        },
        "date": 1795997669423,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 103.06806643146473,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.595820249014377,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 137.07451116073963,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 111.47508407105165,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 137.01223959579673,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 287895.2665661796,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}