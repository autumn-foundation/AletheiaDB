# ADR-0066: autumn-web 0.11 on Both HTTP Servers, with Shared Framework Hardening

**Status:** Accepted
**Date:** 2026-11-29
**Deciders:** AletheiaDB Core Team
**Categories:** http, security, durability
**Related:** ADR-0055 (migrate the HTTP server to autumn), Issue #3524
(autumn migration), Issue #3108 (413 body cap), Issue #3375 (changefeed),
Issue #3915 (exception filter + native rate limiter), Issue #3916 (MCP
catalog and `/mcp` deadline)

## Context

AletheiaDB has two autumn-web HTTP servers:

- the **legacy server**: the root crate's `http-server` feature
  (`src/http`, binary `aletheia-server`), on autumn-web 0.4;
- the **daemon**: the `aletheia-server` workspace crate (binary
  `aletheia-daemon`), on autumn-web 0.11 since #3891. It moved from 0.6 with
  no code changes.

Two autumn versions in one tree meant two dependency trees, and no
framework code could be shared: autumn's proc-macros hard-code
`::autumn_web`, so a crate binds that name to one version.

Moving the legacy server to 0.11 compiled with one signature change
(`TestApp::from_router` takes an `AppState`). Even so, 0.5–0.11 changed
behavior silently in ways that hurt both servers. The production stack
compiled, but it no longer did what we had configured:

1. **The 413 cap stopped working (legacy).** Since 0.5 autumn mounts its own
   `DefaultBodyLimit` from `security.upload.max_request_size_bytes` (default
   32 MiB) *inside* the user layers. The innermost limit wins, so our
   `.layer(DefaultBodyLimit::max(..))` did nothing.
   `tests/http_run_server_body_limit.rs` caught it.
2. **`/actuator/prometheus` became public (both).** Since 0.6 it has its own
   switch, `actuator.prometheus`, which defaults to `true` and ignores
   `actuator.sensitive`. It bypasses AletheiaDB auth, and our docs said it
   was disabled.
3. **Shutdown could skip the index flush (both).** In 0.11 the
   `on_shutdown` hooks get only what is left of `shutdown_timeout_secs`
   after the drain. If requests are still open at that deadline, a watchdog
   calls `process::exit(1)` before any hook runs. The daemon starts with
   `#[tokio::main]`, so it resolves the `dev` profile, where the budget is
   1s. Its SSE changefeed stream stays open indefinitely, and its long-poll
   lasts up to 60s.
4. **Dev-profile defaults reached the daemon.** These are CORS
   `allowed_origins = ["*"]` and an unauthenticated request inspector at
   `/_autumn/inspect` that records the method, path, and status of every
   request. With anonymous auth on loopback, the wildcard origin lets any
   web page the user visits drive the database.

## Decision

1. **One autumn-web.** The root crate moves to autumn-web 0.11.0 with
   `default-features = false`. `maud` is dropped, because the 0.2 bug it
   worked around is gone. Tests build their client with
   `aletheiadb::http::build_test_client{,_with_auth}`, which pass
   `from_router` the same `AppState` the router's extensions live in.
2. **Configure autumn, do not layer over it.** Anything autumn owns is set
   on `AutumnConfig` in a `ConfigLoader`, after the five-layer load, so it
   wins over TOML and `AUTUMN_*` variables:
   - the legacy `HardenedConfigLoader` now carries host, port, CORS, and
     the body cap;
   - its `unsafe { std::env::set_var("AUTUMN_*") }` bridge is gone.
3. **One hardening list for both servers.**
   `aletheiadb::http::harden_autumn_config` sets these on both servers:
   - `actuator.sensitive = false` and `actuator.prometheus = false`;
   - `dev.inspector_capacity = 0`;
   - `security.csrf.enabled = false`, because both surfaces are
     bearer-token JSON APIs;
   - `shutdown_timeout_secs` raised to at least `MIN_SHUTDOWN_TIMEOUT_SECS`
     (35, the `prod` default);
   - autumn's `prod` slow-client limits in `server.http`, where unset.

   The daemon's loader also drops `*` from `cors.allowed_origins`.
4. **Flush after `run()` returns, not in `on_shutdown`.** `run()` returns
   after a clean drain. By then the listener is closed and no request is in
   flight, and the daemon still holds its directory lock. So
   `persist_indexes` runs with no time limit, and the hook budget no longer
   matters.
5. **Long-lived handlers watch `ShutdownToken`.** `GET /changes/stream`
   sends `event: shutdown` and ends. `POST /changes/await` returns a
   retriable `UNAVAILABLE` (`details.reason: "server_shutting_down"`).
   `/changes/await` also gets `timeout = "off"`, so the `prod` 30s request
   deadline does not cut it short.
6. **Adopt cheap MCP wins.** The daemon's `/mcp` returns the stdio server's
   instructions (`mcp_instructions`, `aletheiadb::mcp::SERVER_INSTRUCTIONS`).

```mermaid
sequenceDiagram
    participant Op as SIGTERM
    participant A as autumn run()
    participant H as changefeed handlers
    participant S as our run_server
    Op->>A: shutdown signal
    A->>H: ShutdownToken cancelled
    H-->>A: SSE "event: shutdown" / await UNAVAILABLE (requests finish)
    A->>A: drain in-flight requests (budget >= 35s)
    Note over A: if requests remain at the deadline: exit(1)<br/>(now only a stuck request can cause this)
    A->>A: on_shutdown hooks (budgeted; we register none)
    A-->>S: run() returns
    S->>S: persist_indexes() (no time limit)
```

## Alternatives considered

- **Keep `.layer(DefaultBodyLimit)` and also set the config.** Rejected:
  the layer is dead code that looks like the enforcement point.
- **Force the daemon onto the `prod` profile.** Rejected for now. It also
  turns on CSRF, strict config, JSON logs, a 30s request deadline on `/mcp`
  (which breaks a long `await_changes` unless it caps its wait, Issue #3916), and load shedding that
  would stack on our `InFlightLimiter`. Pinning the individual unsafe
  settings changes less.
- **Adopt autumn's native rate limiter, load shedding, and request deadline
  now.** Deferred. Their 429 and 503 bodies are `application/problem+json`,
  not the #3234 envelope, and the parity suite pins the envelope. A shared
  `ExceptionFilter` has to come first (Issue #3915).
  `resource_limits.rs` and `concurrency.rs` stay. They return read/write-aware
  `retriable` envelopes, and they queue where autumn would shed.
- **Autumn's Prometheus metrics.** Rejected. They are unauthenticated, while
  the daemon's `/metrics` is Metrics-role-gated and checked for information
  disclosure.

## Consequences

- One autumn-web in `Cargo.lock`. The two servers now share framework code
  instead of copying it.
- The legacy server's 413 cap works again. `/actuator/prometheus` returns
  404 on both servers.
- Stop/start keeps the index flush even when a stream or long-poll is open
  at SIGTERM. Streaming clients see a clean terminal frame and resume from
  their cursor.
- The daemon refuses wildcard CORS. A browser client on another origin must
  be listed explicitly.
- An operator who wants a drain budget under 35s cannot get one. Larger
  values are kept.
- The legacy server's `http-server` feature needs Rust 1.97 (autumn-web
  0.11's MSRV).
