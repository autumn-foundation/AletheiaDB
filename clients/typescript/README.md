# `@aletheiadatabase/client`

The official **TypeScript SDK** for [AletheiaDB](https://github.com/autumn-foundation/AletheiaDB) — a bi-temporal graph + vector database. Fully typed nodes/edges/properties, ergonomic `asOf()` temporal calls, vector-elision-aware types, and the structured error contract surfaced as a typed error hierarchy with an opt-in retry policy.

- Runs on **Node ≥ 18** and standard-`fetch` edge runtimes (no Node-only deps in the core).
- **ESM + CJS** dual build with full type declarations.
- **0 `any`** in the published type surface (lint-enforced).

> **Status:** wraps the REST surface of `aletheia-daemon` — node/edge/traverse/temporal + admin/health **and** the vector/hybrid/query/schema/stats/batch/lineage tools (46 tools, Issue #3627). See [Coverage](#coverage) and [`COMPATIBILITY.md`](./COMPATIBILITY.md).

## Install

```bash
npm install @aletheiadatabase/client
```

The npm scope is `@aletheiadatabase` because the `aletheiadb` name is taken on npm, as it is on PyPI. Versions before 0.2.1 documented `@aletheiadb/client`, which was never published.

## Quickstart

**1. Start a server.** The SDK talks to `aletheia-daemon`. Run it from a checkout of [AletheiaDB](https://github.com/autumn-foundation/AletheiaDB) (this needs Rust):

```bash
export ALETHEIADB_BOOTSTRAP_ADMIN_KEY=local-dev-key
cargo run -p aletheia-server --features cypher
```

It listens on `http://localhost:1963` and keeps the data in memory. Set `ALETHEIADB_DATA_DIR` to keep the data on disk, and use a random key for anything but a local trial. See [daemon mode](https://github.com/autumn-foundation/AletheiaDB/blob/trunk/docs/guides/daemon-mode.md).

The Docker image runs a different server, the `aletheia-server` binary, which does not have these routes. If a call fails with `No route matches /nodes`, you are connected to that one.

**2. Save this as `quickstart.mts`** in the project where you installed the package:

```ts
import { AletheiaClient } from '@aletheiadatabase/client';

const db = new AletheiaClient({
  baseUrl: 'http://localhost:1963',
  apiKey: process.env.ALETHEIA_API_KEY, // omit only against an anonymous-mode server
});

// Health + size
console.log((await db.status()).status); // "healthy"

// Create nodes and an edge
const alice = await db.createNode({ label: 'Person', properties: { name: 'Alice' } });
const bob = await db.createNode({ label: 'Person', properties: { name: 'Bob' } });
await db.createEdge({ sourceId: alice.id, targetId: bob.id, label: 'KNOWS' });

// Traverse
const friends = await db.traverse({ startNodeId: alice.id, edgeLabel: 'KNOWS', depth: 2 });
for (const row of friends.results) console.log(row.node.properties.name);
```

**3. Run it** in a second terminal, with the key from step 1:

```bash
export ALETHEIA_API_KEY=local-dev-key
npx tsx quickstart.mts
```

It prints `healthy`, then `Bob`. The scripts in [`examples/`](https://github.com/autumn-foundation/AletheiaDB/tree/trunk/clients/typescript/examples) use the same server and key: `npx tsx examples/01-connect.ts` in `clients/typescript`.

Time-to-first-query target: **< 5 minutes** from `npm install` given a running server.

## Bi-temporal `asOf` usage

AletheiaDB tracks two independent time dimensions on every fact:

- **valid time** — when the fact was true *in reality* (you control it).
- **transaction time** — when the fact was *recorded* (system-assigned; read-only).

Every temporal parameter accepts a `Date`, an ISO 8601 string, **or** a number of epoch-**microseconds** — all coerced to the same wire value (millisecond precision for `Date`/string; supply a number for finer resolution).

```ts
// Back-date writes with `validTime`: the time from which the fact is true.
const carol = await db.createNode({
  label: 'Person', properties: { name: 'Carol' }, validTime: '2019-01-01',
});
const dave = await db.createNode({
  label: 'Person', properties: { name: 'Dave' }, validTime: '2019-01-01',
});
await db.createEdge({
  sourceId: carol.id, targetId: dave.id, label: 'KNOWS',
  validTime: new Date('2020-06-01T00:00:00Z'),
});

// "Who did Carol know on 2024-01-01?" — a point-in-time traversal.
const asOf2024 = db.asOf({ validTime: '2024-01-01T00:00:00Z' });
const knownThen = await asOf2024.traverse({ startNodeId: carol.id, edgeLabel: 'KNOWS' });
console.log(knownThen.results[0]?.node.properties.name); // "Dave"

// Each dimension is independent — set one, the other, or both:
db.asOf({ transactionTime: new Date('2024-06-01') });                   // tx-time only
db.asOf({ validTime: 1704067200000000, transactionTime: '2024-06-01' }); // both

// Point-in-time reads. A node has no state before its valid time starts, or
// before it was recorded: such a read throws `NotFoundError`.
await db.getNodeAtTime({ nodeId: carol.id, validTime: '2024-01-01' });
await db.findNodesAtTime({ label: 'Person', propertyKey: 'name', propertyValue: 'Carol', validTime: '2024-01-01' });
```

`getNodeAtTime` and the other five point-in-time reads return the entity in `node` or `edge`, next to the `valid_time` and `transaction_time` that they answered for: `(await db.getNodeAtTime(…)).node.properties`. `getNodeHistory` and `getEdgeHistory` return `versions`, oldest first. Their times, and these two, are epoch-microsecond strings, not RFC 3339.

## Vector elision (typed)

By default, embedding/vector properties come back as a compact **elided descriptor** rather than the raw float array (Issue #3220). The type is a discriminated union, so you cannot misread a descriptor as data:

```ts
import { isElidedVector, isFullVector } from '@aletheiadatabase/client';

const node = await db.getNode(alice.id);                 // elided by default
const emb = node.properties.embedding;
if (isElidedVector(emb)) console.log('dim', emb.dim);     // { type:'vector', dim, elided:true }

const full = await db.getNode(alice.id, { includeVectors: true });
if (isFullVector(full.properties.embedding)) { /* number[] */ }
```

## Errors and retries

Every error maps to a typed subclass of `AletheiaError`, carrying `code`, `message`, `retriable`, and structured `details` (Issue #3234):

```ts
import { NotFoundError, PermissionDeniedError, ConflictError, AletheiaError } from '@aletheiadatabase/client';

try {
  await db.getNode(999_999);
} catch (err) {
  if (err instanceof NotFoundError) { /* ... */ }
  else if (err instanceof AletheiaError) { console.log(err.code, err.retriable, err.details); }
}
```

| Code | Class | Retriable |
|------|-------|-----------|
| `NOT_FOUND` | `NotFoundError` | no |
| `INVALID_ARGUMENT` | `InvalidArgumentError` | no |
| `CONSTRAINT_VIOLATION` | `ConstraintViolationError` | no |
| `FAILED_PRECONDITION` | `FailedPreconditionError` | no |
| `CONFLICT` | `ConflictError` | usually |
| `UNAVAILABLE` | `UnavailableError` | yes |
| `INTERNAL` | `InternalError` | no |
| `UNAUTHENTICATED` | `UnauthenticatedError` | no |
| `PERMISSION_DENIED` | `PermissionDeniedError` | no |
| `RESOURCE_EXHAUSTED` | `ResourceExhaustedError` | sometimes |

An **unknown** code degrades to the base `AletheiaError` with `retriable === false`.

### Error envelope

Both server surfaces emit the **same** nested envelope (Issue #3234, unified onto HTTP by #3629), so an in-band MCP error (HTTP 200) and a real non-2xx normalize identically:

```json
{ "error": { "code": "NOT_FOUND", "message": "no such node", "retriable": false, "details": {} },
  "trace_id": "0af7651916cd43dd8448eb211c80319c" }
```

`trace_id` is a **top-level sibling** of `error` (never nested inside it) and surfaces as `err.traceId`. The legacy flat `{ "success": false, "error": "…", "code": "…" }` body has been removed server-side; the SDK still parses it, to the identical typed error, purely so a client pinned against a pre-#3629 server keeps working.

`retriable` is taken verbatim from the server whenever it is stated — and every current server states it, including the deliberate `retriable: false` on a **write-class** timeout (the write may already have committed, so retrying could duplicate it) and on a tenant-quota breach, both of which are HTTP 429. Only when the field is absent — a bare status, a proxy's error page, an older server — does the SDK fall back to a default: `CONFLICT`/`UNAVAILABLE` by code, plus `RESOURCE_EXHAUSTED` **on an HTTP 429 specifically** (the transient-overload status). 413/422 stay non-retriable, and a 429 carrying a caller-fault code stays non-retriable.

The SDK does not read response headers, so `Retry-After` is not consulted; backoff is jittered exponential.

The built-in retry policy is **off by default**. When enabled it retries **only** `retriable` errors — never a non-retriable code — with bounded attempts and jittered exponential backoff:

```ts
const db = new AletheiaClient({
  baseUrl: 'http://localhost:1963',
  apiKey: process.env.ALETHEIA_API_KEY,
  retry: { enabled: true, maxAttempts: 3, baseDelayMs: 100, maxDelayMs: 2000 },
});
```

## Auth & configuration

```ts
new AletheiaClient({
  baseUrl: 'http://localhost:1963',
  apiKey: 'aletheia_sk_…',
  authScheme: 'bearer',   // default; or 'x-api-key'
  fetch: globalThis.fetch, // default; inject a fetch for older Node / tests / polyfills
  headers: { 'x-tenant': 'acme' },
});
```

## Pagination & completeness

Reads that support it accept `limit`/`offset` (#3226), `useCursor`/`cursor` (#3360), and the token budget `maxResponseTokens`/`maxResponseBytes`/`priorityProperties` (#3353). On the nine budgetable **GET** reads (`getNode`, `listNodes`, `getEdge`, `listEdges`, `traverse`, `getNodeHistory`, `getSchema`, and the two adjacency reads) `priorityProperties` rides as a single comma-joined query param, which the server splits on `,` (#3638); the POST-body reads carry it as a JSON array. An empty array is omitted entirely. Responses surface `count`, `has_more`, `next_offset`, `truncated`, `sampled`, `cursor`, `snapshot_valid_time`/`snapshot_transaction_time`, and `budget`:

```ts
const page1 = await db.listNodes({ label: 'Person', useCursor: true });
if (page1.has_more) {
  const page2 = await db.listNodes({ cursor: page1.cursor }); // pass cursor alone
}
```

With a server of version 0.6.0 or later, `parallel` on `listNodes`, `findNodesAtTime` and `query` splits one large scan into several cursors on one snapshot. Read them at the same time; together they return every row once:

```ts
const { cursors = [] } = await db.listNodes({ label: 'Person', parallel: 4, limit: 1000 });
await Promise.all(
  cursors.map(async (first) => {
    let cursor: string | undefined = first;
    while (cursor) {
      const page = await db.listNodes({ cursor });
      for (const node of page.nodes) console.log(node.id);
      cursor = page.cursor;
    }
  }),
);
```

## Coverage

**Wrapped:**

- **Nodes:** `getNode`, `listNodes`, `countNodes`, `createNode`, `updateNode`, `deleteNode`, `deleteNodeCascade`, `retractNode`, `findNodesAtTime`
- **Edges:** `getEdge`, `listEdges`, `countEdges`, `getOutgoingEdges`, `getIncomingEdges`, `createEdge`, `updateEdge`, `deleteEdge`, `retractEdge`
- **Traversal / temporal:** `traverse`, `getNodeHistory`, `getEdgeHistory`, `getNodeAtTime`, `getEdgeAtTime`, `getNodeAtValidTime`, `getNodeAtTransactionTime`, `getEdgeAtValidTime`, `getEdgeAtTransactionTime`, `diffNodeVersions`, `diffEdgeVersions`, `listChanges`
- **Vector:** `findSimilar`, `enableVectorIndex`, `listVectorIndexes`
- **Hybrid / query:** `hybridQuery`, `query`
- **Schema / stats / extent:** `getSchema`, `databaseStats`, `temporalExtent`
- **Batch / lineage:** `applyBatch`, `lineageUpstream`, `lineageDownstream`
- **Admin / health:** `status`, `createKey`, `listKeys`, `revokeKey`

The client wraps 46 tools of the HTTP surface (Issue #3627). It does not wrap the property index routes that server 0.6.0 added; see [`COMPATIBILITY.md`](./COMPATIBILITY.md). `NotImplementedError` is retained as an exported type for backward compatibility but is no longer thrown by any client method.

## Development

```bash
npm install
npm run lint       # eslint (bans `any` in the public surface)
npm run typecheck  # tsc --noEmit (strict) for src + examples
npm run test       # vitest (record-replay fetch fixtures)
npm run build      # tsup -> dist (ESM + CJS + d.ts)
npm run smoke      # import the built ESM and CJS entry points
```

The unit tests use **record-replay fetch fixtures** (an injected mock `fetch` returning canned responses shaped to `tests/parity/inventory.json` and the autumn-server `*_tools.rs` handlers), not a live server binary. Integration against a real server binary is a separate CI job wired as the HTTP routes stabilize.

## License

MIT OR Apache-2.0
