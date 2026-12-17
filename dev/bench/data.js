{
  "lastUpdate": 1797526270115,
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
          "id": "5a8d7fb676aa33fc1dbd8cf9234ff8406b3869a0",
          "message": "⚡ Bolt: reuse neighbour buffers across a lineage closure walk (query instructions -28.2%, allocs -30.1%) (#4073)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RFjHW8JPs8xvDv5NsdD1qcQ)_\n\n## 🎯 Workload\n\n`examples/bolt_lineage_workload.rs` (existing harness, defaults): a\n10,000-fact citation DAG (5 waves × 2,000, each fact derived from one\nfact of the previous wave) built through `create_node_with_lineage`,\nthen the two access patterns the lineage guide describes: 10 + 10\n**blast-radius** `downstream_lineage` calls (from the root, which spans\nthe whole graph, and from a mid-graph fact) and 2,000 one-hop **citation\nlookups** via `upstream_lineage`. These are the engines behind the MCP\n`lineage_downstream` / `lineage_upstream` tools. The first commit moves\nthe query loops into an out-of-line `query_phase()` so\n`--toggle-collect='*query_phase*'` counts them alone, and records the\nbaseline.\n\n## 📈 Profile (trunk `f639046`, callgrind + DHAT)\n\n- Whole run 395.4M Ir; graph build ~60%, **query phase 76.4M (19.3%)**.\n- Inside the query phase: `LineageStore::closure` 64.3M, of which\n`neighbours_downstream` **32.8M (43% of the query phase)**, called\n100,040 times. malloc/free family ~35% of query-phase Ir.\n- DHAT: 538,846 blocks for the run; **`neighbours_downstream` alone\n160,060 (29.7% of every allocation in the program, 91.5% of the query\nphase's 174,900)**.\n\n## 💡 Hypothesis\n\nFor each visited fact, `neighbours_downstream` cloned the fact's\nderived-version list out of the `downstream` DashMap and then built a\nfresh `Vec<LineageRef>` of neighbours: two heap allocations per fact\nwith children, so a blast-radius walk allocates in proportion to the\nfacts it visits. Reusing one set of scratch buffers for the whole walk\nremoves both, leaving only buffer-doubling growth.\n\n## 🔧 Change\n\n- `closure()` keeps one private `NeighbourBuffers { neighbours, derived\n}` for the whole walk; a new `neighbours()` refills it per node (also\nused by `frontier_has_unvisited_neighbour`).\n- `neighbours_downstream` copies the derived list into `buffers.derived`\n(no allocation once warm) and drops the `downstream` guard before any\n`upstream` lookup, exactly as before, so no guard is held on both maps\nat once. `neighbours_upstream` `extend_from_slice`s into the buffer.\n- Neighbour order, the `as_of` filter, depth/limit/`has_more` rules:\nunchanged. No `unsafe`, no new dependency, no public API change, no\nlock-order change.\n- `tests/lineage_closure_alloc.rs`: a thread-local counting allocator\nasserts a downstream closure over 1,640 facts makes < 64 allocations.\n**RED on trunk (119), GREEN after (43).**\n- CHANGELOG `[Unreleased]` → Changed entry.\n\n## 📊 Measurement (same machine, same session)\n\n| Counter (tool) | Before | After | Δ |\n|---|---:|---:|---:|\n| query_phase Ir, median of 3 (callgrind) | 76,500,325 | 54,962,517 |\n**−28.2%** |\n| whole-program Ir (callgrind) | 395,429,965 | 373,743,704 | −5.5% |\n| whole-program alloc blocks (DHAT) | 538,846 | 376,916 | **−30.1%** |\n| query_phase alloc blocks (DHAT) | 174,900 | 12,970 | −92.6% |\n| whole-program bytes allocated (DHAT) | 84,358,172 | 82,396,992 | −2.3%\n|\n| closure over 1,640 facts, allocs (test) | 119 | 43 | −63.9% |\n\nRun-to-run spread of query_phase Ir was ≤0.75% on both sides. Output\n`sink=102020` identical before and after. Clears both the instruction\nfloor (−28.2% on a phase that is 19% of the workload) and the allocation\nfloor (−30.1% blocks).\n\n## 🔬 Reproduce\n\n```bash\ngit checkout 661da7e   # baseline commit; then the PR head for \"after\"\ncargo build --profile bench --example bolt_lineage_workload\nvalgrind --tool=callgrind --toggle-collect='*query_phase*' \\\n  --callgrind-out-file=/tmp/cg.out target/release/examples/bolt_lineage_workload\nvalgrind --tool=dhat --dhat-out-file=/tmp/dhat.out target/release/examples/bolt_lineage_workload\ncargo test --test lineage_closure_alloc\n```\n\n## ✅ Gates\n\n- `cargo fmt --all -- --check` clean.\n- `cargo +1.100.1 clippy --workspace --all-targets --features <CI\nCLIPPY_FEATURES>,aletheiadb/cypher -- -D warnings` clean.\n- `cargo test --no-fail-fast --features\nconfig-toml,mcp-server,sharding-rpc,simulation,cypher --lib --tests`:\n8,914 passed, 2 failed. The 2 are the root-only I/O fault-injection\ntests (`havoc_flush_deadlock::test_flush_deadlock_on_io_error`,\n`regression_flush_corruption::test_metadata_corruption_on_error`), which\nfail in this sandbox because it runs as root, on trunk too; they pass in\nCI.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-17T10:29:42-06:00",
          "tree_id": "c3057e41997eec374d34741cbfde8373aecb6950",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/5a8d7fb676aa33fc1dbd8cf9234ff8406b3869a0"
        },
        "date": 1797526270114,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 154.77869044285498,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.345880099284074,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 154.2842089619272,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 139.51598211235705,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 159.53408984207192,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 339228.1522053224,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}