{
  "lastUpdate": 1797106573808,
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
          "id": "b8404cb400b6be5212e73926d855831269d154c4",
          "message": "🗃️ Ledger: evaluate a BETWEEN WHERE inside the range scan (rows stored 316,920→6,977, instructions -31% @1k nodes) (#4026)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RDAoAvVpbAWtQFL9St8XCDu)_\n\n## 🎯 Workload\n\nAQL valid-time range reads, `BETWEEN '<from>' AND '<to>' MATCH (n:Label)\nWHERE ... RETURN ...`, through `AletheiaDB::execute_aql`. New harness:\n`examples/ledger_between_range_workload.rs`. It uses the Ledger\nmany-version fixture: two labels (90/10), every 50th node has 60\nversions and the rest 1 to 8, renames on day 5, 30% null `city`,\nvalid-time deletes on day 6, power-law `KNOWS` edges, all written\nthrough valid-time supersession. There are three statements: s0 is a\none-week window with `n.age = v`, s1 is the full history with `n.name =\n'R<p>'`, and s2 is a one-day window over `Company` with no `WHERE`. 50\niterations each, at 1,000, 3,000 and 6,000 nodes.\n\n`verify` mode checks each statement's `(node, version)` set against an\nindependent `get_node_at_time` oracle: 288 statements, 0 mismatches.\n\n## 📈 Profile (callgrind, `--toggle-collect='*run_queries*'`, trunk\n`05e75f2`, 1,000 nodes)\n\n| Function (inclusive) | Ir | Share |\n|---|---:|---:|\n| `TemporalNodeRangeScanIterator::new` | 298,210,512 | 66.7% |\n| `FilterIterator::next` | 121,413,476 | 27.0% |\n| `memcpy` (row moves, `realloc`) | 117,089,086 | 26.0% |\n| `realloc` | 73,377,974 | 16.3% |\n| `RawVec<QueryRow>::grow_one` (scan result `Vec`) | 59,210,673 | 13.2%\n|\n| `reconstruct_node_properties` | 37,896,556 | 8.4% |\n\nWork counter: over the run, the range scan stores **316,920** rows and\nthe `WHERE` keeps **6,977** (2.2%). At 3,000 and 6,000 nodes,\n`FilterIterator::next` is 16.9% and 18.3%. Reconstruction grows to 54%\nthere, because the scan no longer fits the 10,000-version reconstruction\ncache.\n\n## 🧭 Plan\n\n`explain()` is the same before and after. The fusion happens in the\nexecutor:\n\n```text\nProject (name)\n  └─ Filter [Eq { key: \"age\", value: Int(25) }]      <- now evaluated inside the scan below\n    └─ TemporalNodeRangeScan (valid=[...), tt=<now>) [label=Person]\n```\n\n## 💡 Hypothesis\n\n`TemporalNodeRangeScanIterator::new` builds a full `QueryRow` for every\nversion that overlaps the range and pushes it into a `Vec` that grows by\ndoubling, so each `realloc` copies every row stored so far. A separate\n`FilterIterator` then moves each row out and drops 97.8% of them. If the\nsame predicate runs on each version's `Node` before its row is stored, a\ndropped row costs no vector slot, no `realloc` copy, no move and no\nfilter stage.\n\n## 🔧 Change\n\nWhen a `Filter` sits directly over a `TemporalNodeRangeScan`,\n`QueryExecutor::build_op` now builds the pair as one iterator,\n`TemporalNodeRangeScanIterator::with_row_filter`. That iterator calls\n`FilterIterator::keeps_node_row` before it stores a row.\n`keeps_node_row` makes the same decision `FilterIterator::next` makes\nfor a node row with no traversed edge.\n\nThe fusion is skipped in two cases:\n- **`PROFILE`**: profiled plans still build both operators, so the\nper-operator row counts stay right.\n- **Provenance predicates**: a provenance leaf reads historical storage,\nand the scan already holds that read lock.\n\nThe namespace scope filter still wraps the scan's output. Both it and\nthe `WHERE` are pure row filters, so applying them in either order gives\nthe same rows in the same order. No index, no lock-order change, no\non-disk change, and the reconstruction work is the same.\n\n## 📊 Measurement (callgrind Ir in `run_queries`,\n`LEDGER_QUERY_ITERS=50`)\n\n| Nodes | Before | After | Delta |\n|---:|---:|---:|---:|\n| 1,000 | 450,349,310 | 309,248,796 | **-31.3%** |\n| 3,000 | 2,642,812,339 | 2,221,001,001 | -16.0% |\n| 6,000 | 5,901,903,413 | 4,839,256,286 | -18.0% |\n\nPer statement (`LEDGER_ONLY=k`):\n\n| Nodes | Statement | Before | After | Delta |\n|---:|---|---:|---:|---:|\n| 1,000 | s0 week, `age =` | 105,328,101 | 79,667,940 | -24.4% |\n| 1,000 | s1 full history, `name =` | 299,307,015 | 188,718,061 | -36.9%\n|\n| 1,000 | s2 no `WHERE` (not fused) | 42,959,997 | 41,769,439 | -2.8% |\n| 3,000 | s0 | 378,711,444 | 294,502,918 | **-22.2%** |\n| 3,000 | s1 | 2,021,644,377 | 1,637,852,553 | -19.0% |\n| 6,000 | s0 | 859,948,765 | 710,454,751 | -17.4% |\n| 6,000 | s1 | 4,930,123,672 | 4,035,032,841 | -18.2% |\n\n| Counter (1,000 nodes) | Before | After | Tool |\n|---|---:|---:|---|\n| Rows stored by the range scan | 316,920 | 6,977 | harness `explain`\nmode |\n| `FilterIterator::next` Ir | 121,413,476 | not called | callgrind |\n| `memcpy` Ir | 117,089,086 | 5,085,507 | callgrind |\n| `realloc` Ir | 73,377,974 | 15,427,807 | callgrind |\n| `reconstruct_node_properties` Ir | 37,896,556 | 37,902,744 | callgrind\n|\n| Full reconstructions @3k | 530,115 | 526,946 |\n`HistoricalStorage::cache_metrics` |\n\n**Impact floor.** The change clears ≥20% Ir on queries that are each ≥5%\nof the workload at 1,000 nodes (s0 -24.4%, s1 -36.9%, whole run -31.3%)\nand at 3,000 nodes (s0 -22.2%). It does **not** clear 20% at 6,000 nodes\n(-17 to -18%). Past about 1,000 nodes the scan misses the 10,000-version\nreconstruction cache, and this change does not touch that cost. The\nabsolute saving still grows with the fixture: 141M, 422M and 1,063M Ir.\nCache capacity is not configurable from `AletheiaDBConfig` (see\n`asof-scan-cache-cliff.md` and #4015), so changing it is Mark's call and\nis not in this PR.\n\n## ✅ Equivalence\n\n- **Result digest:** `LEDGER_MODE=dump` at 3,000 nodes runs 9,900\nstatements over 55 windows × 60 probes and returns 1,401,612 rows. The\ndigest (node, version, label, properties, row time and columns, sorted)\nis `efa54492e78c7dbb` before and after. The `run` row counts match at\nevery size.\n- **Edge cases:** the unit test\n`between_fused_where_matches_separate_filter_on_edge_cases` covers 10\n`WHERE` shapes across 6 windows. The shapes are `=`, `>`, `<>`, string\n`=`, `IS NULL`, `IS NOT NULL`, `=` on a missing key, `NOT` on a missing\nkey, `OR` and `AND NOT`. The windows sit at and across every valid-time\nboundary of a fixture with a rename, a property change and a valid-time\ndelete. Fused output equals the profiled (unfused) output row for row\nand in order.\n- **Random histories:** the proptest\n`fused_between_where_equals_filter_over_scan` (48 cases) uses random\nmany-version histories with renames, nulls, deletes and two labels, plus\nrandom windows and predicates.\n- **Stored-row guard:**\n`between_where_is_evaluated_inside_the_range_scan` checks that the fused\nscan stores exactly the rows returned, and fewer than the plain scan.\n- **Provenance:** `between_provenance_where_is_not_fused` checks that\nprovenance predicates and non-range-scan inputs are not fused.\n- **Unchanged layers:** `LIMIT`, `ORDER BY`, projection and the\nnamespace scope wrap the fused iterator exactly as before. MVCC, the\nlock order and the transaction-time selection are unchanged.\n- **Existing tests:** all 6,718 lib tests pass with\n`config-toml,mcp-server,sharding-rpc,simulation,cypher`, including\n`cypher::compat`. `aql_as_of_property_filter`, `regressions`,\n`module_layout` and `documentation_validation` also pass.\n- **Known bug, unchanged:** a node deleted at valid time T is hidden\nbefore T in both paths. That is #4002, and this PR leaves it as it is.\n\n## 💸 Write cost\n\nNone. Read path only, no index.\n\n## 🔬 Reproduce\n\n```text\ncargo build --profile bench --example ledger_between_range_workload\nLEDGER_MODE=verify  LEDGER_NODES=1000 target/release/examples/ledger_between_range_workload\nLEDGER_MODE=explain LEDGER_NODES=1000 target/release/examples/ledger_between_range_workload\nLEDGER_MODE=dump    LEDGER_NODES=3000 target/release/examples/ledger_between_range_workload\nLEDGER_NODES=1000 LEDGER_QUERY_ITERS=50 [LEDGER_ONLY=0|1|2] valgrind --tool=callgrind \\\n    --toggle-collect='*run_queries*' --callgrind-out-file=/tmp/lb.cg \\\n    target/release/examples/ledger_between_range_workload\n```\n\nThe baseline (harness and numbers) is commit `da03222`, and the change\nis `b52e774`. The full write-up is in\n`docs/performance/ledger/between-range-scan.md`.\n\nGate run locally: `cargo +1.100.1 clippy --workspace --all-targets` with\nthe CI feature set and `-D warnings` is clean, and `cargo fmt --all --\n--check` is clean. The `--all-features` clippy run cannot build in this\nsandbox (ort-sys download).\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-12T14:00:50-06:00",
          "tree_id": "b31dc6fc12a99c39657a3c818a96a9091982cb03",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/b8404cb400b6be5212e73926d855831269d154c4"
        },
        "date": 1797106573808,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 131.83375808707683,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 13.141150823406754,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 138.96946165018505,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 121.99947339737193,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 137.49788999914995,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 292223.3187880419,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}