{
  "lastUpdate": 1796062534594,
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
          "id": "fc55dadedf9febf3b26a1ff88b8705ae4d3ff495",
          "message": "feat(http): framework errors in the #3234 envelope, native per-principal rate limiting (#3920)\n\nCloses autumn-foundation/aletheiadb#3915. Design:\n[ADR-0067](docs/adr/0067-framework-errors-and-native-rate-limiting.md).\n\n## 1. Framework-answered errors now use the #3234 envelope\n\nA probe of both HTTP servers on autumn-web 0.11 showed that **every**\nerror the framework answers before a handler runs bypassed the envelope:\n\n| Case | Legacy server (before) | Daemon (before) | Now, both servers |\n|---|---|---|---|\n| 404 unknown route | problem+json | problem+json | `NOT_FOUND` |\n| 405 wrong method | empty | empty | `INVALID_ARGUMENT` (+\n`allowed_methods`) |\n| 413 body cap | text/plain | problem+json | `RESOURCE_EXHAUSTED` (+\n`limit_bytes`) |\n| 400 / 415 / 422 body rejections, bad `Host` | text/plain /\nproblem+json | problem+json | `INVALID_ARGUMENT` (the reason, e.g. the\nmissing field, is kept in `message`) |\n| 429 rate limit | — | governor, envelope | `RESOURCE_EXHAUSTED`,\nretriable (+ `retry_after_secs`) |\n| 503 deadline / load shed | problem+json | problem+json |\n`UNAVAILABLE`, retriable |\n\nHow it's built:\n- **`FrameworkErrorLayer`** sits in autumn's user-layer slot, which is\noutside the limiter, body limit, trusted-host check and handlers. It\nrewrites only error responses that are **not** `application/json`, so\nhandler envelopes and MCP JSON-RPC bodies pass through untouched.\n- It keeps the framework's headers (`Retry-After`, `X-RateLimit-*`,\n`Allow`, `X-Request-Id`) and strips `AutumnErrorInfo`, so autumn's outer\n`ProblemDetailsFilter` doesn't rebuild problem+json on top.\n- **`EnvelopeExceptionFilter`** covers what is raised outside that slot\n(the request-deadline 503).\n- There is one status table, `classify_status`. Both servers mount the\nlayer, and so does the legacy plain-axum test router, so the parity\nsuites now see production behavior. A new test asserts that\n**byte-identical** bodies come back from both servers.\n\n## 2. Native rate limiting, per principal\n\n- **Limiter:** `NativeRateLimitLayer` uses autumn's own\n`RateLimitLayer`: a token bucket, a bounded 10,000-key LRU,\n`Retry-After` and `X-RateLimit-*`.\n- **Keying:** `KeyStrategy::AuthenticatedPrincipal`. A preceding\n`RateLimitPrincipalLayer` verifies the presented API key against the\nshared `AuthStore`. A valid key gets its principal's bucket (which\nfollows it across IPs); anything else uses the peer address, so rotating\nmade-up tokens **cannot** mint fresh buckets. (`KeyStrategy::ApiToken`\nwas rejected because it keys on the unverified Bearer value.)\n- **Mounted, not `[security.rate_limit]`:** autumn builds the `/mcp`\nenvelope with its own fixed stack (no user layers, no exception\nfilters). Its config-driven limiter would key MCP clients by IP and\nanswer problem+json. The mounted layer covers every HTTP route and every\nMCP `tools/call`. autumn replays the call through the app stack with\n`Authorization`, so it is charged **once**, to the principal, and a\nthrottled call comes back as an MCP tool error carrying the envelope.\nMCP `initialize` / `tools/list` aren't limited, which is the same\ncoverage the old governor layer had; filed as\nautumn-foundation/aletheiadb#3919.\n- **Opt-in on both servers** (previously neither production server\nrate-limited):\n- env: `ALETHEIADB_RATE_LIMIT_RPS` / `_BURST`; a bad value **refuses\nstartup**;\n- code: `RateLimitConfig::new` (its `Default` is now disabled),\n`SecurityConfig::with_rate_limit`, `DaemonConfig::with_rate_limit`;\n- a zero rate or burst is refused instead of silently meaning\n\"unlimited\".\n- **Removed:** the daemon's `tower-governor` layer, its GC task, and the\n`tower_governor` / `governor` dependencies.\n- The duplicated credential parser is deduplicated into\n`aletheiadb::http::extract_credential_headers`.\n\n## Breaking\n\n- Framework error bodies changed shape; the status codes are unchanged.\n- `RateLimitConfig::default()` is disabled.\n- In the daemon crate, the governor API is removed and\n`SecurableApp::with_body_limit` is now `with_framework_config`.\n\nAll three are listed in the CHANGELOG.\n\n## Testing\n\n- **Unit:** the status table, the rewrite rules (problem+json / text /\nempty, headers kept, 5xx sanitized, JSON left alone), env parsing, the\nprincipal layer (valid, `x-api-key`, made-up, revoked).\n- **`crates/aletheia-server/tests/framework_error_envelope.rs`:** every\ncase above, the deadline 503 through the filter (**red without the\nfilter**), MCP JSON-RPC untouched, cross-server byte parity (this caught\na 404 wording difference, now fixed).\n- **`crates/aletheia-server/tests/security_rate_limit.rs`:** off by\ndefault; the envelope plus headers; per-IP; per-principal across IPs;\nmade-up tokens; MCP `tools/call` sharing the principal's bucket.\n- **Over the wire against `run_server`:**\n`tests/http_framework_error_envelope.rs` and\n`tests/http_run_server_rate_limit.rs`. The latter is **red without the\nprincipal layer**: a second key gets 0 requests instead of its burst.\n- **Locally:** the full `aletheia-server` suite, every root HTTP suite\n(with `otel`), clippy `-D warnings` (root: CI features +\n`http-server,otel,audit-export`; both workspace crates), `cargo fmt\n--check`, and rustdoc (no new warnings).\n\n---\n_Generated by [Claude Code](https://claude.ai/code)_\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-11-30T11:55:51-06:00",
          "tree_id": "ddfb0560ed5aaa0381aae2726e77a0be6e6b62dc",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/fc55dadedf9febf3b26a1ff88b8705ae4d3ff495"
        },
        "date": 1796062534594,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 150.54040881119028,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 25.692201674956376,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 212.84905976393165,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 172.01816576674898,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 209.93963359907957,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 484079.9576113081,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}