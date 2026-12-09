{
  "lastUpdate": 1796850032308,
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
          "id": "bcdbd63756432deb39b0747be9ff7ee8dc4611f5",
          "message": "🗃️ Ledger: test valid-time hits' tx entries directly in AS OF lookups (instructions -23.6%, lookup -46%) (#3996)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RP5jnFFqk127d3u4DM6q3jM)_\n\n## 🎯 Workload\n\nThe Ledger `AS OF` workload,\n`examples/ledger_asof_property_workload.rs`, run through\n`AletheiaDB::execute_aql`:\n\n```text\nAS OF '<t>' MATCH (n:Person) WHERE n.name = '<v>' RETURN n.age\nAS OF '<t>' MATCH (n:Person) WHERE n.age = <k> RETURN n.name\n```\n\nFixture at 1,000, 3,000 and 6,000 nodes (default 3,000): 90% `Person`,\n10% `Company`. Every 50th node has 60 versions and the rest have 1 to 8.\nEvery 25th node is renamed on day 5, 30% have no `city`, and every 97th\nnode is deleted on day 6. There are about 11,700 power-law `KNOWS`\nedges. Every write goes through `update_node_with_valid_time`, the\nvalid-time supersession path (ADR-0061).\n\n## 📈 Profile\n\nCallgrind, `--toggle-collect='*run_queries*'`, 3,000 nodes, 150\nstatements, trunk `7b3bcd1`:\n\n| Function (inclusive) | Share |\n|---|---:|\n| `TemporalNodeScanIterator::next` | 85.4% |\n| `reconstruct_node_at` | 79.9% |\n| `HistoricalStorage::find_node_version_at_time` | 60.4% |\n| **`TemporalIndexes::find_version_at_point_impl`** (target) | **51.1%**\n|\n| ↳ `EntityTimeline::find_indices_at_point` (900,000 calls) | 18.2% |\n| ↳ `HashMap<u32, ()>::insert` (SipHash, 539,850 calls) | 10.2% |\n| `reconstruct_node_properties` | 13.5% |\n\n## 🧭 Plan\n\nThe plan does not change. It is `Filter` over `TemporalNodeScan\n[label=Person]` before and after. The change is inside the per-node\nversion lookup under `TemporalNodeScan`.\n\n## 💡 Hypothesis\n\nSupersession closes the old version's valid interval through a\nstructural copy, and that copy's transaction-time interval stays\n**open**. A node with V updates has 2V−1 index entries and about V open\ntransaction-time intervals. I measured the sizes per lookup: 2\nvalid-time hits against 2 to 8 transaction-time hits, and 2 against 61\non the hubs. Each point lookup collected **every** transaction-time hit,\nthen intersected it with the 2 valid-time hits. Past 16 entries it built\na SipHash `HashSet` to do that. So the lookup is O(V), when it could be\nO(log V + K_valid).\n\n## 🔧 Change\n\n`find_version_at_point_impl` now walks the valid-time hits lazily. For\neach one it checks that version's transaction-time entry through the\ntimeline's existing `metadata_to_position` map, an identity-hashed O(1)\nprobe. No new state, index or write cost. The new\n`EntityTimeline::entry_contains_point` is the same membership test as\nbefore because a metadata index occurs at most once per timeline:\n`insert` takes a fresh index and `insert_batch` deduplicates. When more\nthan one version is visible at the point, the lookup falls back to the\nold intersection, so the output **sequence** is identical, not just the\nset. Edges share this path.\n\nI tried something first and dropped it. Keeping the collection but\nskipping the HashSet when one side is small gave only −3.4% Ir\n(`docs/performance/ledger/asof-point-lookup.md`).\n\n## 📊 Measurement\n\nCallgrind Ir in `run_queries`, `LEDGER_QUERY_ITERS=50` (150 statements):\n\n| Nodes | Before | After | Δ |\n|---:|---:|---:|---:|\n| 1,000 | 301,976,577 | 227,877,100 | **−24.5%** |\n| 3,000 | 961,718,137 | 734,422,677 | **−23.6%** |\n| 6,000 | 3,896,373,814 | 3,281,964,546 | −15.8% |\n\n`find_version_at_point_impl`, inclusive:\n\n| Nodes | Calls | Before | After | Δ | Ir/lookup |\n|---:|---:|---:|---:|---:|---:|\n| 1,000 | 150,000 | 161,166,237 | 87,137,466 | −45.9% | 1,074 → 581 |\n| 3,000 | 450,000 | 488,980,181 | 261,933,474 | −46.4% | 1,087 → 582 |\n| 6,000 | 900,000 | 978,517,886 | 523,861,674 | −46.5% | 1,087 → 582 |\n\n`find_indices_at_point` on the transaction-time timeline (450,000 calls\nat 3k) and the `HashMap<u32, ()>` build no longer run on this path.\nThere is no storage-call, WAL or lock change: the read takes the same\nDashMap shard guard as before and for a shorter time.\n\nAt 6,000 nodes the query total falls less because\n`reconstruct_node_properties` jumps from 290 to 2,514 Ir per call there\n(57% of the run). That looks like a property-cache capacity cliff, and\nit is a separate target.\n\n## ✅ Equivalence\n\n- **Digest, before vs after:** `LEDGER_MODE=dump` covers 1,488,000\n`get_node_at_time` reads: every node × 62 valid-time days × 8\ntransaction-time marks (past and now), with 1,288,546 found. It also\ncovers the sorted rows of 22,320 AQL `AS OF` statements (246,655 rows),\nwith wall-clock fields left out. The digest is `23e301b19b8c9835` on\ntrunk (same on two runs) and after the change. The fixture covers\ndeletions, renames, null `city`, 60-version hubs and every valid-time\nday boundary.\n- **Oracle:** `LEDGER_MODE=verify` against `find_nodes_by_property_at`\ngives 0 mismatches at 1k, 3k and 6k nodes.\n- **Model tests**, committed before the change and passing on trunk\n(`src/index/temporal/tests.rs`):\n- `point_reference` models the old algorithm exactly, including the\norder of the result.\n- A 60-update supersession history is checked at every boundary on the\nsingle-insert and batch-insert paths.\n- A proptest covers random overlapping, open, duplicate-start and closed\nintervals with valid and transaction end-time updates, including points\nwhere several versions are visible.\n- **Scoping:** the change is below namespace, tenant and RBAC filtering\nand does not touch MVCC.\n\n## 💸 Write cost\n\nNone. No new index or state. The write path is untouched.\n\n## 🔬 Reproduce\n\n```text\ncargo build --profile bench --features cypher --example ledger_asof_property_workload\nLEDGER_MODE=dump   target/release/examples/ledger_asof_property_workload\nLEDGER_MODE=verify target/release/examples/ledger_asof_property_workload\nfor n in 1000 3000 6000; do\n  LEDGER_NODES=$n LEDGER_QUERY_ITERS=50 valgrind --tool=callgrind \\\n    --toggle-collect='*run_queries*' --callgrind-out-file=/tmp/ledger_$n.cg \\\n    target/release/examples/ledger_asof_property_workload\ndone\n```\n\nCommits: `96a1656` adds the model tests and the baseline, `37c9898` adds\nthe dump mode (baseline digest), and `3e8e855` is the change.\n\n## Gate\n\n- `cargo fmt --all` is clean.\n- `cargo clippy --workspace --all-targets` with the CI lint features\nplus `cypher`, `-D warnings`, is clean. `--all-features` cannot build in\nthis sandbox because `ort-sys` cannot download ONNX Runtime.\n- `cargo test --no-fail-fast` with the `just test` features: 9,161\npassed and 2 failed. The two failures are\n`test_metadata_corruption_on_error` and\n`havoc_flush_deadlock::test_flush_deadlock_on_io_error`. Both use\npermission-based I/O fault injection, which does not work when the tests\nrun as root. They fail the same way on trunk in this sandbox.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-09T14:49:09-06:00",
          "tree_id": "367edd79f07aa3627046673c88fc8eca845a5b98",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/bcdbd63756432deb39b0747be9ff7ee8dc4611f5"
        },
        "date": 1796850032308,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 128.12862754642111,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 12.999679741207007,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 136.55517377681775,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 126.15193887346771,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 143.248967415338,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 278885.993902231,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}