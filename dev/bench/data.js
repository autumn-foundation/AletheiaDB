{
  "lastUpdate": 1797192807210,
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
          "id": "e7bb0178dd78d1e941a1138109e3069f13782392",
          "message": "⚡ Bolt: no per-entity hash maps in in-order temporal timelines (recovery instructions -6.7%, allocs -15.9%) (#4028)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5R8jiP2mUhnNqrcf9ydhLAdD)_\n\n## 🎯 Workload\n\n`examples/bolt_recovery_workload.rs`: crash-recovery cold start,\n`AletheiaDB::open()` against a checkpoint (3,000 nodes) plus a WAL tail\n(800 nodes, out-degree 4), through the public API. That is CLAUDE.md's\n`<5s` recovery path. `open()` rebuilds the temporal index from all\n19,000 loaded versions (`wire_temporal_indexes` →\n`rebuild_temporal_index_from_versions` →\n`TemporalIndexes::insert_version`). The same `insert_version` runs on\nevery write.\n\n## 📈 Profile (trunk `9b41b36`, callgrind + DHAT)\n\n- Total 383.4M Ir. `restore_state` 54%, `load_indexes_startup` 34%,\n`wire_temporal_indexes` 21.1%, **`TemporalIndexes::insert_version` 50.9M\n(13.3%)**, of which `EntityTimeline::insert` is 27.4M for 38,000 calls\n(about 720 Ir each, mostly malloc). malloc/free together are about 22%\nself.\n- DHAT: 358,354 blocks. The top sites are all per-entity temporal-index\nstructures: `Vec<TimelineEntry>` growth 38,000 (10.6%), **`HashMap<u32,\nusize>` position maps 38,000 (10.6%)**, **`HashMap<VersionId, u32>`\n(SipHash) 19,000 (5.3%)**, and the `version_metadata` Vec 19,000 (5.3%).\n\nSo an entity with one version cost 6 heap blocks, and 3 of them (15.9%\nof all blocks in the process) were lookup maps over 1 or 2 entries.\n\n## 💡 Hypothesis\n\n- Metadata indices are dense per entity (`0..version_metadata.len()`).\nThe position map can therefore be a `Vec` indexed by metadata index\ninstead of a hash map.\n- When versions arrive in start order, the entry at position `p` has\nindex `p`. That covers the write path's append and the startup rebuild.\nIn that case the map is the identity and needs no storage.\n- The `VersionId → slot` reverse map only exists to keep batch insert\nfrom going O(M×N). A scan of up to 16 `VersionId`s is cheaper than a\nSipHash probe, so the map is needed only past that size.\n\n## 🔧 Change (`src/index/temporal.rs`)\n\n- `EntityTimeline::metadata_to_position: HashMap` becomes `positions:\nVec<usize>`. Invariant: an empty map means the timeline is in identity\norder (a single insert that happens to restore identity keeps its exact\nmap; a batch rebuild drops it). An absent index reads as `NO_POSITION`.\nThe first out-of-order insert materializes the map, and the shift update\nis unchanged. `rebuild_position_map` (after batch sort/dedup) drops the\nmap again when the result is in identity order. The length is bounded by\nthe largest metadata index + 1, so by `max_versions_per_entity`.\n- `EntityTimelines::version_id_to_idx` becomes `Option<HashMap>`, built\nonce the entity passes `REVERSE_MAP_THRESHOLD = 16` versions. Below\nthat, `find_metadata_index` scans `version_metadata`.\n- All lookups (`update_end_time`, `entry_contains_point`, the `Reject`\nduplicate check) go through `position_of`. No public API, lock order,\non-disk format or `unsafe` changes. No new crate.\n\n## 📊 Measurement (same machine, same session)\n\n| Counter (tool) | Before (`9b41b36`) | After | Δ |\n|---|---|---|---|\n| `recover` total Ir, median of 5 (callgrind) | 383,375,171 |\n357,522,467 | **−6.7%** |\n| `TemporalIndexes::insert_version` incl. Ir | 50,909,921 | 24,775,123 |\n−51% |\n| Heap blocks allocated (DHAT) | 358,354 | 301,359 | **−15.9%** |\n| Bytes allocated (DHAT) | 165,357,932 | 159,552,804 | −3.5% |\n| Live blocks after `open()` (DHAT t-end) | 204,840 | 147,840 | −27.8% |\n| Live bytes after `open()` (DHAT t-end) | 51,543,038 | 46,237,414 |\n−10.3% |\n\nRaw runs: before 383,341,897 / 383,476,453 / 383,230,304 / 383,456,562 /\n383,375,171. After 357,558,984 / 357,522,467 / 357,908,225 / 357,266,720\n/ 356,960,347. The spread is about 0.2%, as the harness header says.\n\nCollateral check on other workloads (2 callgrind runs each, before →\nafter):\n\n| Workload | Ir | DHAT blocks |\n|---|---|---|\n| `bolt_workload` (mixed read/write) | 1,793.1M → 1,702.3M (**−5.1%**) |\n1,742,386 → 1,607,448 (−7.7%) |\n| `bolt_temporal_workload` (AS OF reads) | 416.2M → 402.7M (−3.2%) |\n402,980 → 396,482 (−1.6%) |\n\nThe baseline is in its own commit (b394abe), in the harness header.\n\n## ✅ Behavior\n\n- Existing tests pass unchanged: `cargo test --lib` with the CI features\n(6,747 passed), plus `recovery`, `open_durable`,\n`index_persistence_recovery`, `sentry_temporal*`, `sentinel_temporal`,\n`aql_as_of_property_filter`, `aql_temporal_window`,\n`temporal_adjacency_integration_tests`, `module_layout` and\n`documentation_validation`.\n- New tests in `src/index/temporal/tests.rs`:\n- a proptest that checks the position map against a linear scan after\nevery op, across single inserts (in and out of order, with index gaps)\nand batch inserts under all three dedup policies, and checks that an\nempty map implies identity order (the invariant lookups rely on);\n- an identity-order guard (no map allocated for in-order inserts; map\nbuilt on the first retroactive insert);\n  - batch rebuild drops or keeps the map correctly;\n- reverse map built exactly past 16 versions, with lookups and duplicate\nrejection correct on both sides of the threshold.\n- The Ledger AS OF oracle (`LEDGER_MODE=dump LEDGER_NODES=3000`, 1.49M\npoint reads + 22K AQL statements) gives digest `23e301b19b8c9835`,\nidentical to trunk's recorded digest.\n- `cargo +1.100.1 clippy --workspace --all-targets` with the CI lint\nfeatures, `-D warnings`: clean. `cargo fmt --all -- --check`: clean.\n\n## 🔬 Reproduce\n\n```text\ncargo build --profile bench --example bolt_recovery_workload\nrm -rf /tmp/bolt_recovery_workload_data\nBOLT_MODE=setup BOLT_CKPT_NODES=3000 BOLT_TAIL_NODES=800 BOLT_OUT_DEGREE=4 \\\n    target/release/examples/bolt_recovery_workload\ncp -a /tmp/bolt_recovery_workload_data /tmp/rec_fixture   # restore before each run\nBOLT_MODE=recover valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out -- \\\n    target/release/examples/bolt_recovery_workload\nBOLT_MODE=recover valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out -- \\\n    target/release/examples/bolt_recovery_workload\n```\n\nhttps://claude.ai/code/session_014SDXs5TNe2Y73oajHtJB7v\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-13T13:25:10-06:00",
          "tree_id": "2a8c40e2a370ba9901a7f67c5572ede42d26ab67",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/e7bb0178dd78d1e941a1138109e3069f13782392"
        },
        "date": 1797192807210,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 104.12344414718159,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.99415369766016,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 103.70382852608621,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 99.32439801549386,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 107.59862330321212,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 281623.39580897614,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}