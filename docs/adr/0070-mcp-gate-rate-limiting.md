# ADR-0070: Rate Limiting at the `/mcp` Gate

**Status:** Accepted
**Date:** 2026-11-30
**Deciders:** AletheiaDB Core Team
**Categories:** http, security
**Related:** Issue #3919, ADR-0069

## Context

After ADR-0069, the app-wide limiter covered HTTP routes and each MCP
`tools/call` (charged on the replay). Three kinds of `/mcp` request were free:

- `initialize`, `tools/list`, `ping`, and other non-tool methods.
- Failed `/mcp` logins.
- Frames the gate refuses (`403`, `400`, `413`).

autumn builds the `/mcp` envelope with a fixed stack. That stack takes no user
layers, and its limiter keys by IP. The only hook is the gate.

## Decision

`McpSecurityLayer` holds a clone of the app-wide `NativeRateLimitLayer`
(shared buckets). It calls `NativeRateLimitLayer::check`. `check` takes one
token. If the bucket is empty, it returns the `429` envelope.

| Request | Charged at the gate | Bucket |
|---|---|---|
| Auth failure | yes | peer address |
| Non-tool frame | yes | principal (peer address if anonymous) |
| Refused frame (`403`, `400`, `413`) | yes | principal (peer address if anonymous) |
| `tools/call` that passes and replays | no (the replay charges it) | - |
| `tools/call` that autumn answers without a replay (no `id`, bad `arguments`) | yes | principal |
| Batch | yes, one token per element (at most 100) | principal |

`check` builds a probe request. The probe has an empty body and copies the
headers, extensions, and URI. `check` runs autumn's limiter on the probe. The
gate has already verified the key, so it sets the principal directly.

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
- A client that polls `tools/list` uses its own tokens.
- A failed login uses one token of the peer address. A correct key still
  works when that bucket is empty, so this does not stop key guessing. It
  limits the rate of failures only. Use long random keys.
- A valid key keeps its own bucket, so a flood of bad keys from one address
  does not block it.
- Anonymous callers, failed logins, and keyless HTTP routes share the peer
  bucket. Behind a reverse proxy, they share the proxy address.
- Many source addresses can fill the 10,000-bucket LRU and evict buckets.
  An evicted bucket starts full again. Limit this at the reverse proxy.
- Batches that hold no `tools/call` cost one token per request, not per frame.
- A caller with a valid key uses its principal bucket in anonymous mode too,
  as on the replay.
- The gate reads the body (at most 2 MiB) before it charges a non-auth
  frame, because the frame type decides the charge. A throttled caller still
  costs that read.
- Autumn can also refuse a replay early (`admit_call`, protocol validation).
  Those refusals are not charged.
- With rate limiting off, the gate does no extra work.
