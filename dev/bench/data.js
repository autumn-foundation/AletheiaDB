{
  "lastUpdate": 1796763978698,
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
          "id": "5392089a0665d89572ce75bec89f7b682c96c210",
          "message": "🗃️ Ledger: AS OF property filters read history, not current state (wrong result sets 1,734→0 of 3,348) (#3983)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RLHQwRi6GUmirfq55w9TygK)_\n\n## Summary\n\nAQL and Cypher `AS OF` / `BETWEEN` queries with a property-equality\n`WHERE` (or an inline `{name: 'x'}` map) ignored the temporal clause and\nanswered from **current** properties. `FilterScanFusion` fused the\nfilter into a current-state `PropertyScan`, and `PropertyScan` has no\ntemporal lowering. On a production-shaped fixture, **1,734 of 3,348**\n`AS OF` result sets were wrong; after this change, **0**.\n\nThis is a correctness fix that Ledger found while profiling. It makes\nthese queries **slower** (10.6x instructions), because the right answer\ncosts a scan of node history. The measurement is below, so the cost is\non record and is the next optimization target.\n\n## 🎯 Workload\n\n`examples/ledger_asof_property_workload.rs`, through\n`AletheiaDB::execute_aql` (re-parse and re-plan every call, as the MCP\n`query` tool does):\n\n```text\nAS OF '<t>' MATCH (n:Person) WHERE n.name = 'N<i>' RETURN n.age\nAS OF '<t>' MATCH (n:Person) WHERE n.name = 'R<i>' RETURN n.age\nAS OF '<t>' MATCH (n:Person) WHERE n.age = <k> RETURN n.name\n```\n\nThe fixture has 3,000 nodes (2,700 `Person`, 300 `Company`) and about\n17,000 versions: every 50th node has 60 versions and the rest have 1 to\n8. Every 25th node is renamed on day 5, 30% never have a `city`, every\n97th node is deleted on day 6, and there are about 11,700 power-law\n`KNOWS` edges.\n\n## 🧭 Plan\n\nBefore (trunk `5077968`): the plan has no temporal operator.\n```text\nEXPLAIN FOR VALID_TIME AS OF '1578182400000000' MATCH (n:Person) WHERE n.name = 'N25' RETURN n.age\nPropertyScan (rows: ~100) [label=Person, key=name]            | PROFILE actual rows: 0\n```\nAfter:\n```text\nFilter [Eq { key: \"name\", value: String(\"N25\") }]             | PROFILE actual rows: 1\n  └─ TemporalNodeScan (vt=1578182400000000.0, tt=<now>) [label=Person] | actual rows: 2672\n```\nCurrent-state queries with no temporal clause keep the `PropertyScan`.\nThe new `explain_as_of_property_filter_uses_a_temporal_scan` test\nasserts both plans.\n\n## 💡 Hypothesis / mechanism\n\n`FilterScanFusion::apply` rewrote `Filter(Eq)` over `NodeScan{label}`\nwithout looking at `plan.temporal_context`. `scan_to_physical` lowers a\n`NodeScan` under `AS OF` / `BETWEEN` to `TemporalNodeScan` /\n`TemporalNodeRangeScan`, but it lowers `PropertyScan` straight to the\ncurrent-state index lookup. Once the filter was fused, the temporal\nclause had nothing left to attach to.\n\n## 🔧 Change\n\n- `TemporalContext::pins_time()` is true when any of `valid_time_as_of`,\n`transaction_time_as_of`, `valid_time_between` or\n`transaction_time_between` is set. This is the same test\n`scan_to_physical` uses before it picks a temporal scan.\n- `FilterScanFusion::apply` returns no change when `pins_time()` holds.\n\nNo index was added and no on-disk format changed.\n\n## 📊 Measurement\n\n| Counter | Before | After | Tool |\n|---|---:|---:|---|\n| Wrong `AS OF` result sets (vs oracle) | 1,734 / 3,348 | **0 / 3,348**\n| `LEDGER_MODE=verify` |\n| Plan root for `AS OF … WHERE n.k = v` | `PropertyScan` | `Filter` →\n`TemporalNodeScan` | `EXPLAIN` |\n| Rows scanned per statement | index hit | 2,672 (PROFILE) | `PROFILE` |\n| Ir in `run_queries` (150 statements) | 90,281,909 | 959,572,403\n(**10.6x**) | callgrind `--toggle-collect='*run_queries*'` |\n\nWhere the after-cost goes (inclusive Ir):\n\n| Function | Share |\n|---|---:|\n| `TemporalNodeScanIterator::next` | 85.0% |\n| `reconstruct_node_at` | 79.5% |\n| `HistoricalStorage::find_node_version_at_time` | 60.3% |\n| `HistoricalStorage::reconstruct_node_properties` | 13.2% |\n| `FilterIterator::predicate_truth` | 7.3% |\n\nThe next target is version-at-time resolution, not property\nreconstruction. `RandomState::hash_one::<&u32>` (SipHash) is 2.97% self\ncost inside it. That work is not in this PR.\n\n## ✅ Equivalence\n\n- `LEDGER_MODE=verify` compares every AQL `AS OF` result set, sorted by\nnode id, against the separate `find_nodes_by_property_at` oracle. It\nchecks valid-time days 0, 1, 2, 4, 5, 6, 30 and 61 (the day before and\nthe day of the rename and of the deletion) with 124 probes. The probes\ncover renamed names (old and new), age values that change over time,\nnodes with no `city`, deleted nodes, and the `Company` label sharing\nnames with `Person`.\n- `tests/aql_as_of_property_filter.rs` has 8 tests, all failing on trunk\n(commit 1) and all passing after (commit 2). They cover a rename before\nand after, an inline property map, the historical value in the\nprojection, an oracle match at every boundary for name/age/null `city`,\na same-named node under another label, `BETWEEN`, Cypher `FOR VALID_TIME\nAS OF`, and `EXPLAIN` for temporal and current queries.\n- Unit tests: `test_no_fusion_under_a_pinned_time` covers all 4 pinned\ndimensions, and `test_pins_time` checks that a default context or\n`include_history` alone does not count as pinned. The existing\n`test_preserves_temporal_context` (default context, still fuses) passes\nunchanged.\n- **One existing test changed:**\n`cypher::tests::test_e2e_optional_match_with_as_of_does_not_panic`\nasserted a base row for Alice at a 1970 `AS OF` coordinate, before Alice\nexisted. Its own comment said \"temporal contexts are currently inert for\nlabel scans\", and that row came from this bug. It now asserts no row.\nThe first half of the test (a future coordinate, so the left-outer null\nrow is kept) is unchanged.\n- Locally: `cargo test --lib` with the CI features (6,510 passed,\nincluding `cypher::compat`), plus 21 integration binaries that use `AS\nOF` / `BETWEEN` / `VALID_TIME` / `SYSTEM_TIME`,\n`documentation_validation` and `module_layout`. Clippy `-D warnings`\nwith the CI lint feature set and `cargo fmt --check` are clean.\n- Scoping is unchanged: namespace scope is still applied by the executor\nafter planning, and the rule does not touch it.\n\n## 💸 Write cost\n\nNone. No index or write-path change.\n\n## 🔬 Reproduce\n\n```text\ncargo build --profile bench --features cypher --example ledger_asof_property_workload\nLEDGER_MODE=verify  target/release/examples/ledger_asof_property_workload\nLEDGER_MODE=explain target/release/examples/ledger_asof_property_workload\nLEDGER_QUERY_ITERS=50 valgrind --tool=callgrind --toggle-collect='*run_queries*' \\\n    --callgrind-out-file=/tmp/ledger.cg target/release/examples/ledger_asof_property_workload\n```\n\nFull numbers: `docs/performance/ledger/asof-property-scan.md`.\n\n## Commits\n\n1. `test(query)`: harness, failing tests, baseline doc (RED)\n2. `fix(query)`: the rule change, unit tests, the one corrected test,\nafter-numbers, CHANGELOG (GREEN)\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-08T14:48:32-06:00",
          "tree_id": "23b1ff37624567e28c939ad68289a4e0ff8ff78a",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/5392089a0665d89572ce75bec89f7b682c96c210"
        },
        "date": 1796763978698,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 104.90505644751401,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.074178566283702,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 134.6418023188181,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 116.39314022351391,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 141.17978574360728,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 299480.1142493795,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}