{
  "lastUpdate": 1797351206252,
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
          "id": "b7a0df6eb4329ece3c015eaedc336b51e6667989",
          "message": "⚡ Bolt: start history reads from the cached write behind carry-forwards (reconstruction instructions -75.0%) (#4062)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RBk2KJsBBMtdry4DU1gXwYQ)_\n\n## 🎯 Workload\n\n`examples/bolt_temporal_reconstruction_workload.rs`: 500 nodes, each\nwritten 50 times (`anchor_interval` 50), through the public API. The\nquery phase does what an audit / history-browsing client does: per node,\n`AletheiaDB::get_node_history` (the engine behind the MCP\n`get_node_history` tool, which reconstructs every version oldest first),\nthen one `get_node_at_time` per recorded version. That is CLAUDE.md's\n\"<10ms temporal reconstruction\" path. The first commit moves the query\nphase into an out-of-line `query_phase()` so\n`--toggle-collect='*query_phase*'` counts it alone, and records the\nbaseline.\n\n## 📈 Profile (trunk `574d372`, callgrind)\n\n- Whole run 2,003.1M Ir; **query phase 755.4M (37.7%)**.\n- Inside the query phase: `get_node_history` **694.6M (91.9%)**;\n`reconstruct_node_properties` 685.2M; `PropertyDelta::apply_in_place`\n592.1M for **536,102 delta applications for 25,000 reconstructions\n(about 21 deltas each, a full walk to the anchor every time)**.\n`get_node_at_time` is 57.2M (7.6%; it hits the cache that\n`get_node_history` filled).\n- Whole-run self cost top: `serialized_size_recursive` 7.4% (size\nbookkeeping in `PropertyMapEdit::insert`, 5.0M calls, all from the delta\nwalk), `PropertyMapEdit::insert` 4.6%, `_int_free` 3.6%, `PropertyValue`\ndrop 3.3% + 3.1%, `malloc` 2.8%.\n\n## 💡 Hypothesis\n\n#3960 made a miss start from the cached predecessor: in an in-order\nscan, the version read just before is in the primary cache. But every\nordinary update appends a **structural carry-forward** before the new\nwrite (ADR-0061, `src/storage/historical/slices.rs`), so a real chain\nalternates write, carry-forward, write. History scans skip\ncarry-forwards, so the cached version is two steps back. The lookup ran\nonly at the first step (the carry-forward), always missed, and the walk\nwent to the anchor. #3960's benchmark calls `add_node_version` directly\nand has no carry-forwards, which is why it never showed. Looking past\nstructural versions should turn each history read into one delta\napplication.\n\n## 🔧 Change\n\n`reconstruct_iterative` (`src/storage/historical/reconstruct.rs`) tracks\nwhether every version it passed after the target is structural. While\nthat holds, it looks up each hot delta in the primary cache. The window\nends at the first non-structural delta, so a chain without\ncarry-forwards does exactly the lookups it did before (cost on a cold\ncarry-forward chain: one extra `peek`). The #3960 invariants S1 to S4\nare unchanged; the plan doc has an addendum.\n\nTests:\n- RED: `predecessor_behind_structural_carry_forward_is_looked_up`\n(partial hits 0 before the fix, 1 after).\n- `write_past_structural_window_is_not_looked_up`: the window stops at\nthe first write.\n- The S1/S4 property test `reads_match_writes_for_each_cache_state` now\nmarks random versions structural (run locally with\n`PROPTEST_CASES=5000`).\n\n### Also in this PR: trunk's red layer ratchet\n\nTrunk's Test Suite and Code Coverage are red on `574d372`:\n`tests/module_layout.rs::upward_layer_edges_stay_within_the_ratchet`\nreports `experimental -> db: 58 edges, budget 56`, from the two\n`crate::db::durable_write::write_sidecar` calls #4056 added in\n`trust_propagation.rs` and `drift_alarm.rs`. The helper depends only on\n`core` and `storage`, so it moves to `src/storage/durable_write.rs` (a\n`git mv`-only commit, then a wiring commit). `db` keeps the old path\nthrough `pub(crate) use crate::storage::durable_write`, and the two\nexperimental callers use the storage path. The budget is not touched;\nthe count is back to 56.\n\n## 📊 Measurement (callgrind, same container, same session)\n\n| Counter | Before (`a3f34d9`) | After (`7d4fa0a`) | Δ |\n|---|---:|---:|---:|\n| `query_phase` Ir (mean of 2) | 755,446,271 | 189,082,505 | **-75.0%**\n|\n| Whole run Ir (mean of 3) | 2,003,084,849 | 1,437,030,339 | **-28.3%**\n|\n| `apply_in_place` calls | 536,102 | (one per reconstruction) | |\n| DHAT total | 228,705,988 B / 1,201,770 blocks | 228,721,676 B /\n1,201,827 blocks | ±0.0% |\n\nRun-to-run spread: under 0.04% (total) and 0.09% (query phase).\n\nDHAT is flat: the delta walk shares `Arc`-backed values, so the saved\nwork is hashing, size bookkeeping and drop glue, not allocation.\n`bolt_history_audit_workload` (100 nodes, every version already\ncache-resident) is neutral: `reconstruct_node_properties` is unchanged\n(2.008M vs 2.011M), and the audit phase moves +0.9%, all in malloc\ninternals under `VersionDiff::compute` (heap layout, not code this PR\ntouches).\n\n## 🔬 Reproduce\n\n```bash\ncargo build --profile bench --example bolt_temporal_reconstruction_workload\nvalgrind --tool=callgrind --toggle-collect='*query_phase*' \\\n    target/release/examples/bolt_temporal_reconstruction_workload\nvalgrind --tool=callgrind target/release/examples/bolt_temporal_reconstruction_workload\n```\n\nCheck out `a3f34d9` for the baseline, `7d4fa0a` for the fix.\n\n## Gates run\n\n- `cargo +1.100.1 clippy --workspace --all-targets` with the CI\n`CLIPPY_FEATURES` (+ `semantic-reasoning`, `semantic-temporal`) `-D\nwarnings`: clean.\n- `cargo fmt --all -- --check`: clean.\n- `cargo test --lib` with the `just test` features: 6,807 passed. Plus\n`update_valid_time_supersession`, `temporal_api_tests`,\n`temporal_state_space`, `sentry_temporal_invariants`,\n`temporal_edge_tests`, `module_layout`, `documentation_validation`: all\npass.\n- `cargo check` for `--no-default-features --tests`,\n`semantic-reasoning`, `semantic-temporal`: clean.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-15T09:53:48-06:00",
          "tree_id": "e4c35e0bb3774364728212f372bfa6fa10f10648",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/b7a0df6eb4329ece3c015eaedc336b51e6667989"
        },
        "date": 1797351206251,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 162.20855984654406,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.327126546083505,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 148.79743442225185,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 132.86164341305437,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 153.97376288353152,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 349678.99071108736,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}