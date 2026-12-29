{
  "lastUpdate": 1798510111049,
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
          "id": "24a3c1b80e053e38be3ea8086dc40b63625bff52",
          "message": "🗃️ Ledger: answer IN lists and OR chains from the property index (batch-lookup instructions -96% at 5k, scan rows 4,157→16) (#4273)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RCqvN513jG4oAUaqKjVp9pa)_\n\nA property index answered `=`, ranges and `STARTS WITH`. `n.email IN\n[..]` read every node of the label, although `email` was indexed. Now an\n`IN` list, and an `OR` of equalities on one property, read one index\nbucket for each value. Rows and row order do not change.\n\n## 🎯 Workload\nBatch lookups: 20 emails, 3 uncommon cities with an unindexed equality,\na 3-way `OR`, a top 10 over 2 cities, and a two-variable Cypher pattern\nthat starts from 20 emails. They run through `execute_aql` and\n`execute_cypher`.\n\nThe fixture has 5,000 nodes by default (also 1,000 and 20,000): 85%\n`Person`, 1 to 60 versions per node, power-law `KNOWS` edges, 30%\nwithout a city, stored nulls, deletions, retractions, two namespaces.\n\n## 📈 Profile (5,000 nodes, before)\nThe scan and its filter take 85% to 98% of the four statements that were\nsplit. For the Cypher pattern, `first_node_matches` takes 97%. In a\nsession that also runs the single-key lookups of the same harness, the\nbatch lookups are 93% of the instructions.\n\n## 🧭 Plan\n```text\nbefore  Filter [In email, 20 values] > NodeScan [Person]                                   actual rows: 4157\nafter   Filter [In email, 20 values] > PropertyValuesScan [Person, key=email, values=20]   actual rows: 16\n```\n\n## 💡 Hypothesis\nThe planner has no index path for a list of values, so it falls back to\na label scan. The filter then compares each node with each value.\n\n## 🔧 Change\n- New operator `PropertyValuesScan`. The planner picks it when its\nbuckets hold fewer nodes than an indexed equality, a range or the label.\n- The multi-variable Cypher matcher takes its first node from the same\nlookup.\n- The whole `WHERE` stays above the scan, and ids stay ascending.\n- With a small `LIMIT`, the planner keeps the label scan or the `ORDER\nBY` index scan when it estimates that these stop sooner.\n- **Concurrent writes:** a node can move from one listed value to\nanother between two bucket reads. The index counts such moves. A read\nthat saw one starts again, and after 8 tries reads the label.\n\nNo on-disk format, lock order or default changes.\n\n## 📊 Measurement\ncallgrind instructions, 20 rounds, one core:\n\n| Nodes | before | after | delta |\n|---:|---:|---:|---:|\n| 1,000 | 218,297,957 | 26,702,626 | -87.8% |\n| 5,000 | 1,006,920,809 | 41,710,788 | -95.9% |\n| 20,000 | 3,858,572,577 | 94,749,586 | -97.5% |\n\n| 5,000 nodes | instructions | rows from the scan (`PROFILE`) |\n|---|---:|---:|\n| 20 emails | -96.5% | 4,157 → 16 |\n| status and 3 cities | -77.2% | 2,248 → 261 |\n| `OR` of 3 emails | -98.1% | 4,157 → 3 |\n| 2 cities, top 10 | -86.2% | 4,157 → 172 |\n| Cypher pattern from 20 emails | -98.0% | not counted |\n| all 20 cities (outside the mix) | -2.6% to +1.5% | 4,157 → 3,226 |\n\nThe last row keeps 78% of the label, so the index cannot help it.\n\n## ✅ Equivalence\n- Digests of 14,880 statements, hashed in row order, are the same before\nand after at 1,000 and 5,000 nodes. They cover null in a list, an empty\nlist, `Int`/`Float` twins, `NOT IN`, `LIMIT` without a sort, deleted and\nretracted nodes, and three namespace scopes.\n- 340 statements match a Rust oracle.\n- Proptests compare no index with each kind of index, in AQL and Cypher.\n`AS OF` reads do not use the index, and a test pins that.\n- With the check for moved nodes removed, the concurrency test finds 70\nmissed reads.\n\n## 💸 Write cost\nNo index is added. Instructions in `CurrentIndexes::insert_node` over\ntwo runs: +0.1% to +0.8%.\n\n## Tests\nCI's clippy set and the doc tests pass. The full `--tests` run had four\nfailures:\n- One new test used an unsupported `RETURN`. It is fixed and passes.\n- Two I/O fault-injection tests (`test_flush_deadlock_on_io_error`,\n`test_metadata_corruption_on_error`) fail here because the sandbox runs\nas root.\n- `untampered_mixed_history_still_verifies_after_reopen` failed once,\nthen passed every rerun (more than 80). It reads the chain head without\nwaiting for the background sealer. This PR does not touch it.\n\n## 🔬 Reproduce\n```bash\ncargo build --profile bench --features cypher --example ledger_conjunctive_filter_workload\nexport LEDGER_SET=in LEDGER_QUERY_ITERS=20\nB=target/release/examples/ledger_conjunctive_filter_workload\nLEDGER_MODE=verify $B; LEDGER_MODE=dump $B; LEDGER_MODE=explain $B\ntaskset -c 0 valgrind --tool=callgrind --toggle-collect='*run_queries*' $B\n```\nFull report: `docs/performance/ledger/in-list.md`.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-28T19:47:22-06:00",
          "tree_id": "8721bc106851ba434d8a7bafca48d463777998b5",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/24a3c1b80e053e38be3ea8086dc40b63625bff52"
        },
        "date": 1798510111048,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 290755.700522825,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.676741386214385,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 111.01704481756153,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 103.92377528914672,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 113.37020059745413,
            "unit": "ns"
          },
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 101.90258594468929,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}