{
  "lastUpdate": 1797008963420,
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
          "id": "fc5eeb86d908df818fe83651aedb7635ac5f5941",
          "message": "🛡 Warden: run slow daemon reads off the async runtime under the query deadline (DoS, aletheia-daemon) (#4006)\n\n<!-- claude-projects-attribution: {\"github_login\":\"madmax983\"} -->\n_Requested by **Mark** · [project\nthread](https://claude.ai/code/project/chan_012twavUzhMdehf8AdP9TR5R?thread=cmsg_012twavUzhMdehf8AdP9TR5R6gh4j4eFYoNu9qJ96L6B1D)_\n\n## 🎯 Surface\n`aletheia-daemon` / the autumn-web server (`crates/aletheia-server`):\n`POST /query`, `traverse`, `list_nodes`, `get_schema`, `find_similar`,\n`hybrid_query` and the semantic reads, on HTTP and `/mcp tools/call`.\n\n## 🕵️ Threat model\nAn attacker who holds a `reader` API key can make every route of the\ndaemon stop answering, for every client (`/status` included). They send\nas many slow `POST /query` calls as the host has cores, and repeat them.\nNo operator misconfiguration is needed.\n\n## 🧪 Reproduction\n`crates/aletheia-server/tests/warden_runtime_starvation.rs` serves the\nreal router on a TCP socket from a runtime with 2 worker threads, then\nsends 2 slow AQL reads (a 10-hop chain over a 9-clique). The test commit\n(4a57cf54) fails on trunk 24aeb3c:\n\n```\nslow_reads_do_not_stall_other_requests:\n  GET /status got no answer within 3 s while 2 slow reads ran (waited 3.248471039s): None\nper_call_limits_cannot_outlast_the_server_query_timeout:\n  a reader kept a query running for 20.006251618s past the server's 500ms query timeout (200):\n  {\"error\":{\"code\":\"RESOURCE_EXHAUSTED\",\"details\":{\"dimension\":\"wall_clock_timeout\",\"limit\":20000},...}}\ntest result: FAILED. 0 passed; 2 failed; finished in 30.13s\n```\n\n## 🔎 Root cause\n- The handlers call `run_with_timeout(limits.timeout, false, async move\n{ server.dispatch_tool_json(..) })` (`vector_query_tools.rs`\n`dispatch_slow_read`, `traverse_temporal_tools.rs` `traverse`,\n`node_tools.rs` `list_nodes`, `schema_batch_tools.rs` `get_schema`). The\nasync block never yields, so `tokio::time::timeout` can't fire, and the\nwork holds a Tokio worker thread until it finishes.\n`connection_lifecycle.rs` already noted that a route-level 429 \"is not\nreproducible\".\n- `ServerState::new` built the shared `AletheiaMcpServer` with the MCP\ndefaults (30 s deadline, 300 s ceiling), not the server's\n`query_timeout`. So a caller could stretch one query to 5 minutes with\n`limits.timeout_ms`.\n\n## 🩹 Fix\n- New `resource_limits::run_blocking_with_timeout` runs the body on the\nblocking pool (`spawn_blocking`) and returns the existing 429 at\n`query_timeout`. The in-flight guard moves into the body, so the slot\nstays taken until the work ends. That keeps the 64-slot cap bounding the\nwork left running after its caller timed out. All slow-read call sites\nuse it.\n- New `ServerState::with_security(db, &cfg)` gives the shared engine\n`query_timeout` as its default deadline and per-call ceiling, plus\n`max_in_flight_queries`. The test app and the daemon both use it.\n\n## ✅ Verification and re-attacks\n- The new test passes in 3.1 s.\n- Each half is needed. I reverted only the blocking-pool half and\n`/status` still timed out (`waited 1.00759791s`). Without the engine\nhalf, the per-call test fails.\n- New unit tests in `security_resource_limits.rs` cover the wrapper: a\nsynchronous body times out, its slot is held until the body ends, and a\npanic is reported as `Internal` with the slot released.\n- `cargo test -p aletheia-server` passes in full, with and without\n`cypher`. `cargo clippy -p aletheia-server --all-targets -- -D warnings`\nis clean, and `cargo fmt` was run.\n- Variant sweep:\n- The legacy `src/http` server (the Docker image's `aletheia-server`)\nalready runs `/query` through `spawn_blocking` plus a timeout, so it\nisn't affected.\n  - stdio `aletheia-mcp` serves a single client.\n- `/mcp tools/call` replays the same handlers, so this PR fixes it too.\n- MCP `traverse`: I simulated its DFS on cliques, DAGs and layered\ngraphs. Its work grows with the edge count (it never blew up), so no\nfinding.\n- Not changed: these routes still run inline on a worker:\n`verify_chain`, `audit_export`, `lineage_*`, `get_node_history`, the\ndeferred-batch reads and all writes. Their cost scales with data size\nrather than with what the request asks for, so I've left them as a\nfollow-up.\n\n## 📡 Blast radius\nAvailability only, no data access. Ships in v0.3.0 and v0.4.0\n`aletheia-daemon`. Mark chose a public PR over a private advisory.\n\n## 📜 Compatibility\n- A per-call `limits.timeout_ms` above `query_timeout` (30 s by default)\nis now refused with the existing over-ceiling error. It used to be\naccepted up to 300 s, which was past the server's own timeout anyway.\n- A timed-out read now answers either the HTTP 429 or the query tool's\nexisting in-band `RESOURCE_EXHAUSTED`, whichever deadline fires first.\n- No on-disk or API-key change. A CHANGELOG [Unreleased] Security entry\nis added.\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-12-11T11:00:43-06:00",
          "tree_id": "724a1fe49d3db8d27c94194096479c423e6f2f17",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/fc5eeb86d908df818fe83651aedb7635ac5f5941"
        },
        "date": 1797008963420,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 107.93482094014189,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 17.161139928342063,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 125.74827319733078,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 101.41655831733877,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 127.1361629741907,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 304918.9480937103,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}