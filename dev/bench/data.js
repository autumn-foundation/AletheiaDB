{
  "lastUpdate": 1798091689424,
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
          "id": "faacae6d85895657638d272be783d2594d46296e",
          "message": "⚡ Bolt: test the first node's WHERE before cloning it (instructions -20.1%, allocs -64.1% on a string filter) (#4115)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RLhhk97NH56GBi4zbcbAKH1)_\n\nA multi-variable Cypher `MATCH` cloned every node it scanned, then\nchecked the `WHERE` on the clone and threw most of them away. It now\nchecks the stored node and clones only the ones that pass. Rows and\ntheir order are unchanged.\n\n## 🎯 Workload\n\n`examples/bolt_cypher_workload.rs`: 2,000 `Person` nodes, 12,000 `KNOWS`\nedges, 400 statements of `MATCH (n:Person)-[:KNOWS]->(f:Person) WHERE\n<filter> RETURN f.name, f.age ORDER BY f.age DESC LIMIT 10` through\n`db.execute_cypher`. The new `BOLT_FILTER` picks the filter: `age`\n(default, `n.age = <int>`) or `name` (`n.name = '<string>'`).\n\n## 📈 Profile (callgrind, inclusive, before)\n\n| Cost | `age` | `name` |\n|---|---|---|\n| `execute_cypher`, share of the program | 66.2% | 64.3% |\n| `MultiEval::match_env` (**target**) | 56.2% | 61.8% |\n| of which `eval_predicate` on scanned nodes | 27.5% | 43.9% |\n| of which `cypher_value_to_property` (literal rebuilt per node) | 2.4%\n| 8.1% |\n\nThe rest of the program is the setup phase that builds the graph.\n\n## 💡 Hypothesis\n\nEach statement tests 2,000 nodes and at most 1.25% pass. Every node was\ncloned into the candidate list, moved into a probe binding, tested, and\ndropped, and its literal was converted again (one `Arc<str>` heap block\nper node for a string). Testing the node by reference and converting\neach literal once removes that work.\n\n## 🔧 Change\n\n- The scan and the index probe test the pushed conjuncts on the borrowed\nnode (`NodeScope`) and clone only the survivors. `retain_passing` is\ngone.\n- `ResolvedLiterals` converts the literals and parameters of the pattern\nand the `WHERE` once per statement, at most 8; the rest convert as\nbefore.\n- Pushed conjuncts are infallible by construction (`plan_where`), so the\nearlier check cannot change which error is returned. No lock order,\npublic API or `unsafe` change. The scan already held a shard read guard\nwhile it checked labels and inline properties; it now also evaluates the\nconjuncts under it.\n\n## 📊 Measurement\n\nSame machine, same session, `BOLT_QUERY_ITERS=400`.\n\n| Counter | Filter | Before | After | Delta |\n|---|---|---|---|---|\n| Total instructions | `age` | 1,257,331,926 | 1,163,829,011 | **-7.4%**\n|\n| `execute_cypher` instructions | `age` | 832,278,278 | 747,540,774 |\n**-10.2%** |\n| DHAT bytes | `age` | 315,533,291 | 138,095,683 | **-56.2%** |\n| DHAT blocks | `age` | 796,141 | 793,451 | -0.3% |\n| Total instructions | `name` | 1,161,516,142 | 928,493,826 | **-20.1%**\n|\n| `execute_cypher` instructions | `name` | 746,311,918 | 514,001,264 |\n**-31.1%** |\n| DHAT bytes | `name` | 283,359,681 | 84,078,557 | **-70.3%** |\n| DHAT blocks | `name` | 1,253,352 | 450,153 | **-64.1%** |\n\nProgram totals include a background WAL flusher and move by about 1%\nbetween runs; the `execute_cypher` numbers do not.\n\n## 🔬 Reproduce\n\n```bash\ncargo build --profile bench --features cypher --example bolt_cypher_workload\nBOLT_QUERY_ITERS=400 BOLT_FILTER=name valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \\\n    target/release/examples/bolt_cypher_workload\ncallgrind_annotate --inclusive=yes /tmp/cg.out | grep execute_cypher\nBOLT_QUERY_ITERS=400 BOLT_FILTER=name valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \\\n    target/release/examples/bolt_cypher_workload\n```\n\nDrop `BOLT_FILTER=name` for the `age` rows. The first commit is the\nbaseline.\n\n## Tests\n\n- `unindexed_cypher_string_filter_does_not_allocate_per_node`\n(`tests/property_index_alloc.rs`) fails on the baseline commit: 231\nallocations over 100 nodes, 633 over 500.\n- The pushdown differential proptest (pushed `WHERE` against the\npost-filter) now also generates string `=` and `IN`.\n- New unit tests cover literal lookup, `IN` lists longer than the table,\nand that the scan and the index probe return only passing nodes.\n- Clippy (CI feature set plus `cypher`, toolchain 1.100.1) and fmt pass.\nThe full `cargo test` run with the CI feature set had three failures.\nOne was this PR's own guard, whose second query was written wrong; the\nlast commit fixes it and that binary passes. The other two\n(`test_flush_deadlock_on_io_error`, `test_metadata_corruption_on_error`)\ninject I/O faults that do not take effect when the suite runs as root,\nas it does in this sandbox.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-23T23:24:43-06:00",
          "tree_id": "83d35ba5523f668ae0952d122f566845a6f4660c",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/faacae6d85895657638d272be783d2594d46296e"
        },
        "date": 1798091689423,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 336580.49661646044,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.591846884756418,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 164.26617432155584,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 141.89157995572748,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 165.0145617789739,
            "unit": "ns"
          },
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 162.74583161967809,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}