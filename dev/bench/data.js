{
  "lastUpdate": 1797703245331,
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
          "id": "29d8ade943074a09330e3275d10175d497f81d85",
          "message": "⚡ Bolt: walk one copy of the response down the token-budget ladder (instructions -28.2%, allocs -41.4%) (#4087)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RLxJPMjvK6xZnnyC4Qx2EnK)_\n\n## 🎯 Workload\n\n`examples/bolt_budget_truncation_workload.rs` (already on trunk,\nunchanged): `list_nodes` over 3,000 nodes through\n`AletheiaMcpServer::dispatch_tool_json` with `max_response_tokens: 400`,\n30 iterations. That is the token-budget shaper (Issue #3353) walking the\nwhole ladder down to `counts_and_handles`, the case for an LLM agent\nthat says \"list these, but spend at most N tokens\".\n\n## 📈 Profile (callgrind, baseline at acb2cda, total 13,587,960,405 Ir)\n\n| Inclusive cost | Share |\n|---|---|\n| `Value` drop glue | 28.3% |\n| `BTreeMap` clone (the `value.clone()` per rung in `shape_response`) |\n24.2% |\n| `build_candidate` (120 calls = 4 rungs × 30) | 30.4% |\n| `run_list_nodes` (the handler itself) | 20.4% |\n| `from_str` of the handler's text back into a `Value` | 9.4% |\n\nThe target, the per-rung clone/drop and the duplicate summarize, is\nabout half of the program.\n\n## 💡 Hypothesis\n\n`shape_response` built each rung from a fresh deep clone of the\nresponse, so a request that reaches rung 4 deep-cloned and dropped the\n3,000-entity page four times, and ran `summarize_entities` twice (rung\n3, then again inside rung 4). The rungs are cumulative, so one copy can\nbe degraded in place.\n\n## 🔧 Change\n\n- Rung 1 attaches the `budget` block, measures, and takes it off again\n(restoring any `budget` key the handler had) if it doesn't fit. No\nclone.\n- Rung 2 elides in place.\n- Rung 3 summarizes the elided value in place. That equals summarizing\nthe original: elision only rewrites values under unprotected keys of an\nentity's `properties`, and summarizing drops exactly those values and\nreads nothing else elision changed (the reasoning is written above the\ncode).\n- Rung 4 truncates a clone of the summaries. The too-small path\nre-truncates that clone at other caps instead of re-summarizing the\noriginal up to nine more times.\n- `build_candidate` is only used by tests now, so it moves to\n`budget/unit_tests.rs`.\n\nSpec first: commit 1 adds\n`shape_response_matches_the_rebuild_every_rung_reference`, a\ndifferential proptest that compares `shape_response` with the ladder as\nfirst specified (rebuild every rung from scratch). It covers random\nentity pages, nested entities in property values, history wrappers,\nstray `budget` keys, ranked and paged tools, priority keys and caps from\n64 B to 60 KB. It passes before and after unchanged (20,000 cases\nlocally). I mutation-checked it: dropping rung 4's summaries section, or\ntreating an unranked tool as ranked, fails it at once.\n\n## 📊 Measurement (same machine, same session)\n\n| Counter | Before | After | Delta |\n|---|---|---|---|\n| callgrind Ir (program total) | 13,587,960,405 | 9,750,010,328 |\n**-28.2%** |\n| DHAT blocks | 17,401,022 | 10,200,392 | **-41.4%** |\n| DHAT bytes | 2,295,919,218 | 1,546,290,048 | **-32.7%** |\n\nThe response bytes are the same (workload sink 46200 in both runs), and\nevery existing `mcp::budget` test passes unchanged.\n\nWhat's left after this change: `run_list_nodes` 28%,\n`summarize_entities` 25% (that's the rung's output), the rung-4\nsummaries clone 6.7%, and the handler text → `Value` re-parse 13%.\nRemoving that re-parse means handlers hand back a `Value`, which is an\nAPI change, so it's out of scope here.\n\n## 🔬 Reproduce\n\n```text\ngit checkout <commit 1>   # baseline\ncargo build --profile bench --example bolt_budget_truncation_workload --features mcp-server\nvalgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out target/release/examples/bolt_budget_truncation_workload\nvalgrind --tool=dhat --dhat-out-file=/tmp/dhat.out target/release/examples/bolt_budget_truncation_workload\ngit checkout <commit 2>   # repeat\n```\n\n## Gate\n\n- `cargo fmt --all`\n- `cargo +1.100.1 clippy --workspace --all-targets --features\n<CLIPPY_FEATURES>,aletheiadb/cypher -- -D warnings`: clean.\n- `cargo test --no-fail-fast --features\nconfig-toml,mcp-server,sharding-rpc,simulation,cypher --lib --tests`:\n277 binaries pass. Two fail: `test_flush_deadlock_on_io_error` and\n`test_metadata_corruption_on_error`. Those are the I/O fault-injection\ntests that always fail when run as root in this sandbox, and they are\nunrelated to this change.\n- No `unsafe`, no new dependency, no lock-order change.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-19T11:26:32-06:00",
          "tree_id": "91e46d0125f2cbfecff014fa3d62079af74d4ce1",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/29d8ade943074a09330e3275d10175d497f81d85"
        },
        "date": 1797703245331,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 276259.3880067206,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.071997585950633,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 104.91045831921264,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 95.35644285752804,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 102.50213808600034,
            "unit": "ns"
          },
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 104.09068452030891,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}