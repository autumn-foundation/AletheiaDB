{
  "lastUpdate": 1797636572845,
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
          "id": "acb2cdac07709b21e204f070d18f8a042656234e",
          "message": "🗃️ Ledger: keep only the rows ORDER BY ... LIMIT returns (instructions -71% at 5k, sort-key lookups -89.5%) (#4085)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RWSr5ZvMESE8UWVTkTrEoM1)_\n\n## 🎯 Workload\n\n\"The few best rows\": `ORDER BY ... LIMIT k` through\n`AletheiaDB::execute_aql` (the MCP `query` tool's default language),\nre-parsed and re-planned per call. Harness:\n`examples/ledger_order_limit_workload.rs`, committed with the baseline\nbefore the change (4c45a57). Fixture: the skewed Ledger fixture (3\nlabels 85/10/5%, unique `email`/`name`, `city` skewed over 20 values\nwith 30% unset and explicit nulls, `status` 60% `active`, `age` an int\nover 80 values and a `Float` on every 41st node, 1 to 60 versions per\nnode, deletions, retractions, a second namespace, power-law `KNOWS`,\nequality indexes on `(Person, email)` and `(Person, city)`).\n\n| # | Statement | Rows into the sort (5k) | Rows out |\n|---|---|---:|---:|\n| q0 | `MATCH (n:Person) RETURN n.name, n.age, n.email ORDER BY n.age\nDESC, n.email ASC LIMIT 10` | 4,157 | 10 |\n| q1 | `... WHERE n.city = '<c>' ... ORDER BY n.age DESC, n.email ASC\nLIMIT 10` | ~100 | 10 |\n| q2 | `... WHERE n.status = '<s>' RETURN n.email ORDER BY n.email ASC\nSKIP 20 LIMIT 20` | 955-2,500 | 20 |\n| q3 | `... WHERE n.age > <k> RETURN n.name, n.age ORDER BY n.name ASC\nLIMIT 5` | up to 4,157 | 5 |\n\n## 📈 Profile (baseline, trunk `5a8d7fb`, 5,000 nodes, callgrind\n`--toggle-collect='*run_queries*'`)\n\n- `SortIterator::next` 96.1% inclusive; the stable sort\n(`driftsort_main`) **72.6%**: the target.\n- `SortIterator::cmp_by_key` 61.3%; `property_sort_value` 53.3% for\n3,945,662 calls; `PropertyMap::get(&str)` 52.7% (interner `DashMap::get`\n46.5%, SipHash 12.8%).\n- `memcpy` 12.3% self: 4,000-row `QueryRow` vectors moved through the\nsort's merges.\n- `ProjectIterator::next` 20.2% inclusive (projection before the sort,\nsee #4084).\n\n## 🧭 Plan\n\nUnchanged before and after (the change is inside `Sort`):\n\n```text\nLimit (count=10, offset=0) | actual rows: 10\n  └─ Sort (keys=[(Property(\"age\"), true), (Property(\"email\"), false)]) | actual rows: 10\n    └─ NodeScan (rows: ~1000) [label=Person] | actual rows: 4157\n```\n\n## 💡 Hypothesis\n\n`SortIterator::drain` collects every input row and runs a full stable\n`sort_by`, and only then does `LimitIterator` take 10. That is about\nn·log2(n) ≈ 50,000 comparisons for 4,157 rows, each resolving every sort\nkey by name on both rows (two interner probes per key). Keeping only the\n`offset + count` rows the limit can return needs about one comparison\nper row.\n\n## 🔧 Change\n\n- `ResultIterator::limit_hint(max_rows)`, a no-op by default: \"the\nconsumer pulls at most `max_rows` more rows\". `LimitIterator::new` sends\n`offset + count` to its input; a nested limit forwards `offset +\nmin(count, hint)` (so `SKIP 20 LIMIT 20`, planned as `Limit(20, 0)` over\n`Limit(MAX, 20)`, reaches the sort as 40). `DeadlinePollIterator` and\n`ProfilingIterator` forward it unchanged. Nothing else forwards it,\nwhich is always correct.\n- `SortIterator` with a hint and no provenance key: holds rows until it\nhas more than `keep`, then makes them a max-heap on (sort keys, input\nposition) and compares each later row once with the largest kept row,\nreplacing it only if the new row orders first. A tie orders after the\nkept row, as in a stable sort, so the kept rows are the stable sort's\nfirst `keep`. If the input fits in `keep`, the old stable `sort_by` runs\nunchanged. Every input row is still pulled, so input errors and the\ndeadline poll behave as before.\n- No index, no planner change, no on-disk change. No new dependency.\n\n## 📊 Measurement (callgrind, same harness and fixture, 20 iterations)\n\n| Nodes | before Ir | after Ir | delta |\n|---:|---:|---:|---:|\n| 1,000 | 434,727,261 | 178,302,412 | **-59.0%** |\n| 5,000 | 2,602,784,929 | 761,260,563 | **-70.8%** |\n| 20,000 | 11,987,344,662 | 2,904,849,397 | **-75.8%** |\n\n| 5,000 nodes | before | after | delta |\n|---|---:|---:|---:|\n| q0 | 1,753,906,863 | 401,902,114 | -77.1% |\n| q1 | 121,148,675 | 38,490,327 | -68.2% |\n| q2 | 469,388,563 | 138,316,769 | -70.5% |\n| q3 | 258,224,218 | 182,532,209 | -29.3% |\n\n| Counter (5,000 nodes) | before | after | tool |\n|---|---:|---:|---|\n| sort-key lookups (`property_sort_value` calls) | 3,945,662 | 415,698\n(-89.5%) | callgrind call counts |\n| `cmp_by_key` inclusive Ir | 1,594.8M | 166.9M | callgrind |\n| rows held by the sort (q0) | 4,157 | ≤ 11 | `peak_held`, asserted in a\nunit test |\n| full sorts on the hot query | 1 per call | 0 (heap of `keep`) | code\npath |\n\nStorage calls, WAL bytes, fsyncs and lock holds: not touched (read-only\nexecutor change). q3 gains least because its filter and\n`ProjectIterator` run on every row before the sort; after this change\n`ProjectIterator::next` is 63% of the run (#4084 proposes projecting\nafter the limit, which is a correctness fix and needs a decision).\n\n## ✅ Equivalence\n\n- Harness `verify`: 272 statements, 3,045 oracle rows, row order checked\nagainst an independent Rust oracle (filter, total-order sort, skip,\ntake): 0 mismatches before and after.\n- Harness `dump`: ordered-row digest of 26 workload and edge-case\nstatements x 40 probes x 3 namespace scopes (default, `agent_a`, all) +\nCypher: `376025d48f1c551b` at 5,000 nodes (4,160 statements, 623,828\nrows) and `1a0bedb61eee77aa` at 1,000, identical before and after.\nCovers ties with no tiebreaker (input order must survive), absent keys\nASC and DESC, `Int`/`Float` keys, 2 and 3 keys, `LIMIT 0`, `SKIP` past\nthe end, `SKIP` without `LIMIT`, `LIMIT` above the row count,\n`DISTINCT`, aggregation, a traversal, deleted, retracted and namespaced\nnodes.\n- New tests in `src/query/executor/iterators/sort_limit_tests.rs`: a\nproptest (512 cases) comparing `Limit(Sort)` and `Limit(Limit(Sort))`\nwith the unhinted full sort over `Int`, `Float`, string and absent keys,\n1 to 2 keys either direction, offsets 0 to 39, counts 0 to 39 and\nunbounded; ties keep input order; `LIMIT` above the input; `LIMIT 0`; an\ninput error after the kept rows is still returned; hint forwarding\nthrough skip, limit, deadline-poll and profiling wrappers; provenance\nkeys ignore the hint. Mutation check: removing the input-position\ntiebreak fails the proptest, the tie test and the peak test.\n- Temporal and scoping: the change is below the plan, after the scans\nand scope filters, so as-of, namespaces and RBAC see the same input\nrows; the dump covers three scopes.\n- Known limit: a key whose values mix types (#4075) has no total order;\nthe full sort and the top-N sort can order those rows differently (both\nare wrong today, and the full sort can panic).\n\n## 💸 Write cost\n\nNone: no index, no write-path code.\n\n## 🔬 Reproduce\n\n```bash\ncargo build --profile bench --features cypher --example ledger_order_limit_workload\nB=target/release/examples/ledger_order_limit_workload\nLEDGER_MODE=verify $B\nLEDGER_MODE=dump $B                 # and LEDGER_NODES=1000\nvalgrind --tool=callgrind --toggle-collect='*run_queries*' --callgrind-out-file=/tmp/ledger.cg $B\n#   LEDGER_NODES=1000|5000|20000, LEDGER_ONLY=0..3\ncargo test --lib --features cypher sort_limit\n```\n\nGate: `cargo +1.100.1 clippy --workspace --all-targets --features\n<CLIPPY_FEATURES>,aletheiadb/cypher -- -D warnings` clean; `cargo fmt\n--all`; `cargo test --no-fail-fast --features\nconfig-toml,mcp-server,sharding-rpc,simulation,cypher --lib --tests`:\n273 test binaries pass; 2 permission-based WAL fault-injection tests\n(`havoc_flush_deadlock::test_flush_deadlock_on_io_error`,\n`regression_flush_corruption`) fail because the sandbox runs as root,\nunrelated to the executor. Details and tables:\n`docs/performance/ledger/order-limit.md`. CHANGELOG `[Unreleased]` entry\nadded.\n\nAlso filed from this run: #4084 (AQL ignores an `ORDER BY` key that\n`RETURN` does not project).\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-18T17:05:43-06:00",
          "tree_id": "5002875b4ec73a57dbcbfedeb0febe0ea017cd47",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/acb2cdac07709b21e204f070d18f8a042656234e"
        },
        "date": 1797636572844,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 268540.75991670915,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 13.08461193673674,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 130.14654857242363,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 114.64161737769116,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 125.15810061498141,
            "unit": "ns"
          },
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 129.1935289028533,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}