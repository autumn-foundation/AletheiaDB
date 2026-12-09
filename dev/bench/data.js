{
  "lastUpdate": 1796842066158,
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
          "id": "ec0e1a39bd125c7f24c600f63f684801dd96d18a",
          "message": "🛡 Warden: make the query deadline stop the query (DoS, MCP/HTTP query) (#3993)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5R1GvKU7zfjuKKY4YFGFSm23)_\n\n## 🎯 Surface\nThe read-class `query` tool: MCP `query` and `POST /query` on\n`aletheia-server` / `aletheia-daemon`. The engine-lane deadline from\n#3368, the in-flight slot cap, Cypher `PROFILE`, and the Cypher\nmulti-variable evaluator.\n\n## 🕵️ Threat model\nAn attacker who holds any API key (`reader` is enough), or no key when\nauth is off, can deny the `query` tool to every other caller through MCP\n`query` or HTTP `POST /query`. No operator has to do anything the docs\nwarn against.\n\nThe caller does get its timeout. But the detached worker keeps running,\nand keeps its `max_in_flight_queries` slot (64 by default), until the\nquery ends. A few such requests fill the slots, and every later timed\nquery is answered `UNAVAILABLE`.\n\n## 🧪 Reproduction\n`tests/warden_query_deadline.rs` builds a 9-node clique with\n`max_in_flight_queries: 1` and `timeout_ms: 200`. It sends one expensive\nquery, then a cheap one, and requires the cheap one to be admitted\nwithin 5 s. The RED commit (2151ab64) fails on trunk:\n\n```\ncargo test --test warden_query_deadline --features mcp-server,cypher\naql_chain_stops_at_the_query_timeout ... FAILED\ncypher_chain_stops_at_the_query_timeout ... FAILED\nprofile_cypher_stops_at_the_query_timeout ... FAILED\nmulti_pattern_cypher_stops_at_the_query_timeout ... FAILED\n  the timed-out worker still holds the only query slot 5 s after its 200 ms deadline:\n  {\"error\":{\"code\":\"UNAVAILABLE\",\"details\":{\"max_in_flight_queries\":1,\"reason\":\"in_flight_query_cap\"},...\nmulti_pattern_cypher_binding_cap_bounds_memory ... FAILED\n  peak RSS grew by 1705 MiB before the 50,000-binding cap fired\n```\n\n## 🔎 Root cause\n- `src/query/executor/iterators.rs` `ResourceGuardIterator` checks the\ndeadline only when a row leaves the plan. A `Filter` that keeps no row\nnever returns to that check, and neither does a `Sort`, `Aggregate`,\n`Distinct` or `Count` that is still reading its input. This path is in\nthe default build, for both AQL and Cypher.\n- `src/db/query.rs` `profile_cypher_query` executed and drained the plan\nwith no limits.\n- `src/cypher/multi_pattern.rs` took no limits. It also checked the\nbinding cap only after it had matched a whole pattern for one base\nbinding. The first pattern has a single base, so the whole pattern was\nbuilt before the check.\n\n## 🩹 Fix\n- `FilterIterator` checks the deadline inside its own loop. Every other\nsingle-input operator that can read without emitting now pulls its input\nthrough a `DeadlinePollIterator`, except `Project`, `ProjectProvenance`\nand `OptionalApply`. Both check on the first pull and then every 64th.\n- `PROFILE` runs under the query's limits.\n- The multi-variable evaluator gets the limits, checks the deadline as\nit walks the pattern, and checks the cap each time it adds a binding.\nIts rows then go through the result guard, so the row and memory limits\napply to them too.\n- A new `CypherError::ResourceExhausted` maps to\n`QueryError::ResourceExhausted`, so the error table is unchanged.\n\n## ✅ Verification and re-attacks\n- All 5 RED tests pass. I added unit tests for the poll, for fusing\nafter a breach and counting it once, for the deadline check inside\n`Filter`, and for the evaluator's deadline and its cap inside the first\npattern.\n- Full `cargo test --features\nconfig-toml,mcp-server,sharding-rpc,simulation,cypher`: 9,161 passed.\nThe only 2 failures are `havoc_flush_deadlock` and\n`regression_flush_corruption`, which use chmod fault injection and fail\nhere because the sandbox runs as root. `cargo test -p aletheia-server`:\n375 passed.\n- Clippy `-D warnings` passes with the CI lint feature set and with\n`cypher,sql,http-server` added. `cargo check --no-default-features` and\nfmt are clean. I could not run `--all-features` here because `ort-sys`\ncannot download ONNX Runtime in this sandbox.\n- Re-attacks: AQL, single-variable Cypher, `PROFILE` and multi-variable\nCypher are each covered by a test. The legacy `src/http` `/query` goes\nthrough `execute_query`, so it now stops at the default engine deadline.\n- Cost, measured with cachegrind on `examples/bolt_aql_workload`,\n`BOLT_QUERY_ITERS=300`: 6,027,716,036 → 6,137,251,015 Ir. That is +1.7%\nin the query phase. My first version wrapped `Filter`'s input instead\nand cost +6.0%, because every row took one more copy. I added a\n`filtered_scan` group to `benches/query_resource_limits.rs`.\n\n## 📡 Blast radius\nv0.3.0 and v0.4.0. The default Docker image is affected through AQL.\nMark chose a public fix PR over a private advisory first.\n\nVariant sweep: the `RESOURCE_LIMITED_READ_TOOLS` (`traverse`,\n`find_contradictions`, the semantic tools) also race a detached worker.\nI have not tested whether they stop at the deadline. That is the next\nWarden target.\n\n## 📜 Compatibility\n- `CypherError` gains a variant. Downstream code that matches on it\nexhaustively needs a new arm.\n- A Rust-API multi-variable `MATCH` or `PROFILE` now stops at the\ndefault 30 s engine deadline, as plain queries already did.\n- The binding cap threshold is unchanged. Response shapes and status\ncodes are unchanged.\n- Bolt PR #3988 also edits `match_env` in `multi_pattern.rs`, so expect\na small conflict there.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-09T12:36:42-06:00",
          "tree_id": "73959f79a5af55816474cc6205f4c25824d9cc03",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/ec0e1a39bd125c7f24c600f63f684801dd96d18a"
        },
        "date": 1796842066158,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 128.83127378792278,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 13.403903590296117,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 170.51959643431348,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 138.92586734678602,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 174.8414514947125,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 277036.34498039226,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}