# Compatibility & Versioning Policy

`@aletheiadatabase/client` is a thin, typed wrapper over the AletheiaDB **HTTP API**. This document states which server versions an SDK version supports and how breaking HTTP changes propagate to SDK releases.

## Semantic versioning

The SDK follows [semver](https://semver.org/). Given `MAJOR.MINOR.PATCH`:

- **MAJOR** — a breaking change to the SDK's *public TypeScript surface* (a renamed/removed method, a changed request/response type, a changed error class). Dropping support for a server API version is also MAJOR.
- **MINOR** — additive, backward-compatible: wrapping a newly-merged endpoint (e.g. graduating a stub to a real call), new optional options, new exported types.
- **PATCH** — bug fixes and doc changes with no surface change.

**Runtime-behavior changes** carry no TypeScript-surface change and so fall outside the three categories above as literally stated. They are classified by observable impact: a change that makes the SDK *issue a different number of requests* (notably a shift in an error's `retriable`, which under the opt-in retry policy changes how many times a write is sent) is at least **MINOR** and must be called out explicitly in the support matrix below — never shipped as a silent PATCH.

## Server ↔ SDK support matrix

The SDK targets the **HTTP surface** described by `tests/parity/inventory.json` and the autumn-server route handlers (`crates/aletheia-server/src/*_tools.rs`). Because the server is pre-1.0 and its HTTP surface is being ported route-by-route, this initial SDK line tracks the surface by capability rather than a frozen server version.

| SDK version | Server HTTP surface | Notes |
|-------------|---------------------|-------|
| `0.1.x` | autumn-server node/edge/traverse/temporal + admin/health routes (Issue #3524 PR1–PR4) | 34 routes wrapped; vector/hybrid/query/schema/stats/batch/lineage were typed stubs (`NotImplementedError`). |
| `0.2.x` | full autumn-server surface — all 46 tools, including vector/hybrid/`query`/schema/stats/batch/lineage (Issue #3627) | Every stub graduated to a real typed call. `NotImplementedError` is retained (exported) but no longer thrown. HTTP error bodies use the unified nested envelope (Issue #3629); the legacy flat `{success:false,…}` body is still parsed, to the identical typed error, for pre-#3629 servers. `priorityProperties` rides comma-joined on all nine budgetable GET reads, `getSchema` included (Issues #3638 / #3679). **Behavior change (#3679):** when an error body *omits* `retriable`, a `RESOURCE_EXHAUSTED` on HTTP 429 now defaults to retriable on both envelope shapes (previously nested-only bodies defaulted to non-retriable); a stated flag is still always honored verbatim. `statusToCode` now maps 412 → `FAILED_PRECONDITION` and 422 → `INVALID_ARGUMENT` (was `RESOURCE_EXHAUSTED`), matching `AletheiaHttpError::code_str`. A `priorityProperties` entry containing a comma now throws `InvalidArgumentError` instead of being silently split. |
| `0.3.x` | same as `0.2.x` | **Breaking types (#4288).** Ten methods declared a response type that no server sends. Only the types change: requests and run-time values are the same. See [Response types corrected after 0.2.1](#response-types-corrected-after-021). |

**Package name:** the SDK is published as `@aletheiadatabase/client`. 0.2.1 changes only the documented name (0.2.0 docs said `@aletheiadb/client`, which does not exist on npm).

**Server 0.7.0:** the `0.2.x` and `0.3.x` SDKs work against an AletheiaDB 0.7.0 server. No route was removed and no envelope changed. Use 0.3.0: its types match what the server sends. Changed on the server:

- A create, update, retract or delete with an argument that the tool does not take fails with `INVALID_ARGUMENT` and `details.reason: "unknown_argument"`. It was ignored before.
- `retractNode` and `retractEdge` take an optional `provenance`. A server before 0.7.0 ignores it.
- A query result that a row cap cut has `truncated: true`.

**Server 0.6.0:** the `0.2.x` SDK works unchanged against an AletheiaDB 0.6.0 server. No route was removed and no envelope changed. New on the server:

- `parallel` on `listNodes`, `findNodesAtTime` and `query`. SDK 0.3.0 wraps it. A server before 0.6.0 does not know the option.
- The property index routes (`enable_property_index`, `drop_property_index`, `list_property_indexes`). The SDK does not wrap them yet. Call the HTTP routes directly.

Some calls that used to succeed now fail with `INVALID_ARGUMENT`: `hybridQuery` with an argument that has no effect (such as `topK` without a query embedding), a route that takes no `as_of_*` time but gets one, and a query with an `ORDER BY` name that is neither an alias nor a variable. Query results can differ: an integer and a float compare by value, a single hop gives one row per edge, every label of a pattern applies, and SQL labels keep their case (see the [0.5 → 0.6 migration guide](../../docs/guides/migration-0.5-to-0.6.md)).

**Server 0.5.0:** the `0.2.x` SDK works unchanged against an AletheiaDB 0.5.0 server. No route or envelope changed. Some calls that used to succeed now fail: a write with a JSON object as a property value is refused with `INVALID_ARGUMENT` instead of silently dropping the value, `find_node` refuses an array or object property filter with `400 INVALID_ARGUMENT`, the read-only `query` call refuses a Cypher write for a `reader` key, and `aletheia-daemon` refuses write and admin routes on a replica with `FAILED_PRECONDITION`. Query results can differ: float `=`, `<>` and `IN` in `WHERE` are exact (IEEE 754), AQL `WHERE`, `RETURN` and `ORDER BY` read the variable they name, a one-dimension `AS OF` applies to relationships, and the daemon applies the provenance filter that it used to ignore. A computed query row has its values under `columns` or `bindings`, not `{"null": true}`. `lineageUpstream` and `lineageDownstream` cap `limit` and `offset` at 10,000 (see the [0.4 → 0.5 migration guide](../../docs/guides/migration-0.4-to-0.5.md)).

**Server 0.4.0:** the `0.2.x` SDK works unchanged against an AletheiaDB 0.4.0 server. No route or envelope changed. Query results can differ: `WHERE` in AQL, single-pattern Cypher and SQL now follows openCypher null rules, so `<>`, `NOT =` and `NOT IN` no longer match a missing property (see the [0.3 → 0.4 migration guide](../../docs/guides/migration-0.3-to-0.4.md)).

**Server 0.3.0:** the `0.2.x` SDK works unchanged against an AletheiaDB 0.3.0 server. In 0.3.0, errors that the web framework answers before a handler runs (404 unknown route, 405, 413, 400/415/422 body rejections, 429 rate limit, 503 deadline or load shed) use the same nested `{"error":{"code","message","retriable"}}` envelope as handler errors (Issue #3915). The SDK already parses that envelope, so these errors now arrive with the server's own `code` and `retriable` and not a code derived from the HTTP status. Rate limiting is opt-in on the server; a 429 is `RESOURCE_EXHAUSTED` with `retriable: true`.

The remaining routes have merged: `findSimilar`, `hybridQuery`, `query`, `enableVectorIndex`, `listVectorIndexes`, `getSchema`, `databaseStats`, `temporalExtent`, `applyBatch`, `lineageUpstream`, and `lineageDownstream` are now real typed calls.

## Response types corrected after 0.2.1

Code that cast to the real shape can drop the cast. Code that followed the old types compiled, but read `undefined`.

| Method | Old type | Type now |
|--------|----------|----------|
| `getNodeAtTime`, `getNodeAtValidTime`, `getNodeAtTransactionTime` | `NodeEntity` | `NodeAtTimeResponse`: the node is in `node`, with the echoed `valid_time` and `transaction_time` |
| `getEdgeAtTime`, `getEdgeAtValidTime`, `getEdgeAtTransactionTime` | `EdgeEntity` | `EdgeAtTimeResponse`: the edge is in `edge` |
| `getNodeHistory`, `getEdgeHistory` | `versions?` or `results?` of `NodeEntity` / `EdgeEntity` | `versions: EntityVersion[]` and `version_count`. A version has `version_id`, `version_number`, and its four times at the top level as epoch-microsecond strings. It has no `id` and no `temporal`. |
| `query` | `columns: string[]` | `columns: QueryColumn[]` (`name`, `type`, `description`). `cursor` and `cursors` are typed. |
| `hybridQuery` | `entity?` in each result; `as_of_valid_time?`, `as_of_transaction_time?` | `node` in each result, with `similarity_score`, `timestamp` and `traversal_path` that can be `null`; `temporal_query` and `vector_property` |

This is a breaking change to the types. Before 1.0, the SDK ships one as a minor version.

## How breaking HTTP changes propagate

The SDK mirrors the server's wire contract **exactly** (route paths, request/response field names, the `temporal` block, vector-elision descriptors, and the structured error envelope). When the server changes that contract:

1. **Additive server change** (new optional field, new route, new optional param) → **MINOR** SDK release. Existing calls are unaffected; new options/types are added.
2. **Breaking server change** (renamed/removed field, changed status/enum, changed error `code`) → **MAJOR** SDK release. The SDK pins the old shape until the major bump so an app is never silently mis-typed.
3. **New structured error `code`** → handled gracefully with **no** release required: an unknown `code` maps to the base `AletheiaError` with `retriable === false` (forward-compatible by design). A dedicated subclass for the new code is added in a **MINOR** release.
4. **Server gaps found while building the SDK** are filed against the server (per Issue #3369's out-of-scope note), **not** worked around client-side.

## Runtime support

- **Node.js ≥ 18** (global `fetch`). On older Node, inject a `fetch` implementation via `ClientOptions.fetch`.
- **Standard-`fetch` edge runtimes** (Vercel Edge, Cloudflare Workers, Deno) — the core client has no Node-only dependencies.
- Both **ESM** (`import`) and **CommonJS** (`require`) entry points are shipped and smoke-tested on every build.

## Deprecation policy

A deprecated method/type is marked with `@deprecated` (surfaced in editors) for at least one MINOR release before removal in the next MAJOR. Stubs that throw `NotImplementedError` are **not** considered deprecations — they are forward-declarations of endpoints that will become live.
