{
  "lastUpdate": 1796834059433,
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
          "id": "0a66aae43989145aa0a9299154dd2de046682eb9",
          "message": "⚡ Bolt: sort Cypher first-node candidates after WHERE pruning (instructions -12.2%) (#3988)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RTtSKPzGXhFLm7DzgdxEwVy)_\n\n## 🎯 Workload\n\n`examples/bolt_cypher_workload.rs`: the `execute_cypher` string-in path,\nas the MCP `query` tool uses it. 2,000 `Person` nodes, 12,000 `KNOWS`\nedges, then 400 queries of\n`MATCH (n:Person)-[:KNOWS]->(f:Person) WHERE n.age = {age} RETURN\nf.name, f.age ORDER BY f.age DESC LIMIT 10`.\nThis statement runs through `cypher::multi_pattern::evaluate`. It was\nlast profiled before #3881 changed that evaluator.\n\n## 📈 Profile (callgrind, baseline `1cff88a`, inclusive Ir of the whole\nrun)\n\n| Function | Share of Ir |\n|---|---:|\n| `execute_cypher` | 78.7% |\n| `MultiEval::match_env` | 59.1% |\n| `MultiEval::retain_passing` (pushed `WHERE`) | 31.3% |\n| `MultiEval::scan_node_candidates` | 20.2% |\n| **`sort_unstable_by_key::<Node>` in `scan_node_candidates`** (target)\n| **11.4%** (14.2% of the query phase) |\n| `PropertyMap::get` | 14.2% |\n| Interner `DashMap<Arc<str>, InternedString>` lookup | 11.9% |\n| `MultiEval::project` | 7.8% |\n| `MultiEval::order_rows` | 7.3% |\n\nTop self cost: `memcpy` 6.1%, `_int_malloc` 4.6%, `eval_value` 4.4%,\nquicksort over `Node` 3.8% (plus 1.7% + 1.7% + 1.5% in the other sort\nframes), `_int_free` 3.5%, SipHash `write` 3.5%.\n\n## 💡 Hypothesis\n\n`scan_node_candidates` sorted every label match (all 2,000 `Person`\nnodes, each a full `Node` value) by id on every query. Then\n`retain_passing` kept only the nodes that pass the pushed `n.age = X`\nconjunct, about 25 of them. Pruning keeps the order, so sorting after\nthe prune gives the same list while the sort moves 25 nodes, not 2,000.\n\nThe error behavior also stays the same: `plan_where` pushes a conjunct\nonly if `predicate_is_infallible` accepts it, so `retain_passing` cannot\nreturn an error, and its scan order cannot change which error a query\nreturns.\n\n## 🔧 Change\n\n- `scan_node_candidates` (`src/cypher/multi_pattern.rs`) no longer\nsorts. `match_env` sorts the first-node memo by id after\n`retain_passing`. `scan_node_candidates` has only this one caller.\n- New test `pruned_first_node_memo_keeps_ascending_id_order` in\n`src/cypher/where_pushdown_tests.rs`: 96 nodes over several shards, a\npushed first-node `WHERE`, and a check that rows come in ascending\nfirst-node id order. It fails if the post-prune sort is removed. The\nexisting `pushdown_matches_post_filter` proptest does **not** catch\nthat, because its graphs are small.\n- No existing test changed. No public API change, no lock-order change,\nno `unsafe`, no new dependency.\n- `CHANGELOG.md` [Unreleased] entry under Changed.\n\n## 📊 Measurement (same machine, same session, `BOLT_QUERY_ITERS=400`)\n\ncallgrind `Ir`:\n\n| | Baseline (`c5f2608`) | After | Delta |\n|---|---:|---:|---:|\n| Total Ir | 2,208,273,826 | 1,939,381,762 | **-12.18%** |\n| Setup only (`BOLT_QUERY_ITERS=0`) | 430,250,482 | 430,351,930 | +0.02%\n|\n| Query phase (total minus setup) | 1,778,023,344 | 1,509,029,832 |\n**-15.13%** |\n| `scan_node_candidates` inclusive | 446.4M | 177.9M | -60.1% |\n\nDHAT (valgrind): 1,108,647 → 1,108,645 blocks, 414,396,159 → 414,416,003\nbytes. This is not an allocation change, and the PR claims none.\n\nOutput is the same (`sink=4000`).\n\n## 🔬 Reproduce\n\n```text\ncargo build --profile bench --features cypher --example bolt_cypher_workload\nBOLT_QUERY_ITERS=400 valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \\\n    target/release/examples/bolt_cypher_workload\nBOLT_QUERY_ITERS=0 valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.setup \\\n    target/release/examples/bolt_cypher_workload\ncallgrind_annotate --inclusive=yes /tmp/cg.out | grep -E \"scan_node_candidates|sort_unstable\"\n```\n\nRun it at `c5f2608` (baseline commit; numbers are in the example header)\nand at this PR's head.\n\n## Gates\n\n- `cargo fmt --all -- --check`: clean.\n- `cargo +1.100.1 clippy --workspace --all-targets --features\n\"aletheiadb/config-toml,aletheiadb/mcp-server,aletheiadb/sharding-rpc,aletheiadb/simulation,aletheiadb/cypher\"\n-- -D warnings`: clean. `--all-features` cannot build in this sandbox\n(`ort-sys` cannot download ONNX Runtime).\n- `cargo test --no-fail-fast --features\n\"config-toml,mcp-server,sharding-rpc,simulation,cypher\"`: 9,150 passed\nacross 268 test binaries. Two fail in this sandbox only and are\nunrelated:\n`regression_flush_corruption::test_metadata_corruption_on_error` and\n`havoc_flush_deadlock::test_flush_deadlock_on_io_error` inject I/O\nerrors with file permissions, which do not apply as root.\n\n## Next target (not in this PR)\n\nAfter this change, `retain_passing` is 35.6% of Ir. Inside it,\n`PropertyMap::get(&str)` goes through the global interner on every node\n(`DashMap<Arc<str>, InternedString>` lookup, 13.5% of Ir). Resolving the\n`WHERE` keys once per query, as #3976 did for AQL's `FilterIterator`, is\nthe next candidate.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-09T10:24:16-06:00",
          "tree_id": "573d9f0d72162c778eebe88cc917963247bcfb1d",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/0a66aae43989145aa0a9299154dd2de046682eb9"
        },
        "date": 1796834059432,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 105.05147304438536,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.674643141384085,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 142.47418793481273,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 118.07550274637299,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 138.3833295366129,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 302191.04290625086,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}