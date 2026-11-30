# ADR-0069: Framework Errors in the #3234 Envelope, and Native Per-Principal Rate Limiting

**Status:** Accepted
**Date:** 2026-11-30
**Deciders:** AletheiaDB Core Team
**Categories:** http, security, errors
**Related:** Issue #3915, Issue #3234 (error envelope), ADR-0066 (autumn-web
0.11 on both servers), ADR-0055 (rate limiting under autumn), Issue #3919
(MCP non-tool methods)

## Context

Both HTTP servers (the legacy `aletheiadb::http` server and the
`aletheia-server` daemon) render handler errors in the #3234 envelope
`{"error":{"code","message","retriable","details"?}}`. A probe of both servers
on autumn-web 0.11 showed that every error the *framework* answers bypassed it:

| Case | Legacy server | Daemon |
|---|---|---|
| 404 unknown route | problem+json | problem+json |
| 405 wrong method | empty body | empty body |
| 413 / 400 / 415 / 422 body rejections | `text/plain` (axum) | problem+json (autumn `Json`) |
| 400 bad `Host` | problem+json | problem+json |
| 503 request deadline | problem+json | problem+json |

A caller that branches on `error.code` (an LLM self-correcting a malformed
call, the Python SDK) got nothing to branch on. The legacy server's
plain-axum test router produced yet another shape, so the parity suites did
not see production behavior.

Rate limiting was not in production on either server. The daemon had a
per-IP `tower-governor` layer that only tests turned on: its keyed state grew
without bound and needed a GC task. The legacy server validated a
`RateLimitConfig` that nothing enforced.

Two autumn facts shape the design:

1. An autumn `ExceptionFilter` only sees responses that carry
   `AutumnErrorInfo`. axum's `text/plain` rejections, the empty 405, and the
   native limiter's 429 do not.
2. autumn builds the `/mcp` envelope with its own fixed middleware stack
   (maintenance, load shed, body limit, config-driven limiter, timeout,
   security headers, CORS). It takes no user layers and no exception filters,
   and its limiter keys MCP clients by IP.

## Decision

1. **`FrameworkErrorLayer`** (`src/http/framework_errors.rs`), a tower layer
   in autumn's user-layer slot. It rewrites any error response whose body is
   not `application/json` into the envelope:
   - **Code**: from one status table, `classify_status`.
   - **Message**: the framework's reason (an RFC 9457 `detail`, an axum
     rejection, or the reason phrase); a 500 always says
     `internal server error`.
   - **Details**: `limit_bytes` on a 413, `retry_after_secs` on a 429,
     `allowed_methods` on a 405.
   - **Headers**: the original headers are kept, except the body headers.

   The rebuilt response carries no `AutumnErrorInfo`, so autumn's outer
   `ProblemDetailsFilter` leaves it alone. `application/json` responses (our
   envelopes, MCP JSON-RPC) and all successes pass through untouched. Both
   servers mount the layer, and so does the legacy test router.
2. **`EnvelopeExceptionFilter`** for errors raised outside the user slot,
   such as the request-deadline 503. User filters run after autumn's
   `ProblemDetailsFilter`, so this filter has the last word.
3. **`NativeRateLimitLayer`** (`src/http/rate_limit.rs`), mounted in the user
   slot inside `FrameworkErrorLayer`:
   - **Limiter**: autumn's own `RateLimitLayer` (bounded 10,000-key LRU,
     `Retry-After`, `X-RateLimit-*`).
   - **Keying**: `KeyStrategy::AuthenticatedPrincipal`. In front of it,
     `RateLimitPrincipalLayer` verifies the presented API key against the
     shared `AuthStore` and records `RateLimitPrincipal`. A request without a
     valid key falls back to its peer address, so made-up tokens cannot mint
     buckets.
   - **Default**: off. `ALETHEIADB_RATE_LIMIT_RPS` / `_BURST`,
     `RateLimitConfig::new`, or `SecurityConfig::with_rate_limit` turns it on.
     A zero rate or burst is refused at startup.
4. **Remove** the daemon's `tower-governor` limiter and its GC task, and the
   `tower_governor` / `governor` dependencies.
5. **One credential parser**: `aletheiadb::http::extract_credential_headers`,
   used by both servers' auth and by the limiter's keying.

```mermaid
flowchart TB
    subgraph main["App stack (HTTP routes, MCP tools/call replay)"]
        EF[EnvelopeExceptionFilter<br/>deadline 503] --> T[Timeout]
        T --> FE[FrameworkErrorLayer<br/>user slot, outermost]
        FE --> RL[NativeRateLimitLayer<br/>principal → RateLimitLayer]
        RL --> BL[BodyLimit / TrustedHost / CORS]
        BL --> H[handler<br/>extractor rejections]
    end
    subgraph mcp["/mcp envelope (autumn's fixed stack)"]
        M1[autumn limiter: off] --> G[McpSecurityLayer gate]
        G --> D[dispatch]
    end
    D -- "tools/call replay<br/>(Authorization forwarded)" --> EF
```

## Alternatives considered

- **ExceptionFilter only.** Rejected: it never sees axum rejections, the
  empty 405, or the limiter's 429.
- **autumn's config-driven `[security.rate_limit]`.** Rejected for now. On
  `/mcp` it keys by IP and answers problem+json, and our only `/mcp` hook is
  inside it. It also shares a bucket with the envelope in ways a user-built
  limiter cannot join.
- **A second limiter inside the `/mcp` gate.** Rejected. ADR-0070 uses a
  shared clone instead. A user-built limiter ignores `RateLimitEnvelopeCounted`.
  It would charge each `tools/call` twice, unless the gate sets
  `RateLimitExempt`. A user-built
  limiter does not honor `RateLimitEnvelopeCounted`, so each `tools/call`
  would be charged twice unless the gate marks it `RateLimitExempt`. That
  needs its own review of the security-critical gate.
- **`KeyStrategy::ApiToken`.** Rejected: it keys on the unverified Bearer
  value, so rotating fake tokens gets a fresh bucket each time.

## Consequences

- Every framework error on both servers is the envelope. Status codes are
  unchanged; bodies changed from problem+json / text / empty (breaking for a
  client that parsed problem+json).
- The two servers render the same framework error byte-identically, and a
  test asserts it.
- Rate limiting is available in production, per principal, with standard
  headers, and its state is bounded. Under heavy churn of keyless addresses,
  the LRU evicts the oldest buckets; a global cap belongs at the reverse proxy.
- Over MCP, a throttled `tools/call` is a tool error carrying the envelope;
  HTTP and MCP calls by one key share a bucket. MCP non-tool methods and
  rejected `/mcp` requests are limited at the gate (#3919, ADR-0070).
- The error layer buffers only error bodies that are not JSON (bounded to
  64 KiB); success responses take one extra future poll and one `Uri` clone.
