{
  "lastUpdate": 1796756004008,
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
          "id": "a8d3feef322575e4dff6f938fa9c0428342f8211",
          "message": "🛡 Warden: refuse Cypher write plans in the read-only query tool (authz escalation, MCP/HTTP query) (#3982)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5RL4uqkRb5kcrLzSWEtnXRuV)_\n\n## 🎯 Surface\nThe read-only `query` tool: `POST /query` on `aletheia-server` and\n`aletheia-daemon`, `tools/call query` over `/mcp`, and the stdio\n`aletheia-mcp` `query` tool. All three are `read` class.\n\n## 🕵️ Threat model\nAn attacker who holds a `reader` API key can delete, overwrite or create\nnodes through `POST /query` or the MCP `query` tool, and no operator did\nanything the docs told them not to do.\n\n## 🧪 Reproduction\n`crates/aletheia-server/tests/security_read_only_query.rs` seeds a\nsentinel node, then sends this as the reader:\n\n```json\n{\"language\": \"cypher\", \"query\": \"MATCH (n:Secret) WHERE n.flag DELETE n\", \"namespace\": \"all\"}\n```\n\nIt also tries `DETACH DELETE`, `SET n.pwned = 1`, `SET n.name =\n'overwritten'` and `CREATE`. It does this over HTTP and over `/mcp`. On\ntrunk 5db0b74 (RED commit 7c178bc2):\n\n```\nreader_cannot_write_through_http_query_route:\n  reader changed the node count via `MATCH (n:Secret) WHERE n.flag DELETE n`\n  left: 0  right: 1\nreader_cannot_write_through_mcp_query_tool:\n  reader changed the node count via `MATCH (n:Secret) WHERE n.flag DELETE n`\n  left: 0  right: 1\nwrite_clause_after_property_or_label_token_is_detected:\n  read-only guard must reject `MATCH (n:Secret) WHERE n.flag DELETE n`\n```\n\n## 🔎 Root cause\n- `src/query/read_only.rs` `detect_mutating_clause` skips a keyword when\nthe last punctuation before it was `.` or `:`. That ignores labels and\nproperty keys, but the state never reset when a token ended. So after\n`n.flag` it skipped every keyword up to the next punctuation.\n- `src/mcp/server.rs` `handle_query` relied on that text scan alone.\n`plan_cypher_with_params` returns `CypherExecution::Mutation` for the\nstatement, and `execute_cypher_execution_reconciled_inner` runs it.\n\n## 🩹 Fix\n1. **Enforcing layer:** `execute_query_core` now plans the Cypher\nstatement itself. If `CypherExecution::write_clause()` (new) returns\n`Some`, the tool refuses with `read_only_violation` before anything\nruns. The decision comes from the parser, so a lexical trick cannot\nreach a write. The two string `execute_cypher*_reconciled_limited` entry\npoints, which ran any plan unchecked, are removed.\n2. **Guard precision:** the text scan now resets its `.`/`:` state at\nthe end of each token, so it skips only the label or key token itself.\nExisting false-positive tests still pass.\n3. A CHANGELOG `[Unreleased]` Security entry.\n\n## ✅ Verification and re-attacks\n- The exploit tests pass after the fix. **With only the plan check and\nthe old text scan, they still pass**, so the parser check holds the line\nby itself.\n- New unit tests: `write_clause_names_every_mutation_and_no_read` and\n`write_clause_after_property_or_label_token_is_detected`.\n- `cargo fmt --all -- --check` passes. Clippy with `-D warnings` passes\nusing CI's workspace lint feature set.\n- `cargo test --features\n\"config-toml,mcp-server,sharding-rpc,simulation,cypher\"` and `cargo test\n-p aletheia-server --features cypher` pass, except\n`havoc_flush_deadlock` and `regression_flush_corruption`. Those two\ninject I/O faults with chmod, which root ignores. The sandbox runs as\nroot, and they fail on trunk there too.\n- `cargo check --no-default-features --features mcp-server` (without\ncypher) and `--features cypher` (without mcp-server) are clean.\n- Variant sweep:\n- Legacy `src/http` `POST /query` `execute_query` is AQL only, and AQL\nhas no write syntax. The text scan only picks the access class there, so\nit was not exploitable.\n- Read-only replicas still refuse writes at the transaction layer\n(`reject_if_replica`).\n- A restricting namespace scope already refused Cypher writes, which is\nwhy the attack needs `\"all\"`.\n  - SQL is not exposed on any server surface.\n\n## 📡 Blast radius\nIntegrity and availability of all data in the database, for any holder\nof a `reader` key (CWE-863). Present in v0.3.0 and v0.4.0.\n\n## 📜 Compatibility\nNo API, format or status-code change. Statements that were meant to be\nrefused now return the documented `read_only_violation`. Reads are\nunchanged.\n\n> ⚠️ This bug ships in released versions, and this PR is public. A\nGitHub security advisory plus a 0.4.1 release would let users know to\nupgrade. The advisory text is ready in the project thread.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-08T12:37:19-06:00",
          "tree_id": "8db6f71c3114a613d253d96313f662e05e4e2018",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/a8d3feef322575e4dff6f938fa9c0428342f8211"
        },
        "date": 1796756004007,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 155.891977455129,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 16.6631547756027,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 209.37378406599544,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 161.0147595992199,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 208.34329280028123,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 353547.78577703383,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}