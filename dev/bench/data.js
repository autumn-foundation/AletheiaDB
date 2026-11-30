{
  "lastUpdate": 1796006320647,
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
          "id": "df498c3858340b44b3ef2a346a5fb69faa3a5fa0",
          "message": "feat(http): upgrade the legacy server to autumn-web 0.11 and adopt its features (#3917)\n\n## Summary\n\nThe root crate's `http-server` feature moves from autumn-web **0.4 →\n0.11.0**. The `aletheia-server` daemon and the spike were already on\n0.11 (#3891), so the workspace now links **a single autumn-web**. That\nlets both servers share framework code.\n\nThe bump itself needed one signature change. Reading the 0.5–0.11\nchangelog against the source turned up several **silent behavior\nchanges** that affect both servers even though they compile. This PR\nfixes them and adopts the 0.11 features that help us. See\n[ADR-0066](docs/adr/0066-autumn-web-0-11-on-both-http-servers.md).\n\n### Silent regressions fixed\n\n| Change in autumn | Effect on us | Fix |\n|---|---|---|\n| Since 0.5, autumn mounts its own `DefaultBodyLimit` (32 MiB)\n**inside** user layers | `run_server`'s `.layer(DefaultBodyLimit)` did\nnothing. `tests/http_run_server_body_limit.rs` went red (got 200, not\n413) | The cap is set via `security.upload.max_request_size_bytes` (same\nas the daemon already did) |\n| Since 0.6, `/actuator/prometheus` has its own switch, on by default,\nindependent of `actuator.sensitive` | Unauthenticated metrics on both\nservers; the docs said it was disabled | `actuator.prometheus = false` |\n| In 0.11, `on_shutdown` hooks get only what is left of\n`shutdown_timeout_secs`, and the server exits 1 if requests outlive the\ndrain. The daemon runs the `dev` profile (1s) | An open SSE stream or\nlong-poll at SIGTERM, or a slow `persist_indexes`, means **no index\nflush** | Flush after `run()` returns (no time limit); drain budget at\nleast 35s; changefeed handlers end on `ShutdownToken` |\n| `dev` profile (the daemon's default): CORS `*`, an unauthenticated\nrequest inspector | With anonymous loopback auth, any web page could\ndrive the DB; request metadata exposed | Wildcard origin dropped;\ninspector recording off |\n\n### 0.11 features adopted\n\n- **`aletheiadb::http::harden_autumn_config`**: one list of framework\npins (actuator, prometheus, inspector, CSRF, shutdown floor, slow-client\n`server.http` limits). Both `HardenedConfigLoader` and\n`DaemonConfigLoader` call it.\n- **Config-driven legacy server**: `HardenedConfigLoader` now sets host,\nport, CORS, CSRF and the body cap. The `unsafe {\nstd::env::set_var(\"AUTUMN_*\") }` bridge and its TODO are gone.\nPrecedence is unchanged.\n- **`ShutdownToken`** in `GET /changes/stream` (terminal `event:\nshutdown` frame) and `POST /changes/await` (retriable `UNAVAILABLE`,\n`details.reason: \"server_shutting_down\"`).\n- **`timeout = \"off\"`** on `POST /changes/await`, so the `prod` 30s\nrequest deadline doesn't cut the long-poll short.\n- **`mcp_instructions`**: the daemon's `/mcp` `initialize` returns the\nsame instructions as the stdio server\n(`aletheiadb::mcp::SERVER_INSTRUCTIONS`).\n- **Test helper**: `TestApp::from_router` now needs the router's\n`AppState`. The new `http::build_test_client{,_with_auth}` pass the\nexact state the router's extensions live in; 15 test files and a bench\nwere migrated.\n- Dropped the `maud` feature: the autumn 0.2 bug it worked around is\ngone.\n\n### RUSTSEC-2026-0620: fixed, not ignored\n\n`curve25519-dalek`'s AVX-512 IFMA backend can compute wrong scalar\nmultiplications for attacker-chosen points. The upstream fix is 5.1,\nused by `ed25519-dalek` 3.\n\n- **Our crate:** trunk (#3914) moved `audit-export` to `ed25519-dalek`\n3, which uses 5.1. This branch keeps that.\n- **autumn-web 0.11:** it still uses `ed25519-dalek` 2, and through it\n`curve25519-dalek` 4.1.3. autumn holds it at 2 for `jsonwebtoken`, and\nno patched 4.x exists. #3914 *ignored* the advisory for this copy.\n- **This PR:** `vendor/curve25519-dalek` is 4.1.3 with **only**\n`build.rs`'s `cfg(nightly)` emission removed, which is the sole switch\nfor that backend in 4.1.3; no crypto code changes. That is why the diff\nis large: about 36k lines are the vendored crate. A `[patch.crates-io]`\nentry in the root manifest replaces only the 4.x requirement; 5.1 still\ncomes from crates.io. Stable builds were never affected; nightly builds\nnow use AVX2 or serial like stable.\n- **Result:** the ignore in `ci.yml` and `.cargo/audit.toml` is removed.\n`cargo audit` is clean for `Cargo.lock` and `fuzz/Cargo.lock` with **no\nignores**.\n- **Removal:** delete the vendored copy once autumn moves to\n`ed25519-dalek` 3.\n\n`fuzz/Cargo.lock` also had 6 known vulnerabilities (zstd-safe, zstd-sys,\ncrossbeam-epoch, ctutils, cxx, memmap2, rustix, anyhow), fixed with\nsemver-compatible updates.\n\n### CI build size\n\nThe mutation shards ran out of runner disk on their baseline build. Root\ncause: autumn-web 0.11's debug info. One `http-server` test binary\nmeasured 467 MB on trunk and 698 MB with this PR.\n- `[profile.dev.package.autumn-web] debug = \"line-tables-only\"`.\n- The mutants workflow builds with\n`CARGO_PROFILE_{TEST,DEV}_DEBUG=line-tables-only` and\n`CARGO_INCREMENTAL=0`.\n\nWith these the binary is 280 MB. No test is skipped or changed.\n\n### Also fixed (found while testing)\n\n`tests/http_otel_tracing.rs::malformed_traceparent_starts_fresh_root`\nwas already red on trunk. It isn't in a CI job, which is why nobody saw\nit.\n- **Cause:** `extract_context` used `TextMapPropagator::extract`, which\nbuilds on `Context::current()`. Since tracing-opentelemetry 0.34, that\nholds the entered tower `TraceLayer` span, and a garbage header returns\nit unchanged.\n- **Effect:** the HTTP root span was nested under framework middleware.\n- **Fix:** extract into an empty context. A new unit test fails without\nthe fix and passes with it.\n\n### Deliberately deferred (issues filed)\n\n- autumn's native rate limiter, load shedding and request deadline\nreturn `application/problem+json`, not our #3234 envelope, and the\nparity suite pins the envelope. A shared `ExceptionFilter` has to come\nfirst: autumn-foundation/aletheiadb#3915.\n- Progressive MCP tool catalog, the `/mcp` request deadline under\n`prod`, and `readOnlyHint` for POST read tools:\nautumn-foundation/aletheiadb#3916.\n\n### Breaking\n\n- `aletheiadb::http` test users must call `build_test_client` (or pass\nan `AppState` to `TestApp::from_router`).\n- The daemon refuses a wildcard CORS origin; list browser origins\nexplicitly.\n- The legacy server needs Rust 1.97 (autumn-web 0.11's MSRV).\n\n## Testing\n\n- New: `crates/aletheia-server/tests/changefeed_shutdown.rs` (SSE\nshutdown frame, long-poll `UNAVAILABLE`, slot release; it failed before\nthe fix). Unit tests cover:\n  - `harden_autumn_config` and the mapping in both loaders;\n  - `build_test_client`;\n  - the shutdown flush (it fails when the flush is skipped);\n  - OTel extraction.\n\n  The daemon e2e test checks the `/mcp` instructions.\n- Before the trunk merge, all 35 checks passed on `df89057`: the test\nmatrix on 3 OSes × stable and nightly, Code Coverage (95% patch),\nMutants, Security Audit and the fuzz targets.\n- Passing locally after the trunk merge:\n- clippy `-D warnings` (CI features plus\n`http-server,otel,audit-export`);\n  - `cargo fmt --check`;\n  - `cargo audit`, clean on both lockfiles with no ignores;\n- trunk's `startup_function_size` and `startup_phase_characterization`;\n  - the HTTP, OTel, parity, audit-signing and daemon suites.\n- `cargo clippy --all-features` couldn't run in this sandbox: `ort-sys`\ndownloads the ONNX runtime at build time, and the network blocks it.\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\nhttps://claude.ai/code/session_01MxDNjmNbepyHDgjRpRxte8\n\n---------\n\nCo-authored-by: Claude <noreply@anthropic.com>",
          "timestamp": "2026-11-29T20:26:54-06:00",
          "tree_id": "301f665b1021d78ff0faeb1b0b6526fe63c31aea",
          "url": "https://github.com/autumn-foundation/AletheiaDB/commit/df498c3858340b44b3ef2a346a5fb69faa3a5fa0"
        },
        "date": 1796006320646,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "target_3_hop/traverse_three_hops",
            "value": 129.39086962751196,
            "unit": "ns"
          },
          {
            "name": "target_single_hop/traverse_one_hop",
            "value": 13.746235644096627,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/at_anchor",
            "value": 171.12552132191323,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/with_5_deltas",
            "value": 145.24770293434543,
            "unit": "ns"
          },
          {
            "name": "target_time_travel/worst_case_9_deltas",
            "value": 196.28719249726038,
            "unit": "ns"
          },
          {
            "name": "target_batch_insertion/insert_1000_edges",
            "value": 275316.1072021779,
            "unit": "ns"
          }
        ]
      }
    ]
  }
}