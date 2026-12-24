{
  "lastUpdate": 1798154519099,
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
          "id": "86ade96a4953043ca930e56dc81fa89770622ebd",
          "message": "🗃️ Ledger: read a shared history once per temporal join (instructions -60%, versions rebuilt -82%) (#4197)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RDPB88kd3gph2MTrMzVetmx)_\n\nAn AQL temporal join (`ALIGN`) rebuilt every participant's history once\nper matched row, so a customer with 300 orders was read 300 times, under\nthe `historical` read guard. Each history is now read once per query. On\nthe workload below, instructions fall 60% and versions rebuilt fall 82%.\nResults are identical.\n\n## 🎯 Workload\n`examples/ledger_temporal_join_workload.rs`, through `execute_aql`. At\nthe default 2,000 purchases: 200 customers (1 to 12 versions, every 50th\nhas 60), 200 products, 10 suppliers (4 to 13 versions), purchases with 1\nto 4 versions, and `PLACED_BY` targets drawn as `n * u^3`, so a few\ncustomers have most orders. It includes late starts, corrections,\nretractions, closed edges and a second namespace. q0 and q1 are the two\nexamples in `docs/guides/temporal-joins.md`, q2 is one customer's\norders, and q3 is one order (nothing repeats: the worst case).\n\n## 📈 Profile\ncallgrind, 2,000 purchases: `TemporalJoinIterator` without its input is\n**89.2%** of 471,958,330 Ir. It made 21,000 `get_node_history` calls and\nrebuilt 199,317 versions in 5 rounds.\n\n## 🧭 Plan\nUnchanged, and it was right: `TemporalAlign` over `Filter` over\n`IndexedTraversal` over `NodeScan` (q0, q1) or `PropertyScan` (q2, q3).\nThe change is inside `TemporalAlign`.\n\n## 💡 Hypothesis\n`drain` walks, reconstructs, dedups and sorts each participant's whole\nhistory per matched row. The transaction-time coordinate is fixed and\none read guard spans all rows, so a shared node gives the same timeline\neach time: an N+1 on history reads.\n\n## 🔧 Change\n`drain` counts how many rows name each node, hands the timeline from row\nto row, and drops it after its last use. A node matched once is never\nkept, and nothing outlives the query. No index, format, lock order, plan\nor public API change.\n\n## 📊 Measurement\n\n| Purchases | Ir before | Ir after | delta | versions rebuilt | after |\n|---:|---:|---:|---:|---:|---:|\n| 500 | 145,457,094 | 46,992,657 | -67.7% | 64,355 | 9,077 |\n| 2,000 | 471,958,330 | 188,960,752 | **-60.0%** | 199,317 | 35,124 |\n| 8,000 | 1,840,833,569 | 938,771,359 | -49.0% | 683,288 | 139,149 |\n\n| At 2,000 purchases | before | after | delta | tool |\n|---|---:|---:|---:|---|\n| q0 | 385,749,117 | 144,907,569 | -62.4% | callgrind |\n| q1 | 47,125,870 | 38,123,138 | -19.1% | callgrind |\n| q2 | 40,580,505 | 5,574,479 | -86.3% | callgrind |\n| q3 (nothing shared) | 648,876 | 641,028 | -1.2% | callgrind |\n| `get_node_history` calls | 21,000 | 11,499 | -45.2% | callgrind |\n| Join work, almost all under the read guard | 420.8M | 143.1M | -66.0%\n| callgrind |\n| Heap blocks | 479,551 | 259,403 | -45.9% | DHAT |\n| Peak live bytes | 22,497,420 | 22,574,524 | +0.3% | DHAT |\n\nq3 is +0.8% at 500 and +1.1% at 8,000. q1 alone is below the 20% floor\nat 500 and 2,000.\n\n## ✅ Equivalence\n- `verify`: 80 queries per size against an independent client-side loop\nover point-in-time reads, 0 mismatches.\n- `dump`: 540 statements per size under 3 namespace scopes, with a\ntransaction-time pin, `AS OF` binds to closed edges and retracted\ncustomers, a shared driver and parallel edges. Digests are identical\nbefore and after at 500, 2,000 and 8,000 purchases.\n- New proptest: a batch of rows answers, in order, what each row answers\nalone, with repeated nodes, one node in both roles, backfills,\nretractions and deletes. It ran 5,000 cases, and a deliberate timeline\nmix-up fails it.\n- `temporal_join_reads_a_shared_participant_once` fails on the baseline\ncommit (92 allocations per extra order) and passes now.\n\n## 💸 Write cost\nNone: no index and no write-path change.\n\n## Also in this PR\n`trunk` fails `top_level_test_files_stay_within_the_ratchet` (261 files,\nbudget 259), because #4172 and #4177 each added a `tests/*.rs` file\nwhile #4108 capped their number. The last commit moves those two files\ninto `tests/integration/` unchanged. Several open PRs carry the same\nmove.\n\n## 🔬 Reproduce\n```text\ncargo build --profile bench --example ledger_temporal_join_workload\nLEDGER_MODE=verify target/release/examples/ledger_temporal_join_workload\nLEDGER_MODE=dump   target/release/examples/ledger_temporal_join_workload\nLEDGER_NODES=2000 valgrind --tool=callgrind --toggle-collect='*run_queries*' \\\n    target/release/examples/ledger_temporal_join_workload\n```\nFull tables: `docs/performance/ledger/temporal-join.md`.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-24T16:03:20-06:00",
          "tree_id": "ed7c35ae1ed2763e4c6d042e844a54ddf33981ec",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/86ade96a4953043ca930e56dc81fa89770622ebd"
        },
        "date": 1798154519098,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 418346.4506272903,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 23.829208098864523,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 142.30672445905932,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 128.16821267717637,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 142.46939029005532,
            "unit": "ns"
          },
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 141.01778974235424,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}