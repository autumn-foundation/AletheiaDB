{
  "lastUpdate": 1798426439507,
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
          "id": "e0cdcdfe65dff02cb02d2ae8abf9293c7c62dd0a",
          "message": "🗃️ Ledger: scan a past snapshot until its searches pay for an HNSW (as-of vector search instructions -98% at 8k, HNSW builds 11→0) (#4252)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RJgYd1FKJEFugJYgDqhT4tU)_\n\nOn a store with more than 4,096 vectors, the first as-of vector search\nnear a past time built an HNSW for that time. Now the search scans the\nsnapshot until 64 searches have asked for the same group of snapshots,\nand builds then.\n\n### 🎯 Workload\n\n`examples/ledger_vector_history_workload.rs` with `LEDGER_SET=search`:\n25 calls of `find_similar_as_of_in`, 5 at five past times and 20 about\none past time. The fixture has 5,000 to 16,000 documents (128\ndimensions, 12 topics, every 9th with no embedding), then 600\ntransactions with version skew, late, null and deleted embeddings.\nDefault index config and tiers.\n\n### 📈 Profile\n\n| Share of the session (callgrind) | 5,000 | 8,000 |\n|---|---:|---:|\n| Build of 6 anchor HNSWs | 97.0% | 99.7% |\n| Build of 5 HNSWs of the changes since the anchor | 2.6% | 0.1% |\n| Read of the snapshot from the spill file | 0.2% | 0.1% |\n\n### 🧭 Plan\n\nThese are API calls with no `explain()`. The plan is the choice between\na scan and an HNSW, counted by `hnsw_builds`: 11 before, 0 after, at\nthree sizes.\n\n### 💡 Hypothesis\n\nOne build costs as much as 142 to 267 scans (measured for 4,500 to\n14,400 vectors, 128 and 768 dimensions). The cache keeps 4 entries, and\na question about another time starts again. So most builds never pay for\nthemselves.\n\n### 🔧 Change\n\n`SearchCache` counts the scans of each group of `full_snapshot_interval`\nsnapshots. After 64 (`SCANS_PER_BUILD`), one search builds the HNSW and\nthe count starts again. Searches that come during the build scan;\nbefore, each built its own. A range search scans the state that it\nalready holds. `exact_search_limit = 0`, other metrics and quantized\nindexes still build at the first search. No file format, lock order or\nconfig default changes. ADR-0072 has the new rule.\n\n### 📊 Measurement\n\nInstructions, `valgrind --tool=callgrind\n--toggle-collect='*run_queries*'`:\n\n| Documents | before | after | delta |\n|---:|---:|---:|---:|\n| 5,000 | 10,030,238,939 | 238,463,270 | **-97.6%** |\n| 8,000 | 18,711,074,090 | 382,599,839 | **-98.0%** |\n| 16,000 | 48,934,178,997 | 763,079,431 | **-98.4%** |\n\n**What gets slower:**\n\n- Worst case, 65 questions about one past time (the 65th builds, after\n64 scans): 1,701,558,996 → 2,252,099,960, **+32.4%**, once per build.\n- Questions 2 to 64 about one group cost a scan (about 9M instructions\nat 5,000 documents) and not an HNSW search (0.3M). The first one no\nlonger waits for the build. Both grow with the store.\n\n### ✅ Equivalence\n\n**The top 10 can change**, because the scan is exact and the HNSW was\nnot. `LEDGER_MODE=recall` compares 96 searches at 12 times with a scan\nof the harness's own write log:\n\n| Documents | recall@10 before | after | worst search | hits wrong for\ntheir time |\n|---:|---:|---:|---:|---:|\n| 2,000 | 1.0000 | 1.0000 | 10/10 | 0 |\n| 6,000 | 0.9969 | 1.0000 | 9/10 → 10/10 | 0 |\n| 8,000 | 0.9917 | 1.0000 | 8/10 → 10/10 | 0 |\n\n- `dump` gives the same digest at 2,000 documents, where no search built\nan HNSW.\n- The proptest `a_large_snapshot_answers_like_a_scan` went in with the\nbaseline and passed there. It covers removals, retention limits, group\nsizes, range searches, and up to 199 repeats, so it crosses the switch.\n- After 64 searches of one group the answers are approximate again, as\nbefore.\n- Tests: the full suite passes with CI's features. Two WAL\nfault-injection tests fail in my sandbox because it runs as root, and\npass as an unprivileged user. Clippy is clean with CI's features.\n\n### 💸 Write cost\n\nNone. No index is added, and commits and opens do not change.\n\n### 🔬 Reproduce\n\n```\ncargo build --profile bench --example ledger_vector_history_workload\nexport LEDGER_COMMITS=600 LEDGER_NODES=8000\nLEDGER_MODE=recall target/release/examples/ledger_vector_history_workload\nLEDGER_SET=search LEDGER_QUERY_ITERS=1 valgrind --tool=callgrind \\\n  --toggle-collect='*run_queries*' target/release/examples/ledger_vector_history_workload\n```\n\nFull report: `docs/performance/ledger/asof-vector-search.md`. Baseline\ncommit: `8f41bdd`.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-27T20:33:23-06:00",
          "tree_id": "87c41c0e42f46b9f65336e341e25f619cb082977",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/e0cdcdfe65dff02cb02d2ae8abf9293c7c62dd0a"
        },
        "date": 1798426439506,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 287552.9443927402,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.007963452472897,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 101.06884619371165,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 94.11171637893028,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 104.22431221709671,
            "unit": "ns"
          },
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 99.80009420113556,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}