# ADR-0070: Rate Limiting at the `/mcp` Gate

**Status:** Accepted
**Date:** 2026-11-30
**Deciders:** AletheiaDB Core Team
**Categories:** http, security
**Related:** Issue #3919, ADR-0069

## Context

After ADR-0069, the app-wide limiter covered HTTP routes and each MCP
`tools/call` (charged on the replay). Four kinds of `/mcp` request were free:

- `initialize`, `tools/list`, `ping`, and other non-tool methods.
- Requests with a bad or missing key.
- Frames the gate refuses (`403`, `400`, `413`).

autumn builds the `/mcp` envelope with a fixed stack. That stack takes no user
layers, and its limiter keys by IP. The only hook is the gate.

## Decision

`McpSecurityLayer` holds a clone of the app-wide `NativeRateLimitLayer`
(shared buckets). It calls `NativeRateLimitLayer::check`, which takes one token
and returns the `429` envelope when the bucket is empty.

| Request | Charged at the gate | Bucket |
|---|---|---|
| Auth failure | yes | peer address |
| Non-tool frame | yes | principal (peer address if anonymous) |
| Refused frame (`403`, `400`, `413`) | yes | principal (peer address if anonymous) |
| `tools/call` that passes | no (the replay charges it) | - |

`check` runs autumn's limiter against a probe request with an empty body and
the same headers, extensions, and URI. The gate has already verified the key,
so it sets the principal directly.

```mermaid
flowchart LR
    R[/mcp request/] --> A{key valid?}
    A -- no --> C1[charge peer IP] --> U[401 or 429]
    A -- yes --> F{frame}
    F -- passing tools/call --> D[dispatch and replay]
    D --> L[app-wide limiter charges once]
    F -- other or refused --> C2[charge principal] --> O[response or 429]
```

## Alternatives considered

- **Second limiter with `RateLimitExempt` on `tools/call`.** The marker also
  skips the app-wide limiter on the replay if it leaks. `check` needs no
  marker.
- **autumn `[security.rate_limit]`.** It keys MCP by IP and answers
  problem+json.
- **Ask autumn to expose envelope hooks.** Worth doing, but it does not block
  this fix.

## Consequences

- Throttled `/mcp` requests get the same `429` envelope as HTTP routes.
- A client that polls `tools/list` spends the tokens of its own principal.
- A caller that guesses keys is throttled per peer address. Behind a reverse
  proxy, all keyless callers share the proxy address, as for HTTP routes.
- A valid key keeps its own bucket, so a flood of bad keys from one address
  does not block it.
- Batches that hold no `tools/call` cost one token per request, not per frame.
- With rate limiting off, the gate does no extra work.
