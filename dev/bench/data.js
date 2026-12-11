{
  "lastUpdate": 1796953385910,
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
          "id": "18cd5066aa6a20962191180279d6588d2e78f604",
          "message": "🗃️ Ledger: keep reconstruction-cache ghosts for full capacity so AS OF scans stay cached (instructions -54% @6k nodes, misses -92%) (#4005)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5R7Gk1vhyNPsWjTGrqtUGkys)_\n\nTemporal label scans (`AS OF ... MATCH (n:Label)`) over more than about\n5,000 nodes missed the historical reconstruction cache on almost every\nread, although their working set fit in it. This keeps ghost entries for\nthe full cache capacity so such scans get admitted. Full write-up:\n`docs/performance/ledger/asof-scan-cache-cliff.md`.\n\n## 🎯 Workload\n`examples/ledger_asof_property_workload.rs`: AQL `AS OF` +\nproperty-equality `WHERE` through `execute_aql`, 3 statements per\niteration, 50 iterations over 61 valid-time days. Fixture: 1,000 / 3,000\n/ 6,000 / 9,000 nodes, 2 labels (90/10), version skew (every 50th node\n60 versions, others 1 to 8, written by valid-time supersession),\nrenames, 30% null `city`, deletions, power-law `KNOWS` edges. `run` mode\nnow also prints `HistoricalStorage::cache_metrics` for `run_queries`.\n\n## 📈 Profile (callgrind, `--toggle-collect='*run_queries*'`, 6,000\nnodes, trunk `24aeb3c`)\n| Function (inclusive) | Ir | Share |\n|---|---:|---:|\n| `TemporalNodeScanIterator::next` | 2,943,569,124 | 91.0% |\n| `reconstruct_node_at` | 2,837,897,424 | 87.8% |\n| `HistoricalStorage::reconstruct_node_properties` (target) |\n2,021,021,250 | **62.5%** |\n| `PropertyDelta::apply_in_place` | 728,168,957 | 22.5% |\n| `find_node_version_at_time` | 702,401,574 | 21.7% |\n| `Arc<PropertyMap>::drop_slow` (evictions) | 270,554,331 | 8.4% |\n\nAt 3,000 nodes the target is 17.5%. Per-node cost: 229k Ir at 1,000\nnodes, 246k at 3,000, 539k at 6,000, 598k at 9,000.\n\n## 🧭 Plan\nUnchanged (a cache policy change, not a planner change). At 6,000 nodes:\n```text\nFilter [Eq { key: \"name\", value: String(\"N25\") }] | actual rows: 1\n  └─ TemporalNodeScan (vt=1578182400000000.0, tt=<now>) [label=Person] | actual rows: 5344\n```\n\n## 💡 Hypothesis\n`quick_cache` admits a new key cold (3% of capacity) and promotes it to\nhot only when it returns while still remembered as a ghost. The default\nghost list is 50% of capacity: 5,000 for the default 10,000-entry cache.\nA temporal label scan reads one version per node in the same order every\nstatement. When the scan is longer than the ghost list, each ghost is\npushed out by the keys behind it before the next statement returns to\nit, so no key is ever promoted. Past day 8 almost every node's visible\nversion is the same on every day, so the working set (about one version\nper node) fits in the cache at 6,000 and 9,000 nodes, yet 82 to 98% of\nreads miss.\n\n## 🔧 Change\n`HistoricalStorage` builds its four reconstruction caches (node and edge\nproperty, node and edge anchor) with `ghost_allocation = 1.0`\n(`RECONSTRUCTION_CACHE_GHOST_ALLOCATION`). Capacity, the hot/cold split\nand all callers are unchanged. No index added, no on-disk format change,\nno new crate.\n\n## 📊 Measurement (callgrind Ir in `run_queries`; misses =\n`full_reconstructions` from `cache_metrics`)\n| Nodes | Ir before | Ir after | Δ Ir | misses before | misses after |\n|---:|---:|---:|---:|---:|---:|\n| 1,000 | 228,972,371 | 229,313,574 | +0.15% | 1,330 | 1,619 |\n| 3,000 | 739,163,597 | 733,395,103 | −0.78% | 28,279 | 26,471 |\n| 6,000 | 3,233,722,172 | 1,483,466,965 | **−54.1%** | 733,577 | 60,582\n|\n| 9,000 | 5,385,813,373 | 2,356,969,034 | **−56.2%** | 1,314,075 |\n144,858 |\n\nSipHash keys are random per run, so the same build varies by about 0.6%;\n1,000 and 3,000 nodes are flat within that. At 6,000 nodes\n`reconstruct_node_properties` falls 2,021,021,250 → 270,201,195 Ir\n(−86.6%) and `apply_in_place` 728,168,957 → 60,759,856. A scan longer\nthan the cache itself (12,000 nodes) still misses: that is a capacity\ndecision, left alone here.\n\n## ✅ Equivalence\n- `LEDGER_MODE=dump` digest (every `get_node_at_time` at every\nvalid-time day × 8 transaction-time marks, plus every AQL statement's\nfull sorted rows at every day): identical before and after,\n`23e301b19b8c9835` at 3,000 nodes (1.49M point reads, 22,320 statements)\nand `9d31402d443542d6` at 6,000 nodes (2.98M point reads, 44,640\nstatements). Covers renames, deletions, nulls, 60-version hubs, every\nday boundary and tx marks.\n- `LEDGER_MODE=verify` at 6,000 nodes against the\n`find_nodes_by_property_at` oracle: 0 mismatched queries of 6,588,\nbefore and after.\n- Cache values are immutable per `VersionId`; the change only decides\nwhich keys stay resident. No scoping, MVCC or transaction-boundary\nchange.\n- `cargo test --lib` (CI features + cypher): 6,681 passed, unchanged\ntests.\n- New test\n`storage::historical::tests::repeated_scan_that_fits_the_cache_hits_it`:\n3,000 versions through a 4,096-entry cache; fails on the baseline commit\n(2,220 hits on the fourth pass, 74%), passes with the change (3,000,\n100%).\n\n## 💸 Write cost\nThe write path inserts every new version into the property cache, so it\nalso feeds the ghost list. Whole-program Ir with `LEDGER_QUERY_ITERS=0`\n(fixture build only, 6,000 nodes): 7,213,358,833 → 7,222,144,599\n(+0.12%, inside noise). No WAL bytes or fsync change. Memory: a ghost\nkeeps only a key hash; at most 12,000 more ghost slots across the four\ndefault caches, a few hundred KB per database.\n\n## 🔬 Reproduce\n```text\ncargo build --profile bench --features cypher --example ledger_asof_property_workload\nfor n in 1000 3000 6000 9000; do\n  LEDGER_NODES=$n LEDGER_QUERY_ITERS=50 valgrind --tool=callgrind \\\n    --toggle-collect='*run_queries*' --callgrind-out-file=/tmp/ledger_$n.cg \\\n    target/release/examples/ledger_asof_property_workload\ndone\nLEDGER_NODES=6000 LEDGER_MODE=dump   target/release/examples/ledger_asof_property_workload\nLEDGER_NODES=6000 LEDGER_MODE=verify target/release/examples/ledger_asof_property_workload\n```\nCommits: `b5d2e94` (harness counters, RED test, baseline doc), `257a246`\n(the change, after numbers, CHANGELOG).\n\nSandbox note: `--all-features` clippy can't build here (`ort-sys`\ndownload); clippy ran with CI's lint feature set plus `cypher`, clean.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-10T19:11:44-06:00",
          "tree_id": "2fee7e482c605093c1990bdd9f31bf1c9e2e545f",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/18cd5066aa6a20962191180279d6588d2e78f604"
        },
        "date": 1796953385909,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 200.77249970675143,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.92525059400485,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 159.02633146051684,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 138.3521660619545,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 160.27019035913943,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 359283.82242167334,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}