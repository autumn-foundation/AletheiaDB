{
  "lastUpdate": 1796589274663,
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
          "id": "2ee906f930475519b5df46021edef708676af854",
          "message": "Battle test: fix lost updates, three-valued WHERE, AS OF adjacency, WAL reopen data loss (#3947)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_01L4vmsbMHqXqTthqGXt4B9Y?thread=cmsg_01L4vmsbMHqXqTthqGXt4B9YBRo91xEaGEjyCy3DKwv966)_\n\n## Summary\n\nBattle testing pass. Three harnesses found the bugs below:\n\n- `tests/battle_model_based.rs`: random transaction programs (create,\npatch, replace, remove property, delete, cascade, commit, rollback,\nreopen) against a durable database and an in-memory model. It checks\nread-your-writes, current state, adjacency, every earlier committed\nstate through transaction time, and all of it again after reopen.\n- `tests/battle_cypher_differential.rs`: Cypher over random graphs\ncompared with a direct model.\n- `tests/battle_concurrency.rs`: contended read-modify-write and edge\ncreates racing cascades.\n\nEach bug has its own commit, a regression test that fails before the\nfix, and the fix.\n\n| # | Bug | Impact | Fix |\n|---|-----|--------|-----|\n| 1 | Startup replaced the temporal adjacency index with an empty one\nafter loading and replaying it | AS OF traversals returned nothing for\nedges written before a restart | `wire_temporal_indexes` rebuilds it\nfrom hot edge versions, keeping loaded entries for cold-tier versions\nonly |\n| 2 | AS OF scan stopped at the first entry whose `valid_to` was before\nthe query time, but entries are sorted by `valid_from` only | One edge\nupdate hid every older edge of the node from AS OF traversals | Shared\n`collect_valid_at` filters instead of `take_while` |\n| 3 | `with_wal_config` / `with_full_config` did not replay an existing\nWAL | Reopen started empty, reissued ids, and the next recovering open\ndropped acknowledged writes | Replay the WAL like the WAL-only open.\n`with_config` (which wrote to `./aletheiadb/wal`) is now ephemeral like\n`new()` |\n| 4 | `delete_node_cascade` re-deleted edges the same transaction had\nalready deleted | Cascading two connected nodes in one transaction\nfailed with `EdgeNotFound` | Skip edges the transaction can no longer\nread |\n| 5 | Persistence worker slept 1s before checking shutdown | Every\n`drop` of a durable database blocked up to 1s | Park with a deadline;\nunpark before join |\n| 6 | Cypher had no negative number literals | `WHERE n.x > -1` was a\nparse error | Parse `-` followed by a number literal |\n| 7 | Range comparisons ordered only Int/Int and Float/Float | `n.age >\n2.5` never matched an integer, `n.name >= 'M'` never matched | Int/float\ncompare numerically, strings lexicographically |\n| 8 | **Lost updates.** The first-committer-wins check ran only before\nthe commit clock, and used `commit_ts > snapshot` while reads use strict\n`<` | 8 threads × 150 increments ended at 422 instead of 1200; a plain\ndelete could orphan a concurrently created edge | Re-run the check under\nthe commit clock; treat `commit_ts >= snapshot` as concurrent (also in\nthe delete-orphan write-skew check) |\n| 9 | `WriteTransaction::get_node/get_edge` returned `NotFound` after a\nconcurrent update | Retry loops failed with a misleading error | Fall\nback to the snapshot version, like `ReadTransaction` |\n| 10 | **Breaking (Mark's decision):** `WHERE` was two-valued in AQL,\nsingle-pattern Cypher and SQL | `n.k <> 1`, `NOT n.k = 1`, `NOT n.k IN\n[...]` matched nodes without `k`; single- and multi-pattern Cypher\ndisagreed | openCypher three-valued logic everywhere, node and edge\nleaves. SQL `IS NULL` missed absent properties (fixed), AQL `IS NULL`\nmissed stored nulls (fixed), SQL `WHERE NOT` now parses |\n\n## Not fixed (reported)\n\n- A delete that aborts because a concurrent transaction created an edge\nto the node fails with a non-retriable `ValidationFailed`, and the\nmessage suggests a cascade even when the caller used one. A retry\nsucceeds.\n- Float equality uses an absolute `f64::EPSILON`, and int/float equality\nis not coerced in the IR evaluator.\n\n## Test plan\n\n- [x] Each regression test fails before its fix and passes after\n- [x] `battle_model_based` at `PROPTEST_CASES=1500`;\n`battle_cypher_differential` at 1000 cases; `battle_concurrency`\nrepeated\n- [x] `cargo test --release --lib --features\n\"config-toml,mcp-server,sharding-rpc,simulation,cypher,sql\"` (6,511\npassed)\n- [x] Query integration suites: `edge_property_predicates`,\n`sql_integration`, `query_null_semantics`, `query_range_comparisons`,\n`aql_provenance_where`, `cypher_provenance_where`\n- [x] `cargo +1.100.1 clippy --workspace --all-targets ... -- -D\nwarnings`, `cargo fmt --check`, wasm32 check\n- [ ] Full integration suite: CI\n\nhttps://claude.ai/code/session_01RqYuCbnWSkSwxnrob2Ey24\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-06T14:10:12-06:00",
          "tree_id": "b5ca508f2f305803cce25ec534b50d4be2533576",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/2ee906f930475519b5df46021edef708676af854"
        },
        "date": 1796589274663,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 168.50935008830254,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.800657894407014,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 226.09523605791358,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 198.15249631954794,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 236.4802329617017,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 358001.63124027697,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}