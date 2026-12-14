{
  "lastUpdate": 1797273861704,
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
          "id": "0d7fc117611c7bd354d0e5a6c73c285335bf547e",
          "message": "⚡ Bolt: project Cypher rows after ORDER BY/LIMIT (execute_cypher instructions -22.3%, allocs -15.6%) (#4039)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RGJxAE5hKQdVScxkaNr7YAK)_\n\n## 🎯 Workload\n\n`examples/bolt_cypher_workload.rs` (existing harness): 2,000 `Person`\nnodes, 12,000 `KNOWS` edges, then 400 calls of\n`MATCH (n:Person)-[:KNOWS]->(f:Person) WHERE n.age = <k> RETURN f.name,\nf.age ORDER BY f.age DESC LIMIT 10`\nthrough the public `AletheiaDB::execute_cypher` string-in path (the MCP\n`query` tool shape). Each statement matches ~150 rows and returns 10.\n\n## 📈 Profile (callgrind, trunk `fa9e3d7`)\n\n| inclusive | Ir | share of `execute_cypher` |\n|---|---:|---:|\n| `execute_cypher` | 1,145,999,705 | 100% |\n| `MultiEval::match_env` | 753,510,884 | 65.8% |\n| **`MultiEval::project`** (60,000 calls) | **145,924,345** | **12.7%**\n|\n| `MultiEval::order_rows` | 145,843,427 | 12.7% |\n| `drop_glue::<QueryRow>` | 33,523,378 | 2.9% |\n\n`project` ran 60,000 times for 4,000 returned rows. Each call formats\nthe `f.name` / `f.age` column names (`format!`, 82M Ir) and clones the\nvalues. `order_rows` then sorted the large `(Binding, QueryRow)` pairs,\nand `LIMIT 10` dropped 140 of every 150 rows.\n\n## 💡 Hypothesis\n\n`ORDER BY` keys are evaluated against the binding, never the projected\nrow (`order_rows` calls `eval_value(&item.expr, &binding)`). So sort,\nskip and limit the **bindings** first and project only the rows that are\nreturned. That removes 140 of 150 projections per statement, removes the\ndropped `QueryRow`s, and makes each sorted element smaller.\n\n## 🔧 Change\n\n`src/cypher/multi_pattern.rs`:\n- `evaluate_limited` takes a late-projection path when the statement is\nnot `DISTINCT` and `return_is_infallible` holds. `return_is_infallible`\nis a data-independent check next to the existing `value_is_infallible`:\n`*`, declared entity variables, and infallible values only. That gate\nkeeps errors exactly as before: projecting fewer rows cannot hide a\nprojection error (a failing `RETURN` under `LIMIT 0` or a large `SKIP`\nstill fails). `DISTINCT` keeps the project-first path because it needs\nevery projected row.\n- `order_rows` is generic over the row type, with a `binding_of`\naccessor, so both paths share one comparator and the same stable sort.\n\nNo public API, lock, or on-disk change. No new crate, no `unsafe`.\n\nTests (`src/cypher/multi_pattern/tests.rs`):\n- `late_projection_matches_project_first`: a differential proptest.\nRandom graphs with tie-heavy and missing `k`, 5 `ORDER BY` shapes\n(ASC/DESC, multi-key, none), random `SKIP`/`LIMIT`. It compares against\nthe project-first path: `DISTINCT` over rows that are unique, so nothing\nis removed. It passes at `PROPTEST_CASES=1000`.\n- `a_failing_return_still_fails_under_limit_and_skip`: a regression\nguard. I checked that it **fails** when the infallibility gate is\nremoved.\n- `return_infallible_check_accepts_safe_shapes_only`.\n\n## 📊 Measurement (same harness, same machine, same session)\n\n`BOLT_QUERY_ITERS=400`\n\n| counter (tool) | before `bec89d6` | after `e4c3f54` | delta |\n|---|---:|---:|---:|\n| total Ir (callgrind) | 1,582,547,656 | 1,324,371,323 | **-16.3%** |\n| `execute_cypher` inclusive Ir | 1,145,999,705 | 890,219,824 |\n**-22.3%** |\n| `order_rows` inclusive Ir | 145,843,427 | 80,021,905 | -45.1% |\n| bytes allocated (DHAT) | 410,422,423 | 337,761,047 | **-17.7%** |\n| heap blocks (DHAT) | 1,068,242 | 901,449 | **-15.6%** |\n\nSetup alone (`BOLT_QUERY_ITERS=0`) is 404,145,633 Ir. A second after-run\ngave 1,313,489,225 total. The run-to-run spread is about 11M Ir, from\nthe WAL background thread, so `execute_cypher` inclusive is the clean\ncounter. `sink=4000` both before and after (same row count).\n\n## 🔬 Reproduce\n\n```bash\ncargo build --profile bench --features cypher --example bolt_cypher_workload\nBOLT_QUERY_ITERS=400 valgrind --tool=callgrind --callgrind-out-file=/tmp/cy.out target/release/examples/bolt_cypher_workload\ncallgrind_annotate --inclusive=yes /tmp/cy.out | grep -E 'AletheiaDB>::execute_cypher$|MultiEval>::(project|order_rows)'\nBOLT_QUERY_ITERS=400 valgrind --tool=dhat --dhat-out-file=/tmp/dh.out target/release/examples/bolt_cypher_workload\n```\nCheck out `bec89d6` for the baseline.\n\n## Gates run locally\n\n- `cargo +1.100.1 fmt --all -- --check` ✅\n- `cargo +1.100.1 clippy --workspace --all-targets --features\n<CLIPPY_FEATURES>,aletheiadb/cypher -- -D warnings` ✅\n- `cargo test --lib --features\nconfig-toml,mcp-server,sharding-rpc,simulation,cypher`: 6,765 passed ✅\n- The `tests/*cypher*` integration files (`battle_cypher_differential`,\n`cypher_plan_paths`, `cypher_provenance_*`, `cypher_negative_literals`)\n✅\n- `CHANGELOG.md` [Unreleased] → Changed entry added.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-14T12:31:41-06:00",
          "tree_id": "a4f94278db24d5b8c4eb4a45bb8100ade83e3b55",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/0d7fc117611c7bd354d0e5a6c73c285335bf547e"
        },
        "date": 1797273861703,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 122.48510226422223,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 19.581511052174452,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 130.56040652512496,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 121.7404653210851,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 133.83297577156216,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 335876.995492617,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}