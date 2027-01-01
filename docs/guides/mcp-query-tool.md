# MCP `query` Tool — Read-Only Cypher/AQL over MCP

AletheiaDB's primary client is the LLM driving it through the [MCP
server](../../src/mcp/server.rs). The `query` tool lets that LLM answer a
multi-hop, filtered, temporally-scoped question with **one declarative
statement** instead of orchestrating and stitching together several structured
tool calls (`get_node` → `traverse` → fetch each → filter client-side).

It wraps the engine's existing public APIs — `execute_aql`,
`execute_cypher`, and `execute_cypher_with_params` (see
[`src/db/query.rs`](../../src/db/query.rs)) — and is strictly **read-only**.

## When to use it

Reach for `query` when the question is a join/filter/temporal-scope expressible
as one Cypher/AQL statement. Keep using the structured tools (`create_node`,
`update_edge`, …) for writes and for simple single-entity lookups.

## Tool contract

| Field | Type | Notes |
|-------|------|-------|
| `language` | string | `"cypher"` or `"aql"`. AQL is always available; Cypher requires the `cypher` build feature. |
| `query` | string | The read-only statement. |
| `params` | object (optional) | `$param` bindings — **Cypher only**. Numbers, strings, booleans, and null map directly; a numeric array is treated as an **embedding**. |
| `limit` | number (optional) | Max rows. Default `100`, capped at `10000`. |

### Success response

```json
{
  "language": "cypher",
  "columns": [
    {"name": "entity", "type": "node|edge", "description": "..."},
    {"name": "score", "type": "number|null", "description": "..."},
    {"name": "path", "type": "array<{type:string,id:number}>|null", "description": "..."},
    {"name": "timestamp", "type": "string|null", "description": "..."}
  ],
  "rows": [
    {
      "entity": {"type": "node", "id": 7, "label": "Product",
                 "properties": {"name": "Widget", "price": 42}},
      "score": null,
      "path": null,
      "timestamp": null
    }
  ],
  "row_count": 1,
  "truncated": false
}
```

`truncated` is `true` when the result hit the `limit` cap (there were more rows).
An entity outside the `default` namespace also has a `namespace` field.

### Structured errors

Errors are returned as a machine-readable payload so the LLM can self-correct:

```json
{ "error": { "kind": "read_only_violation", "clause": "CREATE",
             "language": "cypher",
             "code": "INVALID_ARGUMENT", "retriable": false,
             "message": "The `query` tool is read-only; the `CREATE` clause ..." } }
```

`kind` is one of: `invalid_request`, `read_only_violation`,
`language_unavailable`, `parse_error`, `unsupported_construct`,
`invalid_params`, `runtime_error`.

`kind` is the query tool's own execution-layer contract (Issue #3213) and is
preserved verbatim. The uniform `code` / `retriable` fields shared by **every**
MCP tool (Issue #3234, see
[Structured error codes](#structured-error-codes-and-the-retriable-contract))
are carried additively alongside it: `invalid_request`, `read_only_violation`,
`parse_error`, `unsupported_construct`, and `invalid_params` map to
`INVALID_ARGUMENT`; `language_unavailable` maps to `FAILED_PRECONDITION`; and
`runtime_error` is classified from the underlying engine error, so **any**
code from the enum is possible — e.g. `INTERNAL` for an unexpected execution
failure, `UNAVAILABLE`/retriable for a timeout, or `NOT_FOUND` if an entity
vanishes mid-execution.

## Supported read-only subset

The tool exposes whatever the shipped grammars already support — it does **not**
extend them. Advertised, supported constructs:

- `MATCH` patterns with node/edge labels and inline property filters
- Variable-depth traversal `-[:REL*1..3]->` and directions `->`, `<-`, `-`
- `WHERE`, `RETURN [DISTINCT]` / `AS` aliases, `ORDER BY`, `SKIP`/`LIMIT`,
  `WITH` chaining
- Vector similarity ranking
- Bi-temporal scoping: `AS OF TIMESTAMP/VALID_TIME/SYSTEM_TIME`,
  `FOR SYSTEM_TIME AS OF '…'`, `BETWEEN '…' AND '…'`

Mutating clauses (`CREATE`, `MERGE`, `SET`, `DELETE`, `REMOVE`, `DETACH`,
`DROP`, `CALL`, `FOREACH`, `LOAD`) are rejected **before execution**.

### Multi-variable-pattern MATCH under a namespace scope (v1)

A multi-variable-pattern `MATCH` — comma-separated patterns binding more than
one variable, e.g. `MATCH (a:Person),(b:Company) RETURN a,b` (a cartesian
product) — is **not** supported under a *restricting* namespace scope in v1.
Because an omitted `namespace` argument defaults to `default`-only (fail-closed
/ isolated-by-default, #3349 / PR3d #3731), such a query must pass
`"namespace": "all"` to run unscoped (or be rewritten as a single-variable
`MATCH`); otherwise the server returns a structured `unsupported_construct` /
`INVALID_ARGUMENT` error rather than silently running it unscoped.

### Rows of a multi-variable RETURN

A `RETURN` on one variable gives a row with `entity`, `score`, `path` and
`timestamp`. A `RETURN` on several variables gives a row with one key for each
item, in AQL and in Cypher: `MATCH (a:A)-[:E]->(b:B) RETURN a, b.name` answers
`{"a": {"type": "node", ...}, "b.name": "target"}`. The `columns` list names the
keys.

A Cypher `RETURN` with a vector score alias has the same shape, also on one
variable:
`RETURN d, d.title, vector.cosine(d.embedding, $q) AS score ORDER BY score DESC`
answers `{"d": {"type": "node", ...}, "d.title": "...", "score": 0.93}`. A
property that the node does not have is `null`. An item that the row cannot hold,
such as a literal, is refused with `INVALID_ARGUMENT`.

`ORDER BY score` ranks: a node with no vector is not in the answer. Without it,
every matched node has a row, and `score` is `null` for a node with no vector.

## Querying provenance (Issue #3354a)

Write-time provenance (source / confidence / reason, Issue #3224 — the same
metadata the structured read tools filter on in Issue #3348) is queryable
directly from an **AQL** `WHERE` clause through the `query` tool, so an LLM can
express a trust-thresholded, temporally-scoped question as one declarative
statement instead of a fetch-all-then-filter chain.

Read-only accessors (usable in `WHERE` only in v1):

- `source(x)` — the version's `source` (string; `=`, `<>`)
- `confidence(x)` — the version's `confidence` (number in `[0,1]`; `=`, `<>`,
  `<`, `<=`, `>`, `>=`)
- `reason(x)` — the version's `reason` (string; `=`, `<>`)
- `provenance(x) IS [NOT] NULL` — select (or exclude) versions with no bundle

`x` is a bound variable. A property literally named `source` is still
`n.source` (property access) and is unaffected — the accessors resolve only in
function-call position.

**Semantics match the #3348 structured filter exactly.** Provenance is
evaluated per-version at the query's bi-temporal coordinate (an `AS OF` query
reads the bundle on the version visible at that coordinate, not the latest);
unattributed versions (or a bundle missing the queried field) are **excluded**
by any comparison and selectable only via `provenance(x) IS NULL`.

```jsonc
// tools/call -> "query": trusted HR facts as of a coordinate, one call
{
  "language": "aql",
  "query": "AS OF '1704067200000000' MATCH (n:Person) WHERE source(n) = 'hr-system' AND confidence(n) >= 0.9 RETURN n",
  "limit": 20
}
```

Misuse fails closed with the tool's structured error payload, never a silent
empty result: a `confidence` literal outside `[0,1]` (or NaN) → `invalid_params`
naming `min_confidence`; an accessor compared to the wrong type
(`confidence(n) = 'high'`, `source(n) = 5`) → `invalid_params`
(`Type mismatch: …`); an **ordering operator on a string accessor**
(`source(n) < 'x'`, `reason(n) >= 'y'`) → `parse_error` (the string accessors
support only `=`/`<>`, and ordering ops are rejected at convert time rather than
silently accepted as lexicographic comparisons); a malformed accessor argument
(`source(n.foo)`, `confidence(n, m)`, `source()`) → `parse_error`. The accessors
introduce no mutating clause, so the tool's read-only guarantee is unchanged, and
the query tool stays `reader`-class.

In the single-entity pipeline, a non-provenance property leaf on an **edge** row
is a pass-through (evaluates `true`); only provenance leaves actually filter edge
rows, so a mixed edge predicate filters **only on its provenance clause**.

> **Deferred (v1):** provenance in `RETURN`/`ORDER BY` projections (needs the
> scalar-projection-into-row lowering) and the Cypher surface (#3354b). Like
> ordinary property predicates, an accessor reads the row's bound entity rather
> than resolving per-variable.

## End-to-end example (LLM-style)

**Question:** *"As of June 2026, which Products does Alice's KNOWS-network view
that cost under $100?"*

Previously this required ≥4 structured calls (resolve Alice → traverse `KNOWS`
→ traverse `VIEWED` → fetch each Product → filter by price). With `query` it is
**one** tool call:

```jsonc
// tools/call -> "query"
{
  "language": "cypher",
  "query": "MATCH (a:Person {name: $name})-[:KNOWS]->(:Person)-[:VIEWED]->(p:Product) WHERE p.price < 100 FOR SYSTEM_TIME AS OF '2026-06-01T00:00:00Z' RETURN p ORDER BY p.price",
  "params": { "name": "Alice" },
  "limit": 20
}
```

The response is structured rows of `Product` nodes, already filtered and
temporally scoped by the engine's planner.

### Passing an embedding as a parameter

```jsonc
{
  "language": "cypher",
  "query": "MATCH (d:Document) RETURN d ORDER BY vector.similarity(d.embedding, $q) DESC LIMIT 5",
  "params": { "q": [0.12, 0.04, 0.98, 0.33] }
}
```

A numeric array parameter is bound as an embedding, so the LLM never has to
string-concatenate vectors into the query text.

## Property values

The write tools (`create_node`, `update_node`, `create_edge`, `update_edge`,
`create_node_with_embedding`, `apply_batch`) and the `property_value` lookup
accept these JSON values:

| JSON | Stored as |
|------|-----------|
| null | `Null` |
| boolean | `Bool` |
| string | `String` |
| integer that fits in `i64` | `Int` |
| other number | `Float` |
| non-empty array of numbers only | `Vector` (`f32`) |
| other array | `Array` |
| object | refused |

A JSON object is not a property value. The tool refuses an object, and an
array that holds an object at any depth (Issue #3978). The call stores
nothing and returns `INVALID_ARGUMENT` with the key:

```json
{"error": {"code": "INVALID_ARGUMENT", "retriable": false,
  "message": "Invalid property 'meta': JSON objects are not supported. ...",
  "details": {"field": "properties", "key": "meta"}}}
```

In `apply_batch`, the message starts with `Operation N:` and `details` also
has `failed_op_index`. For `property_value`, `details` is
`{"field": "property_value"}`.

The converter also refuses arrays that nest 100 levels or more, an array with
more than 10,000,000 elements, and a vector with more than 100,000 dimensions.

A node or an edge can have 100,000 properties at most, counted after the merge of
an update. A write over that is refused with `FAILED_PRECONDITION`, on every
surface, and stores nothing.

To keep nested data, flatten it (`"meta_lang": "en"`) or store it as a JSON
string. The HTTP API (`POST /query`) uses the same converter and returns the
same error with HTTP status 400.

`update_node` and `update_edge` merge the properties. A key that you do not
give keeps its value.

## Recording facts at a specific valid time

`query` is read-only, but the structured write tools it complements
(`create_node`, `create_edge`, `update_node`, `update_edge`, `delete_node`,
`delete_edge`) accept an optional `valid_time` field so an LLM ingesting a
document can record the fact's real-world effective date in the **same** tool
call, instead of defaulting to "now". This closes the loop with the
bi-temporal `AS OF` queries above: without it, every LLM-ingested fact would
collapse to "valid as of now" and `AS OF VALID_TIME` reads over that data
would be wrong.

**To record when a fact stopped being true, use `retract_node` or
`retract_edge`, not a delete** (see
[Retracting a fact](#retracting-a-fact-closing-valid-time)). A delete
withdraws the fact: from its commit on, `AS OF VALID_TIME` reads do not
return the fact at *any* valid time, including times before the delete's
`valid_time`. The `valid_time` of a delete only dates the deletion record.
`get_node_history` / `get_edge_history` show it as the `valid_from` and
`valid_to` of the last version. To see the fact again, read with
`AS OF SYSTEM_TIME` before the delete.

On `delete_node`, `valid_time` is not supported together with `detach: true`
(cascade delete does not support backdating): pass one or the other, or
delete the connected edges individually with `valid_time` first.

**Example:** an LLM reads a filing and extracts "Alice became CEO on
2021-03-01," today.

```jsonc
// tools/call -> "create_node"
{
  "label": "Person",
  "properties": { "name": "Alice", "title": "CEO" },
  "valid_time": "2021-03-01T00:00:00Z"
}
```

Verifying the backdated fact is retrievable at its stated valid time, and
absent before it:

```jsonc
// tools/call -> "get_node_at_time"
{ "node_id": 7, "valid_time": "2021-03-01T00:00:00Z" }
// -> { "node": { "id": 7, "label": "Person", "properties": {...} }, ... }

// tools/call -> "get_node_at_time"
{ "node_id": 7, "valid_time": "2021-01-01T00:00:00Z" }
// -> { "error": { "code": "NOT_FOUND", "retriable": false,
//      "message": "Node 7 exists, but has no version at valid time 2021-01-01T00:00:00Z ...",
//      "details": { "node_id": 7, "reason": "no_version_at_time",
//                   "earliest_valid_from": "2021-03-01T00:00:00.000000Z",
//                   "earliest_transaction_from": "...",
//                   "history_tool": "get_node_history" } } }
//    (not yet true at this valid time)
```

The six point-in-time tools (`get_node_at_time`, `get_node_at_valid_time`,
`get_node_at_transaction_time` and their edge twins) answer `NOT_FOUND` both
for an id that never existed and for an entity that exists but has no
version at the requested coordinate. In the second case `details.reason` is
`"no_version_at_time"`, and `details` gives the entity's earliest valid and
transaction time and the history tool that lists its versions, so an agent
can answer "no record yet on that date" without another call. An id with no
history, or an entity outside the read's `namespace` scope, keeps the plain
`NOT_FOUND` with no `details` (`src/mcp/at_time_hint.rs`).

`valid_time` accepts the same formats as every other MCP temporal field
(ISO 8601 / RFC 3339, or integer microseconds since epoch). Omitting it
reproduces today's behavior exactly (valid time defaults to the transaction
time). **Transaction time is always system-assigned** — there is no
`transaction_time` field on the write tools, so provenance (when the DB
actually learned the fact) can never be forged. A malformed, more-than-a-year-
in-the-future, or before-entity-creation `valid_time` is rejected with a
structured error, e.g.:

```jsonc
{ "error": { "code": "INVALID_ARGUMENT", "retriable": false,
             "message": "Invalid valid_time: Invalid timestamp format: 'not-a-timestamp'. ..." } }
{ "error": { "code": "INVALID_ARGUMENT", "retriable": false,
             "message": "valid_from ... is too far in future (current: ..., max offset: ...)" } }
{ "error": { "code": "INVALID_ARGUMENT", "retriable": false,
             "message": "valid_from ... is before entity creation time ... for node:7" } }
```

## Retracting a fact (closing valid time)

`retract_node` and `retract_edge` (Issue #3230) are the symmetric counterpart
to the valid-time **writes** above: those open a fact's valid interval,
retraction **closes** it. Retracting an entity at valid time `T` records
"this fact stopped being true in the real world at `T`" **without deleting
its history** — the correct way to model churn, an employment ending, a
contract expiring, or a sensor being decommissioned.

Compare the read at each valid time after the write commits, for a fact true
from 2001:

| Read at valid time | after `retract_*` with `valid_time` 2005 | after `delete_*` with `valid_time` 2005 |
|---|---|---|
| 2003 | the fact | not found |
| 2005 and later | not found | not found |

Delete a fact that should not be in the database, such as a wrong or
duplicate entry. Retract a fact that was true and ended. Choose before you
write: a retraction after a delete is a no-op (see **Idempotency** below).

The bi-temporal contract:

- **Valid time:** `AS OF VALID_TIME` queries strictly before `T` still return
  the entity; queries at or after `T` do not (the closed interval is
  half-open: `[valid_from, T)`). If the entity was **updated** before the
  retraction, reads before the update still return the earlier properties
  ([ADR-0061](../adr/0061-append-only-valid-time-supersession.md)).
- **Transaction time:** retraction is append-only. The pre-retraction record
  keeps its open-ended valid interval with its transaction time closed at the
  retraction's commit, so `AS OF SYSTEM_TIME` queries positioned *before* the
  retraction still show the fact as currently valid — the past record is
  never rewritten.
- **Current state:** like a delete, a retracted entity is absent from
  current-state tools (`get_node`, `list_nodes`, `traverse`, ...), while its
  full history remains queryable via `get_node_history` /
  `get_node_at_time`. This holds even when `valid_time` is in the
  **future**: current state reflects post-retraction *knowledge*, not
  post-`T` reality — an entity retracted at `now + 1h` disappears from
  current-state tools immediately (parity with `delete_node` +
  `valid_time`), even though `get_node_at_time` at today's valid time still
  returns it until `T` arrives.

**Parameters:** `node_id` / `edge_id` (required); `valid_time` (optional,
same formats as every other MCP temporal field; defaults to now; must not
precede the entity's `valid_from` — equality is allowed and yields an empty
interval — and must not be more than one year in the future, which is
rejected with `INVALID_ARGUMENT`); `provenance` (optional); and, on
`retract_node` only, `detach` (default `false`). Transaction time is always
system-assigned.

**Provenance:** pass `provenance` to record who said that the fact ended. It
takes the same `source`, `confidence`, `note` and `correlation_id` as
`create_node`. It is stored on the retraction and, with `detach: true`, on each
co-retracted edge. `get_node_history` / `get_edge_history` show it on the last
version; the versions before it keep their own. A retraction of a fact that is
already retracted stores nothing, so its `provenance` is not kept.

**Referential safety (mirrors `delete_node`'s #3209 contract):** retracting
a node that still has connected edges without `detach: true` is **refused**
with `FAILED_PRECONDITION` and `details.connected_edges` — never a `success`
that leaves edges pointing at a retracted node. `connected_edges` counts
**distinct** edges: a self-loop occupies both adjacency directions but is
one edge and counts once, so the refusal count always equals what
`detach: true` would retract. Passing `detach: true` co-retracts every
connected edge at the same `valid_time` and reports `edges_retracted`.

The detach form is **atomic**: every co-retracted edge is validated against
the same `valid_time`, and if ANY connected edge has a `valid_from` later
than `T` (retracting it at `T` would end it before it began), the whole
call fails with `INVALID_ARGUMENT` and **nothing** is retracted — not the
node, not the other edges. The fix is to retract that newer edge separately
at a `valid_time` at or after its own `valid_from`, then retry the detach.

```jsonc
// tools/call -> "retract_node"   (Alice churned on 2026-05-31)
{ "node_id": 7, "valid_time": "2026-05-31T00:00:00Z",
  "provenance": { "source": "exit interview", "confidence": 0.9 } }
// -> {
//      "success": true,
//      "node_id": 7,
//      "retracted": true,
//      "already_retracted": false,
//      "valid_from": "2021-03-01T00:00:00.000000Z",   // half-open interval
//      "valid_to":   "2026-05-31T00:00:00.000000Z",   // [valid_from, valid_to)
//      "edges_retracted": 0
//    }
```

Interval bounds are RFC 3339 strings with microsecond precision and a `Z`
suffix; both keys are always present in a retraction response (`null` would
denote an open-ended bound elsewhere).

The refusal, when connected edges exist and `detach` was not passed:

```jsonc
{
  "success": false, "node_id": 7, "connected_edges": 3, "detach_required": true,
  "error": {
    "code": "FAILED_PRECONDITION", "retriable": false,
    "message": "Node 7 has 3 connected edge(s); refusing to retract. ...",
    "details": { "node_id": 7, "connected_edges": 3, "detach_required": true }
  }
}
```

**Idempotency:** re-retracting an already-retracted (or deleted) entity is a
no-op that returns the **existing** `valid_to` — regardless of the
`valid_time` passed to the second call — with `already_retracted: true`. No
new version is appended and nothing is written, so an LLM retrying a
retraction can never accidentally move the end of a fact. One caveat when
the entity was **deleted** rather than retracted: the returned interval is
the delete tombstone's degenerate `[d, d)` — `valid_from` and `valid_to`
both equal the deletion's valid time, not the entity's original
`valid_from`.

**Errors:** a malformed `valid_time` is `INVALID_ARGUMENT`; a `valid_time`
before the entity's `valid_from` is `INVALID_ARGUMENT` (same
before-entity-creation family as the write tools above); a nonexistent
entity is `NOT_FOUND`.

Verifying the round trip:

```jsonc
// tools/call -> "get_node_at_time"   (before T: still true)
{ "node_id": 7, "valid_time": "2025-01-01T00:00:00Z" }
// -> { "node": { "id": 7, ... }, ... }

// tools/call -> "get_node_at_time"   (at/after T: no longer true)
{ "node_id": 7, "valid_time": "2026-06-01T00:00:00Z" }
// -> { "error": { "code": "NOT_FOUND", ... } }

// tools/call -> "get_node_history"   (zero version loss; the closed
// interval is visible as a distinct historical state)
{ "node_id": 7 }
```

## Point-in-time (AS OF) graph traversal

`traverse` accepts optional `as_of_valid_time` / `as_of_transaction_time`
fields (same formats as every other MCP temporal field), independently
settable, so an LLM can explore *relationships* as they existed at a past
bi-temporal instant in a single call instead of stitching together
`get_node_at_time`/`get_edge_at_time` lookups edge-by-edge. Omitting both
reproduces today's current-state traversal exactly.

**Example:** Alice and Bob became connected on 2021-03-01, backdated when
recorded via `create_edge`'s `valid_time` (see above). An LLM later asks for
Alice's `KNOWS` network as of last year:

```jsonc
// tools/call -> "traverse"
{
  "start_node_id": 7,
  "edge_label": "KNOWS",
  "direction": "outgoing",
  "depth": 1,
  "as_of_valid_time": "2025-07-06T00:00:00Z"
}
// -> {
//      "results": [ { "node": { "id": 8, "label": "Person", "properties": {"name": "Bob"} },
//                     "path": [7, 8], "depth": 1 } ],
//      "count": 1,
//      "as_of_valid_time": "2025-07-06T00:00:00Z",
//      "as_of_transaction_time": "<now, since only as_of_valid_time was supplied>"
//    }
```

Querying with `as_of_valid_time` set to a point *before* 2021-03-01 returns
`{"results": [], "count": 0}` -- the relationship, and Bob himself if he
didn't exist yet, are correctly excluded rather than silently falling back to
the current state. An edge created after the coordinate is excluded, and a
node no longer valid at the coordinate stops the traversal from continuing
past it (nothing reachable only through that node is reported).

**Recalling a since-deleted edge requires anchoring *both* dimensions before
the deletion.** `as_of_transaction_time` selects *which recorded version* of
the edge you see; `as_of_valid_time` is then checked against that version's
own valid-time interval. If Alice and Bob's edge above is later deleted for
real, the only version visible once `as_of_transaction_time` is at or after
that deletion is the tombstone -- and a tombstone has no valid-time interval
at all, so it can never match *any* `as_of_valid_time`, no matter how far in
the past. Concretely: supplying only `as_of_valid_time` (as the example
above does) lets `as_of_transaction_time` default to *now*, which is after
any real deletion -- so a since-deleted edge will **not** come back even for
an `as_of_valid_time` that falls squarely between its creation and
retirement. To see the relationship "as it was known before the deletion,"
also supply `as_of_transaction_time` anchored to a point before the deletion
was committed.

As with every other `as_of_*` field, an unparseable timestamp
returns a structured error instead of silently traversing current state:

```jsonc
{ "error": { "code": "INVALID_ARGUMENT", "retriable": false,
             "message": "Invalid as_of_valid_time: Invalid timestamp format: 'not-a-timestamp'. ..." } }
```

`MAX_TRAVERSAL_DEPTH` and `MAX_RESULT_LIMIT` apply identically whether or not
a temporal coordinate is supplied.

## Point-in-time (AS OF) node find by label and property

`find_nodes_at_time` resolves a real-world identifier to an entity's state at
a past bi-temporal point **without a prior `NodeId`** -- the entry-point
resolver the AS OF traversal above assumes the caller already has. Where
`list_nodes` answers "who is named Alice *now*?" and `get_node_at_time`
answers "what did node 42 look like at T?", this tool answers *"the Person
named Alice, as she was at T"* in one call (Issue #3236).

Parameters:

- `label` (**required**) -- the node label to match.
- `property_key` + `property_value` (optional, **both-or-neither**, mirroring
  `list_nodes`) -- exact-match property filter. Omit both for a label-only
  AS OF scan.
- `valid_time` (**required**) -- ISO 8601 / RFC 3339 or microseconds since
  epoch, like every other MCP temporal field.
- `transaction_time` (optional) -- defaults to **now**.
- `limit` / `offset` -- same pagination and `MAX_RESULT_LIMIT` /
  `MAX_PAGINATION_OFFSET` clamps as `list_nodes`; results are sorted by node
  id, so pages are stable.
- `include_vectors` -- vector properties are elided by default, as elsewhere.

Each returned node is **reconstructed as it existed at
`(valid_time, transaction_time)`** -- not its current state -- from the
historical version visible at that coordinate. Nodes that did not exist at
the queried point, or whose property value did not hold there, are excluded:
a node whose `name` became "Alice" only after T is not returned for a query
at T. With both dimensions at the current time, the result set equals the
current-state `list_nodes` property lookup **for nodes whose valid interval
has begun** -- the one divergence is future-dated facts: a node created with
a `valid_from` in the future (Issue #3221) is already present in current
state (so `list_nodes` returns it) but is not yet visible at `(now, now)` in
the bi-temporal view, so this tool excludes it until its valid time arrives.

```jsonc
// tools/call -> "find_nodes_at_time"
{
  "label": "Person",
  "property_key": "name",
  "property_value": "Alice",
  "valid_time": "2024-01-01T00:00:00Z",
  "transaction_time": "2024-01-01T00:00:00Z"
}
// -> {
//      "nodes": [ { "id": 7, "label": "Person",
//                   "properties": {"name": "Alice", "title": "Engineer"} } ],
//      "count": 1,
//      "offset": 0,
//      "limit": 100,
//      "sampled": false,  // true if the candidate scan was capped (see below)
//      "valid_time": "2024-01-01T00:00:00.000000Z",       // resolved coordinate,
//      "transaction_time": "2024-01-01T00:00:00.000000Z", // echoed as RFC 3339
//      "has_more": false,
//      "total_matching": 1
//    }
```

The response always echoes the **resolved** coordinate it was answered at --
an omitted `transaction_time` comes back as the concrete "now" it resolved
to, so the answer is reproducible later.

**Recalling superseded or deleted states requires anchoring *both*
dimensions**, exactly as with AS OF traversal above: a later update (or
delete) closes the previous version's *transaction* interval, so with
`transaction_time` defaulted to now only the latest recorded version is
visible. If Alice was renamed to "Alicia" yesterday, finding her as "Alice"
requires both `valid_time` *and* `transaction_time` anchored before the
rename; supplying only a past `valid_time` asks "using everything recorded so
far, who was named Alice at that instant?" -- and the current record says she
was already on her way to being Alicia. The same holds for since-deleted
nodes: this tool *does* find nodes that no longer exist in current state
(they are enumerated from history, not the live index), but only at a
`transaction_time` before the deletion was committed.

Validation errors are structured, consistent with `list_nodes`:

```jsonc
// property_key without property_value (or vice versa)
{ "error": { "code": "INVALID_ARGUMENT", "retriable": false,
             "message": "Both 'property_key' and 'property_value' are required together" } }
// unparseable/empty valid_time
{ "error": { "code": "INVALID_ARGUMENT", "retriable": false,
             "message": "Invalid valid_time: Invalid timestamp format: 'not-a-timestamp'. ..." } }
```

Performance note (v1): the tool scans every node that has ever had a version
recorded (the same candidate enumeration bi-temporal `get_schema` uses,
**capped at the same configurable limit** -- `max_schema_as_of_entities`,
default 50,000), resolving each candidate's version at the queried coordinate
and reconstructing properties only for candidates whose at-time label
matches -- complete, including deleted nodes, but a scan. When the cap is
hit, the lowest `cap` node ids are kept (a deterministic subset, so
pagination stays stable) and the response sets `sampled: true`, exactly as
`get_schema`'s AS OF form does; `total_matching` and `has_more` are then
honest only about the **sampled candidate set**, so a `sampled: true`
response may be missing matches with higher node ids. A dedicated temporal
label index is a deliberate follow-up if this misses its latency target at
scale. The edge equivalent (`find_edges_at_time`) is a planned fast-follow.

## Atomic multi-write batches (`apply_batch`)

Building an entity-with-relationships subgraph through the single-op tools
takes one call — one transaction — per write: if the third call fails, the
first two are already committed, leaving a half-built graph with no rollback.
`apply_batch` (Issue #3231) submits an **ordered** array of write operations
that commit **all-or-nothing** in one call, where later operations reference
nodes created earlier in the same batch via symbolic local refs (the
Datomic-tempid / XTDB-`submit-tx` pattern). The whole batch rides one
`WriteTransaction`: one WAL batch append, one GroupCommit fsync — commit
latency stays within the single-transaction envelope no matter how many
operations the batch carries.

### Request shape

```jsonc
{
  "operations": [
    {"op": "create_node", "label": "Person", "ref": "alice",
     "properties": {"name": "Alice"}},
    {"op": "create_node", "label": "Person", "ref": "bob",
     "properties": {"name": "Bob"}, "valid_time": "2024-01-15T10:00:00Z"},
    {"op": "create_edge", "source_id": "$alice", "target_id": "$bob",
     "label": "KNOWS", "properties": {"since": 2024}}
  ]
}
```

Supported `op` values: `create_node`, `create_edge`, `update_node`,
`update_edge`, `delete_node`, `delete_edge`, and `compare_and_set_node`. Each
mirrors its single-op tool's fields, including the optional #3221 `valid_time`
(ISO 8601 or microseconds since epoch) and the optional #3224 `provenance`
bundle on creates/updates. `compare_and_set_node` is a version-precondition
CAS on a committed node (full-replace property map + `expected_version`): if the
node's committed head has moved off `expected_version`, the CAS fails at the
commit guard and — like any batch failure — aborts the **whole** batch → zero
writes, so a fenced step-record batch never lands a partial write.

**Local refs.** A `create_node` may carry a `ref` alias (unique within the
batch, must not start with `$`, must not be purely numeric). Later
`create_edge` operations may then use `"$alias"` — or the positional form
`"$<index>"` naming the create_node op at that array index — anywhere a node
id is accepted **as an edge endpoint**, freely mixed with committed integer
ids. A **forward reference** (naming a node only created later in the array)
is rejected, as are unknown refs and duplicate aliases — all statically,
before any transaction opens.

### Atomicity contract

If **any** operation fails — malformed op, unresolved ref, nonexistent
target, constraint violation, detach refusal, commit conflict — **none** of
the batch's writes take effect: for operation-time failures the
transaction's buffer is rolled back before anything is applied or
WAL-logged, and commit-phase failures (conflicts, constraint violations)
abort the transaction as a whole. Atomicity is guaranteed for **every
acknowledged outcome** (any success or error response the caller receives)
and for **all non-crash failure modes**. Across a crash, recovery replays
a batch whole or not at all: the WAL frames each transaction
(`BeginTx`/`CommitTx`, issue #3413), and recovery discards a frame whose
`CommitTx` did not reach disk.

If the commit step or the apply fails after the WAL append, the engine writes
an `AbortTx` record (issue #3799). When that record is durable, recovery does
not replay the batch. A WAL error states the outcome: "Transaction aborted",
or "durability status is UNKNOWN" (the batch can still replay as a whole). A
failed flush wait always gives UNKNOWN, because other transactions can already
depend on the writes. Other error types do not state the outcome. After a
failed apply, live reads can see part of the batch, and later writes refuse
with `FAILED_PRECONDITION` until you reopen the database.

Separately, readers using non-snapshot read paths can briefly
observe a commit in progress mid-apply — also pre-existing behavior for
all multi-op transactions, not specific to `apply_batch`. The error
response reports the failing operation:

```jsonc
{ "error": {
    "code": "NOT_FOUND", "retriable": false,
    "message": "Node not found: NodeId(999999)",
    "details": { "failed_op_index": 2 } } }
```

`details.failed_op_index` is present on every **per-operation**
`apply_batch` error: the offending array index for per-op failures, or JSON
`null` for whole-batch failures that have no attributable op (a commit-phase
write-write `CONFLICT`, which is `retriable: true` — the whole batch is safe
to resubmit because nothing committed — and the over-cap rejection). A
top-level malformed-request error (arguments that don't parse as an
`operations` array at all) has no op to attribute and carries no
`failed_op_index`. A unique-constraint violation is
`CONSTRAINT_VIOLATION` with the usual `label`/`property`/`value`/
`existing_node_id` details. An over-cap batch is rejected up front with the
limit echoed (#3226 convention):
`details: {limit: 1000, submitted: 1042, failed_op_index: null}`.
The cap defaults to 1000 operations and is tunable via
`AletheiaMcpServer::with_max_batch_operations`.

`delete_node` inside a batch honors the #3209 safe-by-default DETACH
contract — against committed **and** batch-created edges (the handler keeps
a batch-local adjacency ledger, since committed-state adjacency cannot see
uncommitted edges). Deleting a node that still has connected edges at that
point in the batch is refused (`FAILED_PRECONDITION`,
`details.connected_edges` counting distinct edges — a self-loop counts once —
plus `failed_op_index`) unless the op passes `detach: true`, in which case
committed edges are cascade-deleted and batch-created edges touching the
node are removed too. Edges the batch already deleted no longer count.
`valid_time` is not supported together with `detach: true` (same rule as the
single-op tool), rejected per-op. Note one counting divergence: `apply_batch`
counts **distinct** edges (a self-loop counts once), while the single-op
`delete_node` tool's committed-state count tallies both adjacency directions
(a self-loop counts as 2) — convergence is tracked in issue #3416. As with
the single-op tools, a residual snapshot-isolation write-skew remains: a
concurrent transaction committing an edge to a node this batch deletes can
still orphan that edge despite the pre-delete count (also issue #3416).

### Success response

```jsonc
{
  "success": true,
  "operation_count": 3,
  "results": [                      // per-op results, in input order
    {"op": "create_node", "index": 0, "ref": "alice", "node_id": 7, "version_id": 12},
    {"op": "create_node", "index": 1, "ref": "bob",   "node_id": 8, "version_id": 13},
    {"op": "create_edge", "index": 2, "edge_id": 3, "version_id": 14,
     "source_id": 7, "target_id": 8}
  ],
  "ref_map": { "alice": 7, "bob": 8 }  // every alias -> committed real id
}
```

`update_node`/`update_edge` results carry the entity id and the new
`version_id`; `delete_node` results carry `detached` and `edges_removed`
(committed edges cascaded plus batch-created edges removed). A batch-created
edge that a later `delete_node` + `detach: true` removes is reported with
`edge_id: null`, `version_id: null`, and `removed_by_delete_at_index` — see
the last v1 limitation below.

### v1 limitations

- **No update/delete of batch-created entities**: refs are accepted only as
  edge endpoints. `update_node`/`delete_node` targeting `"$alias"` is
  rejected with a clear error (`INVALID_ARGUMENT` + `failed_op_index`) —
  read-your-writes inside an uncommitted batch is out of scope for #3231;
  commit the create first, then modify it in a follow-up call.
- **One write per committed entity per batch**: a second `update`/`delete`
  aimed at the same node/edge id is rejected (the second op would act on a
  stale read of the pre-batch state); `details` names both op indices.
- **Deletes carry no `version_id`**: tombstone versions are allocated inside
  the commit path and are not surfaced by the transaction API.
- **Batch-created edges removed by a later detach delete leave no trace**:
  such an edge is elided from the transaction entirely (never allocated,
  never written to history) — the committed record equals the batch's atomic
  net effect. Its per-op result says so via `removed_by_delete_at_index`.
  Because elision writes no history, a to-be-elided `create_edge` carrying an
  **explicit `valid_time`** is rejected up front (`INVALID_ARGUMENT` with
  `failed_op_index` = the create's index and `removed_by_delete_at_index` =
  the delete's index): silently eliding a backdated fact would erase history
  that single-op sequencing (create, commit, then delete) preserves — drop
  the create from the batch, or commit it in a separate call before the
  delete.
- An **empty** `operations` array is a harmless, idempotent no-op success
  (`results: []`, `ref_map: {}`).
- Updating an edge and then detach-deleting one of its endpoint nodes in the
  same batch is refused with both op indices (the cascade would silently
  discard the update).

## Structured error codes and the retriable contract

Every MCP tool error — across **all** tools, not just `query` — is a JSON
object of this shape (Issue #3234):

```json
{
  "error": {
    "code": "FAILED_PRECONDITION",
    "message": "Node 7 has 2 connected edge(s); refusing to delete. ...",
    "retriable": false,
    "details": { "node_id": 7, "connected_edges": 2, "detach_required": true }
  }
}
```

For a database error, `code` and `retriable` come from one table,
`Error::classify` in `src/core/error_code.rs`. The HTTP `/query` path and the
Python SDK (`e.code`, `e.retriable`) use it too (Issue #3899).

- **`code`** is drawn from a small, stable enum (below). Branch on `code`,
  never on `message` — the free text may be reworded; the codes never change
  meaning or spelling.
- **`message`** preserves the human-readable text that older releases
  returned as the entire `error` value (the change is additive — nothing is
  lost).
- **`retriable`** is the server's advisory classification: `true` **only**
  for transient failure classes (timeouts, clock skew, serialization/write
  conflicts) where an identical retry can succeed. It is always `false` for
  caller-fault classes — retrying the same not-found lookup or malformed
  argument cannot succeed. The client owns the retry loop (backoff, attempt
  caps); the server never retries on its behalf.
- **`details`** is optional structured metadata for specific codes, e.g. the
  DETACH-delete refusal's `connected_edges` or a unique-constraint
  violation's `existing_node_id`. When absent it is omitted entirely — never
  `null`.

### The code enum

| Code | Meaning | `retriable` | What the caller should do |
|------|---------|-------------|---------------------------|
| `NOT_FOUND` | Entity doesn't exist, or didn't exist at the requested bi-temporal coordinate; also an unknown tool name | `false` | Re-check the ID / coordinate or the tool name, or surface to the user |
| `INVALID_ARGUMENT` | Malformed arguments: bad JSON, out-of-range ID, unparseable timestamp, invalid query text, inconsistent parameter combination, unsupported constraint key type | `false` | Fix the arguments and re-issue |
| `CONSTRAINT_VIOLATION` | A declared uniqueness constraint rejected the write (`details` carries `label`, `property`, `value`, `existing_node_id`) | `false` | Use the existing entity or change the value |
| `FAILED_PRECONDITION` | Valid request, wrong system state: vector index not enabled, node still has connected edges without `detach: true`, referenced edge endpoint missing, enabling a unique constraint over already-existing duplicate values, feature not compiled in, a transaction whose WAL frame (its ops plus 2 markers) is larger than one stripe ring (Issue #3800, `details.current`, `details.limit`) | `false` | Change the state (enable the index, pass `detach`, create the endpoint, dedupe the data, split the batch), then re-issue |
| `CONFLICT` | Concurrency conflict: serialization failure, write-write conflict, aborted transaction | usually `true` | Retry the operation (a duplicate-ID conflict is the exception: `retriable: false`) |
| `UNAVAILABLE` | Transient condition: engine-internal query timeout, clock skew, and other clock-related hiccups (non-monotonic transaction time, logical counter overflow), a resource-limited tool at its in-flight-worker cap (Issue #3368, `details.max_in_flight_queries`), or WAL backpressure: a stripe ring buffer stayed full (Issue #3800, `details.waited_ms`, `details.stripe`; with an unhealthy flusher it is `INTERNAL` instead) | `true` | Retry, ideally with backoff |
| `INTERNAL` | Unexpected internal failure: I/O, corruption, poisoned lock | `false` | Report; do not blind-retry |
| `UNAUTHENTICATED` | No valid session credential in `required` auth mode (Issue #3350) — missing, unknown, or revoked; deliberately indistinguishable, and returned for *every* tool including unknown tool names (no inventory leak). Never carries `details`, never echoes the credential | `false` | Supply a valid `ALETHEIADB_MCP_API_KEY` (or bootstrap key) and restart the session; retrying with the same credential cannot succeed |
| `PERMISSION_DENIED` | Authenticated, but the principal's role does not allow the tool's access class (Issue #3350). `details` carries `required_class` and `principal_role` | `false` | Use a credential whose role allows the class (see [docs/guides/access-control-matrix.md](access-control-matrix.md)); do not retry with the same key |
| `RESOURCE_EXHAUSTED` | A per-query resource limit was exceeded on the `query` tool or a wrapped read tool (`traverse`, `hybrid_query`, `find_similar`, `get_node_at_time`, `get_edge_at_time`, `find_nodes_at_time`) (Issue #3368): the wall-clock timeout elapsed, the result exceeded the response-byte cap, or (when an operator opts into the default-off memory budget) the estimated working-memory proxy exceeded it. `details` carries `dimension` (`wall_clock_timeout`/`result_bytes`/`memory_bytes`), `limit`, and (for byte/memory caps) `consumed` | timeout: `true` (read-only, so a tightened retry is sound); byte/memory cap: `false` | Narrow the request (smaller depth/`LIMIT`/`top_k`/time window, fewer returned properties) or, on the `query` tool, raise the matching `limits.*` override (up to the operator ceiling) |

Codes may be **added** over time; existing codes never change. Treat an
unrecognized code as non-retriable. `UNAUTHENTICATED` and
`PERMISSION_DENIED` (Issue #3350) extend the original #3234 enum
**additively** — pre-#3350 consumers that treat unknown codes as
non-retriable already handle them correctly. Setup for authenticated
deployments is covered in the
[security quickstart](security-quickstart.md).

### Errors the HTTP framework answers (Issue #3915)

Some HTTP requests are answered by the web framework (autumn-web / axum)
before an AletheiaDB handler runs. On both HTTP servers (the legacy
`aletheia-server` and the `aletheia-daemon`) these use the same envelope,
with the HTTP status kept and the framework's reason as `message`:

| Situation | Status | `code` | `retriable` | `details` |
|-----------|--------|--------|-------------|-----------|
| Unknown route | 404 | `NOT_FOUND` | `false` | — |
| Wrong HTTP method | 405 | `INVALID_ARGUMENT` | `false` | `allowed_methods`, when the response names them |
| Body is not JSON, has the wrong shape, or the wrong `Content-Type`; bad `Host` header | 400 / 422 / 415 | `INVALID_ARGUMENT` | `false` | — (`message` names the problem, e.g. the missing field) |
| Body larger than the configured cap | 413 | `RESOURCE_EXHAUSTED` | `false` | `reason: "request_body_too_large"`, `limit_bytes` |
| Rate limit (when enabled) | 429 | `RESOURCE_EXHAUSTED` | `true` | `reason: "rate_limit"`, `retry_after_secs` |
| Request deadline or load shedding | 503 | `UNAVAILABLE` | `true` | — |
| Any other framework 5xx | 500 | `INTERNAL` | `false` | — (`message` is always `internal server error`) |

The framework's headers stay on the response: `Retry-After` and
`X-RateLimit-Limit` / `-Remaining` / `-Reset` on a 429, `Allow` on a 405, and
`X-Request-Id`. Before #3915 these responses were `application/problem+json`,
`text/plain`, or empty.

Every failed `tools/call` has `isError: true`, on the stdio server and on the
daemon's `/mcp` endpoint. On the daemon, the text of the result depends on the
HTTP status of the tool's REST route:

- **200** (most tool failures, such as `NOT_FOUND`): the text is the envelope,
  as on stdio.
- **An error status** (such as a rate limit or a resource limit): the text is
  `handler returned HTTP <status>: ` and then the envelope. A rate-limited call
  carries `RESOURCE_EXHAUSTED` with `retriable: true`. A JSON-RPC client never
  sees the HTTP 429 itself.

### Recovery loop example (LLM-style)

An agent driving AletheiaDB branches on `code` — zero substring matching:

```jsonc
// 1. tools/call -> "delete_node" { "node_id": 7 }
// -> { "error": { "code": "FAILED_PRECONDITION", "retriable": false,
//                 "message": "Node 7 has 2 connected edge(s); refusing to delete. ...",
//                 "details": { "node_id": 7, "connected_edges": 2, "detach_required": true } },
//      "node_id": 7, "connected_edges": 2, "detach_required": true, "success": false }

// 2. code == "FAILED_PRECONDITION" and details.detach_required
//    -> repair the call, don't retry blindly:
// tools/call -> "delete_node" { "node_id": 7, "detach": true }
// -> { "success": true, "deleted_node_id": 7, "detached": true, "edges_removed": 2 }
```

The general loop: `retriable: true` → retry with backoff (bounded attempts);
`INVALID_ARGUMENT` / `FAILED_PRECONDITION` / `CONSTRAINT_VIOLATION` → repair
the request using `message` + `details`, then re-issue; `NOT_FOUND` /
`INTERNAL` → escalate to the user.

Legacy top-level fields that predate this contract (the DETACH refusal's
`connected_edges` / `detach_required`, the unique-violation's
`constraint_violation` / `existing_node_id`) remain present alongside
`error.details`, so pre-#3234 consumers keep working.

## Per-query resource limits (Issue #3368)

A single pathological `query` — an unbounded variable-depth traversal, an
accidental cross product, a temporal scan across a million versions — can
starve every other concurrent agent. The `query` tool enforces three per-call
resource limits so a runaway query fails predictably instead of hurting its
neighbors, and returns a **structured, self-correctable** error.

Each dimension has a **server default**, an operator **hard ceiling**, and an
optional **per-call override** (supplied under `limits`) that may tighten below
the default but is rejected if it exceeds the ceiling:

```jsonc
// tools/call -> "query"
{
  "language": "cypher",
  "query": "MATCH (n:Person)-[:KNOWS*1..5]->(m) RETURN m",
  "limits": {
    "timeout_ms": 2000,          // wall-clock budget for this call
    "max_result_rows": 500,      // truncates with truncated:true past this
    "max_response_bytes": 262144 // fail-closed cap on the serialized response
  }
}
```

`0` on any override means *unlimited* — but only under an unbounded ceiling; a
`0` under a finite operator ceiling is rejected (a caller cannot disable a limit
the operator set). Omitting `limits` entirely uses the server defaults, and with
default (generous) limits the response is byte-identical to pre-#3368 behavior.

### What each breach returns

| Dimension | Over-limit outcome | `code` | `retriable` | `details` |
|-----------|--------------------|--------|-------------|-----------|
| Wall-clock timeout | Query terminated, structured error | `RESOURCE_EXHAUSTED` (kind `runtime_error`) | `true` — the tool is read-only, so a tightened retry is sound | `{dimension:"wall_clock_timeout", limit}` |
| Result rows | **Success**, truncated to the cap and flagged | *(none — success)* | n/a | response carries `truncated: true` (the #3226 completeness signal) |
| Result bytes | Response rejected, structured error | `RESOURCE_EXHAUSTED` (kind `runtime_error`) | `false` — the same query yields the same oversized result | `{dimension:"result_bytes", limit, consumed}` |
| Over-ceiling override | Rejected before any execution | `INVALID_ARGUMENT` (kind `invalid_params`) | `false` | `{dimension, requested, ceiling}` |
| In-flight cap reached | Rejected before taking a worker | `UNAVAILABLE` (kind `runtime_error`) | `true` — transient load; back off and retry | `{reason:"in_flight_query_cap", max_in_flight_queries}` |
| Worker died (panic) | Structured error (never a timeout) | `INTERNAL` (kind `runtime_error`) | `false` — a deterministic panic won't fix itself on retry | *(none)* |

**Two distinct timeout `code`s.** The *wall-clock-limit* timeout above — the
`query` tool's own deadline elapsing on the raced worker — is
`RESOURCE_EXHAUSTED`. An *engine-internal* `QueryError::Timeout` bubbled up from
the executor maps to `UNAVAILABLE` instead. Both are `retriable: true`, but they
carry different `code`s (and the former alone carries
`details.dimension = "wall_clock_timeout"`), so branch on `details` when you need
to tell them apart.

Row-cap overflow degrades to a **disclosed truncation** (never a silent drop);
the timeout and byte cap **fail closed** with an error. The read-only guard runs
*before* execution, so a query terminated by the timeout can never leave a
partial write. Timeout enforcement bounds the caller's wait via a thread-race;
the underlying computation is not force-cancelled (it runs to completion and is
discarded), mirroring the HTTP `/query` surface — engine-level cooperative
cancellation is a separate query-executor concern.

### Bounded in-flight workers (DoS guard)

Because a timed query runs on a **detached, non-cancellable** worker thread, a
caller sending tiny `timeout_ms` overrides — or simply hammering the documented
retriable-timeout retry loop — could otherwise pile up thousands of still-running
expensive queries and exhaust threads/CPU/memory. The server caps the number of
`query` calls concurrently occupying a worker
(`QueryLimitsConfig::max_in_flight_queries`, **default 64**, `0` = unbounded;
configured on the same `AletheiaMcpServer::with_query_limits(...)` path as the
other limits). At the cap a new timed query is **rejected up front** with a
retriable `UNAVAILABLE` error (`details.max_in_flight_queries`) instead of
starting another worker. A worker holds its slot until its query ends — even
after the caller has timed out and discarded it — so a discarded-but-still-running
query keeps occupying capacity until it actually finishes. The inline
unlimited-timeout path (`timeout_ms == 0`) uses no worker and is therefore
unguarded. (The already-merged HTTP `/query` path (#3446) shares the same
unbounded-worker weakness; adding an equivalent cap there is a parity follow-up.)
A worker that **panics** mid-computation is reported as a non-retriable
`INTERNAL` error (never a retriable timeout), so a deterministic panic can't
become an invisible, infinitely-retriable "timeout".

Workers are reused (Issue #4104,
[ADR-0081](../adr/0081-mcp-read-worker-pool.md)). Each server keeps a pool of
threads: a finished worker takes the next timed call, and a worker that is idle
for 10 seconds ends. The in-flight cap also bounds the pool, so the default cap
allows at most 64 worker threads.

### LLM self-correction path

The error payload contains everything an agent needs to shrink the query and
succeed within the same session — no human help, no substring matching:

```jsonc
// 1. query { "query": "MATCH (n)-[:KNOWS*1..8]->(m) RETURN m", "limits": {"timeout_ms": 1000} }
// -> { "error": { "code": "RESOURCE_EXHAUSTED", "retriable": true,
//                 "details": { "dimension": "wall_clock_timeout", "limit": 1000 } } }
// Agent reads details.dimension == wall_clock_timeout -> narrow the traversal depth:
// 2. query { "query": "MATCH (n)-[:KNOWS*1..3]->(m) RETURN m", "limits": {"timeout_ms": 1000} }
// -> success.

// A byte-cap breach names the consumed size so the agent can shrink deterministically:
// -> { "error": { "code": "RESOURCE_EXHAUSTED", "retriable": false,
//                 "details": { "dimension": "result_bytes", "limit": 262144, "consumed": 900000 } } }
// Agent adds a smaller LIMIT (or raises limits.max_response_bytes toward the ceiling) and re-issues.
```

### Composition with token budgets (#3353) and cursors (#3360)

The **protective** result-byte cap here and the **ergonomic** #3353
`max_response_tokens` / `max_response_bytes` budget compose without
double-truncation: the operator byte cap is enforced first (inside the tool), so
a breach fails closed as `RESOURCE_EXHAUSTED` and the budget shaper passes that
error through untouched — a generous token budget can never mask the protective
limit. A response *within* the byte cap is then shaped by the caller's token
budget along the #3353 disclosed ladder as usual. On a cursor page of `query`,
both limits apply to that page. A cursor page always has room for one row: a
smaller budget gets the too-small error, with the budget to use instead.

### Extended to the read tools (Issue #3368 residue)

The same wall-clock-timeout and result-byte-cap enforcement now also governs six
non-`query` read tools: **`traverse`**, **`hybrid_query`**, **`find_similar`**,
**`get_node_at_time`**, **`get_edge_at_time`**, and **`find_nodes_at_time`**. A
covered tool is wrapped at the dispatch seam and reuses the `query`-tool
machinery — the timeout thread-race, the bounded in-flight-worker DoS guard, and
the shared termination counters — so a runaway multi-hop traversal or a huge
similarity page fails predictably rather than starving neighbors. The two breach
`code`s (`RESOURCE_EXHAUSTED`), `retriable` flags (`wall_clock_timeout` → `true`,
`result_bytes` → `false`), and `details.dimension` match the `query` tool's.

**The error envelope is tool-agnostic, however.** These six tools are not a
query language, so — unlike the `query` tool's builders — the wrapped emitters
produce the plain #3234 envelope
(`{"error":{"code","message","retriable","details"}}`) with **no** `kind` field
and **no** `language` field, and their remediation is tool-neutral: it never
tells the caller to raise `limits.timeout_ms` / `limits.max_response_bytes`
(these tools have no per-call `limits` override in v1), only to narrow the
request (smaller depth/limit/`top_k`/time window) and retry. The `query` tool
keeps its own `kind:"runtime_error"` / `language` envelope, which is correct for
a query language.

Ordering is `cursor (#3360) → resource cap (#3368) → token budget (#3353)`: the
handler resolves its cursor page, the response-byte cap is applied, and a
*within-cap* response is then optionally shaped by the caller's `max_response_*`
budget along the #3353 disclosed ladder. Row-cap overflow on these tools is the
tool's own `limit` / `top_k` and stays a **disclosed truncation**
(`has_more`/`truncated`/`next_offset`), never a resource-limit termination —
there is deliberately no row-termination counter.

**v1 scope for these six tools (deliberate, honest):**

- **No per-call `limits` override.** They honor only the server defaults +
  ceilings; unlike the `query` tool there is no per-request `limits` object yet.
- **Post-hoc byte cap.** The cap is checked on the fully serialized response
  *after* the handler returns (the `query` tool's incremental row-by-row guard is
  not reused), so peak allocation for these tools is the full response, then
  rejected if over cap. Incremental enforcement here is a follow-up.
- **Non-cancellable timeout.** As with the `query` tool, the timed computation
  runs to completion on a detached worker and is discarded on timeout; true
  engine-level cooperative cancellation is out of scope (Lane-2).
- **Zero-overhead only when limits are disabled — not under the default
  config.** The inline fast path (no thread, no clone, no guard) runs **only when
  the effective timeout is `0`**, i.e. the `disabled()` config. Under the
  *default* config the effective timeout is 30_000 ms (not `0`), so each covered
  call takes the timeout-race worker path, exactly like the `query` tool. The
  **response/output is unchanged** under the default config, but it is **not**
  zero-overhead — every covered read, including cheap `get_node_at_time` / `get_edge_at_time`, is handed to a
  pooled worker thread and back. `benches/mcp_timed_reads.rs` measures that cost
  against the inline path.
- **Shared in-flight pool.** The `max_in_flight_queries` cap (default 64) is a
  **single shared pool** across the `query` tool and these six wrapped read
  tools. A flood of slow calls to any one of them can push the others to their
  shared cap and make them return the retriable, bounded `UNAVAILABLE`
  (`details.max_in_flight_queries`); a per-class sub-budget is a Lane-2
  follow-up.

### Coverage matrix

| Surface | Wall-clock timeout | Result-row cap | Result-byte cap | Override + operator ceiling |
|---------|--------------------|----------------|------------------|-----------------------------|
| MCP `query` tool | ✅ (thread-race, read-only) | ✅ truncate + disclose | ✅ fail-closed, incremental | ✅ `limits` |
| HTTP `/query` | ✅ (Issue #3446) | ✅ truncate/reject | ✅ | ✅ `limits` |
| MCP `traverse` / `hybrid_query` / `find_similar` / `get_node_at_time` / `get_edge_at_time` / `find_nodes_at_time` | ✅ (thread-race, read-only) | ✅ via `limit`/`top_k` (disclosed) | ✅ fail-closed, **post-hoc** (v1) | ⚠️ server defaults only — no per-call override yet (Lane-2) |
| Rust query builder | ✅ cooperative (engine guard) | ✅ `with_max_rows` | ✅ `with_memory_budget` | ✅ `with_timeout`/`with_max_rows`/`with_memory_budget` + `AletheiaDBConfig::query_limits` |

A **default-off memory-budget dimension** now also governs these read tools —
see [Memory-budget dimension](#memory-budget-dimension-issue-3368) below.

**Landed since this residue was written (engine lane, see
[query-resource-limits.md](query-resource-limits.md)):** true engine-level
cooperative cancellation (row-granular guard in the executor; the `query`-tool
worker now self-cancels near its deadline rather than only being raced), the
**Rust builder API** (`with_timeout`/`with_max_rows`/`with_memory_budget` +
`AletheiaDBConfig::query_limits`), a memory-budget dimension on the `query` tool
(default-off) with a benchmark-gated fast-path proof
(`benches/query_resource_limits.rs`) and a concurrency soak
(`tests/query_resource_limits_soak.rs`).

**Still deferred to Lane-2:** true engine-level
memory accounting (spill / per-operator budgets — the landed memory dimension is
a documented *proxy*, not true allocation accounting), a per-call
`max_query_memory_bytes` override on the read tools, HTTP
in-flight parity (#3446), and incremental (vs post-hoc) byte-cap enforcement for
these read tools. The **post-hoc** read-tool memory dimension described in this
residue covers only the wrapped read tools; the `query` tool instead gained a
**cooperative** engine memory budget (default-off) through the landed engine
lane, alongside its existing `timeout_ms`/`max_response_bytes` controls.

Over-limit terminations are counted per dimension in-process
(`AletheiaMcpServer::limit_termination_counts()`) **and surfaced through
`database_stats`** under a `resource_limits` block (see below). For the `query`
tool the response-byte cap is enforced **incrementally**: rows are serialized and
measured as they are appended, and the response fails closed as soon as the
running size provably exceeds the cap — so peak working memory stays ≈ the cap
rather than materializing the full (up to the row-count ceiling) result before
rejecting it. The row-count ceiling remains the independent bound on how many
rows are ever built. True engine-level **memory** accounting (spill, per-operator
budgets) is a separate query-executor follow-up.

### Memory-budget dimension (Issue #3368)

The third #3368 dimension — a per-query **memory budget** — is now enforced on
the wrapped read tools (`traverse`, `hybrid_query`, `find_similar`,
`get_node_at_time`, `get_edge_at_time`, `find_nodes_at_time`, and the enrolled
#2907 semantic-search analysis tools) as an additive, **default-off** control.
It is engaged only when an operator sets a non-zero
`QueryLimitsConfig::default_max_query_memory_bytes` (optionally bounded by the
`max_query_memory_bytes` ceiling) on the
`AletheiaMcpServer::with_query_limits(...)` path. Omitting it — including under
the default config — leaves the dimension unlimited, so **behavior is unchanged
unless you opt in**. There is no per-call `limits.max_query_memory_bytes`
override in v1 (server defaults only, mirroring the residue read tools), so no
tool input schema changes.

**What "working memory" means here — a documented proxy, not true accounting.**
Rust has no free per-task allocation accounting, so — exactly like the `result_bytes`
cap is honestly *post-hoc* — the memory dimension is a **documented proxy**:

```
estimated_working_bytes = serialized_response_len × MEMORY_WORKING_SET_EXPANSION
```

where `MEMORY_WORKING_SET_EXPANSION = 4`. The in-RAM materialized representation
that produced the response (parsed graph entities, `PropertyMap` hashmaps,
`Vec<f32>` embeddings, `String` keys, plus capacity slack and hashmap/enum
overhead) is empirically a small multiple of the compact serialized JSON that
leaves the dispatch seam; `4×` is the v1 estimate of that multiple. It is
**distinct from `result_bytes`**: that cap governs *wire/output* size (a
transport/context concern), while this dimension models *RAM working set* (a
resource-exhaustion concern); the two carry different `dimension` tokens and
different retriable semantics.

**The two caps are NOT independent — the memory control is often a dead no-op.**
Both `result_bytes` and this memory estimate are deterministic functions of the
*same* `serialized_response_len`, so they do not "breach independently": the
memory dimension can only ever bind when

```
max_query_memory_bytes  <  4 × max_response_bytes
```

If you leave a memory budget above `4×` the effective byte cap (and the default
byte cap is 8 MiB when engaged), the memory control **can never fire** — the
byte cap always trips first (it runs first in the pipeline; see the ordering
below). Set `max_query_memory_bytes` *below* `4 ×` your byte cap for it to be an
effective, distinct guard; otherwise you have set a memory guard that is
silently inert.

**Honest limitations** (mirroring how `result_bytes` is itself post-hoc):

- **A proxy, not measured allocation** — no per-task allocation accounting.
- **Post-hoc** on the fully serialized response (no early abort mid-evaluation —
  the computation runs to completion, then the estimate is rejected if over
  budget).
- **Fixed constant**, not response-shape adaptive.
- **It bounds output materialization, not scan/frontier working set — and so
  materially *under*-counts small-output/large-frontier tools.** Because the
  estimate is `4×` the *output* size, it does not see peak working set that
  never reaches the response: `find_similar` (k over ~1M vectors),
  `hybrid_query`, and the semantic scans can hold large HNSW candidate heaps and
  distance buffers while returning a tiny serialized result, so the proxy is
  **not** a conservative upper bound for those tools. It is a coarse guard on
  output materialization only; a scan/frontier-aware budget is a Lane-2
  follow-up.

**What a breach returns.** When `estimated_working_bytes` exceeds the configured
budget the response fails closed with the tool-agnostic #3234 envelope (no
`kind`, no `language`):

```jsonc
{ "error": {
    "code": "RESOURCE_EXHAUSTED",
    "message": "Tool 'traverse' estimated working memory of 40960 bytes exceeded the 8192-byte memory budget; narrow the request (smaller depth/limit/k) and retry.",
    "retriable": false,
    "details": { "dimension": "memory_bytes", "limit": 8192, "consumed": 40960 }
} }
```

It is `retriable: false` (caller-fault: the same request materializes the same
estimate, so the caller must narrow it — unlike a timeout). The ordering is
`cursor (#3360) → result-byte cap → memory budget → token budget (#3353)`; an
error from an earlier stage passes through untouched.

### Resource-limit counters in `database_stats`

`database_stats` (no arguments) additively carries a `resource_limits` block so
an operator or LLM can spot chronic offenders in one call:

```jsonc
{
  // ...current / historical / cold_storage / wal / chain...
  "resource_limits": {
    "timeout_terminations": 3,   // responses terminated by the wall-clock timeout
    "byte_cap_terminations": 1,  // responses rejected by the result-byte cap
    "memory_terminations": 0,    // responses rejected by the (default-off) memory budget
    "override_rejections": 0     // per-call `query` overrides rejected over a ceiling
  }
}
```

These are process-lifetime, cached atomic counters (O(1) reads; the underlying
`DatabaseStats` struct and storage layer are untouched). They cover both the
`query` tool and the six wrapped read tools. Row-cap breaches are **not** counted
(they self-disclose via `truncated`/`has_more`).

## Discovering the queryable temporal extent (`temporal_extent`)

Every `AS OF` field above shares a silent failure mode: an instant *before
the data begins* returns an empty result that is indistinguishable from "the
fact never existed." The `temporal_extent` tool (Issue #3238) closes that gap
by reporting, in one call, the calendar range the dataset actually covers, so
a caller can check "does this dataset even reach time T?" *before* issuing an
`AS OF` query. It is backed by the additive public API
`AletheiaDB::temporal_extent()` / `temporal_extent_by_label()`.

```jsonc
// tools/call -> "temporal_extent" (no required arguments)
{}
// -> {
//      "valid_time":       { "earliest": "2021-03-01T00:00:00.000000Z",
//                            "latest":   "2026-07-01T09:15:00.123456Z" },
//      "transaction_time": { "earliest": "2026-06-20T08:00:00.000000Z",
//                            "latest":   "2026-07-01T09:15:00.123456Z" }
//    }
```

Semantics (also stated in the tool's description so an LLM can interpret the
snapshot without reading source):

- **Extent, not current state.** Bounds cover recorded history — including
  expired/superseded versions and deletions — not just the current state. A
  fact written for 2019 and later corrected still counts toward
  `valid_time.earliest`. This is a calendar *range*; for counts/magnitude use
  `count_nodes` (a dedicated stats tool is tracked in issue #3222).
- **Open-interval convention.** `earliest` is the minimum interval start in
  that dimension. `latest` is the maximum of interval starts and *closed*
  interval ends; open-ended intervals (still-valid facts / still-current
  records) contribute only their start. `latest` is therefore the newest
  finite recorded event coordinate — never `+infinity`, and never the
  open-interval sentinel.
- **Empty database.** All four bounds come back as explicit `null` — never
  `0`/`1970-01-01` — so "no data" cannot be misread as "data since the epoch."

Pass `by_label: true` to additionally receive the same
`{valid_time, transaction_time}` bounds per node label (`node_labels`) and per
edge type (`edge_types`), so calibration can be scoped to exactly the labels a
query touches:

```jsonc
// tools/call -> "temporal_extent"
{ "by_label": true }
// -> {
//      "valid_time": { ... }, "transaction_time": { ... },
//      "node_labels": [
//        { "label": "Company", "valid_time": { ... }, "transaction_time": { ... } },
//        { "label": "Person",  "valid_time": { ... }, "transaction_time": { ... } }
//      ],
//      "edge_types": [
//        { "edge_type": "WORKS_AT", "valid_time": { ... }, "transaction_time": { ... } }
//      ]
//    }
```

The overall bounds are read in O(1) from an aggregate the temporal indexes
maintain at write time; bounds only ever widen while the server runs, so a
caller can cache the result for the duration of a session. The per-label
breakdown is folded from the version history, in memory and on disk.

**Coverage (cold storage + restarts).** Overall bounds cover all history
recorded during the **current process lifetime**, plus the hot-tier history
restored at startup, plus history migrated to the cold tier — including
across restarts (Issue #3389). The cold store persists its min/max extent
bounds per dimension in metadata (maintained incrementally as versions
migrate), and those bounds are merged back into the extent aggregate at
startup, so a fact migrated to cold before a restart still bounds the extent.
The **per-label breakdown** covers both tiers too: with `by_label: true`, the
call also reads the versions on disk, so it takes longer the more history is
there. Bounds never shrink. One narrow gap: bounds are **not** backfilled for a cold file created
by a pre-#3389 binary that already held versions — such pre-existing cold
history is captured only from the first new write onward, so the extent can
under-report (never over-report) until those versions are re-touched.

**Calibration pattern:** if `temporal_extent` reports
`valid_time.earliest = 2021-03-01`, an `AS OF '2019-01-01'` query is
guaranteed to be out of recorded range — its empty result means "before our
records begin," not "nothing existed." Rerun the query at an instant inside
the extent (or report the range mismatch) instead of concluding absence.

## Database stats and storage-tier health (`database_stats`)

*(Issue #3222)* The `database_stats` tool takes **no arguments** and returns a
holistic snapshot of dataset size, bi-temporal depth, storage-tier
distribution, and WAL state in a single call. Use it to orient yourself before
querying ("how big is this dataset? is there history to time-travel through?
is cold migration even on?") instead of stitching together `count_nodes` +
`count_edges` — which cannot reveal version depth, tier distribution, or WAL
state at all. It is backed by the public Rust API `AletheiaDB::stats()`, which
returns the same data as a serializable `DatabaseStats`; the MCP handler only
serializes that snapshot.

### Response shape

```jsonc
{
  "current": {                    // current-state (hot, in-RAM) graph size
    "node_count": 10000,
    "edge_count": 50000
  },
  "historical": {                 // bi-temporal depth of the in-RAM store
    "total_node_versions": 12500, // node states retained in RAM (versions
                                  // migrated to the cold tier are counted
                                  // under cold_storage, not here)
    "total_edge_versions": 50000,
    "unique_nodes": 10000,        // distinct nodes with any history
    "unique_edges": 50000,
    "anchor_count": 11000,        // full property snapshots (node + edge)
    "delta_count": 51500,         // change-only versions (node + edge)
    "node_anchor_count": 10500,   // per-entity-type breakdowns of the above
    "node_delta_count": 2000,
    "edge_anchor_count": 500,
    "edge_delta_count": 49500,
    "compression_ratio": 0.176    // anchors / total versions; LOWER = better
  },
  "cold_storage": {               // disk tier; see "disabled tiers" below
    "enabled": true,
    "node_versions_stored": 800,  // versions on disk (persists across restarts)
    "edge_versions_stored": 3200,
    "compression_ratio": 3.8,     // raw/compressed bytes written since this
                                  // process opened the DB; HIGHER = better
    "tier_access": {              // where historical reads were served from,
                                  // counted since this process opened the DB
      "hot_hits": 90210,
      "warm_hits": 4310,
      "cold_hits": 122,
      "misses": 0
    }
  },
  "wal": {
    "enabled": true,              // always true in current builds
    "durability_mode": "group_commit", // synchronous | async | group_commit | async_batched
    "current_lsn": 62501,         // NEXT LSN to be allocated
    "total_appends": 62500,
    "healthy": true               // false = outstanding WAL flush errors OR a
                                  // stale flusher heartbeat (Issue #3798)
  }
}
```

`wal.healthy` covers two independent failure classes. Outstanding flush errors
are the historical meaning. Since Issue #3798 it *also* reports `false` when
the background flush thread's heartbeat has gone **stale** — a flusher that
died or wedged raises no error at all, it just stops draining, so error
counters alone can never see it. Staleness is judged against
`max(10 × flush_interval, 5s)` on a monotonic clock. This dimension applies
only to the flusher-backed durability modes; `Synchronous` flushes inline on
the write path, has no heartbeat that *could* advance, and is therefore never
judged stale. See [../WAL.md](../WAL.md#stall-diagnosability-issue-3798).

The cold-tier version counts are seeded from the persisted tables when the
database is opened (an O(1) metadata read), so a restarted process reports its
full on-disk cold history rather than zero. The byte-level
`compression_ratio` and the `tier_access` counters are **not** persisted:
they describe activity since the current process opened the database
(`compression_ratio` is `1.0` until this process writes to the cold tier).

### Disabled tiers are tagged, never zero-reported

When no cold-storage tier is configured, the response contains exactly
`"cold_storage": { "enabled": false }` — the count fields are **absent**, not
zero. Never interpret a disabled tier as "0 cold versions"; it means the
database retains history only in RAM (`historical`) and nothing has been (or
can be) migrated to disk. The same contract applies to `wal.enabled`, which is
always `true` in current builds (AletheiaDB has no no-WAL construction path)
but is emitted explicitly so consumers never have to infer WAL presence.

### Every field is O(1) — safe to call frequently

All values are reads of counters the storage engines already maintain
incrementally: current counts are index-length reads, historical counts come
from `HistoricalStorage::stats()` (cached counters per Issue #212 — never a
version scan), tier counters are atomic snapshots, and WAL fields are atomic
loads. A `database_stats` call completes in microseconds regardless of
database size.

Note the two `compression_ratio` fields measure different things:
`historical.compression_ratio` is the anchor share of versions (lower is
better delta compression); `cold_storage.compression_ratio` is the byte-level
Zstd/LZ4 ratio on disk (higher is better).

### Scope

`database_stats` reports magnitude/counts and tier health at a point in time.
It does **not** report the calendar range of stored history (earliest/latest
timestamps) — use
[`temporal_extent`](#discovering-the-queryable-temporal-extent-temporal_extent)
for that — and it does not break counts
down per label; use `get_schema` for per-label/per-edge-type counts.

## Temporal bounds on read responses

Every node/edge read response carries a `temporal` block describing the
bi-temporal bounds of the *exact version* the response reflects
(Issue #3232), so an LLM/caller always knows when the returned fact was true
in reality (valid time) and when it was recorded (transaction time) without
a follow-up `get_node_history` call.

Covered tools: `get_node`, `create_node`, `update_node`, `get_edge`,
`create_edge`, `update_edge`, `list_nodes`, `traverse`, `get_outgoing_edges`,
`get_incoming_edges`, `find_similar`, `hybrid_query`, `get_node_at_time`,
`get_edge_at_time`, `get_node_at_valid_time`, `get_node_at_transaction_time`,
`get_edge_at_valid_time`, and `get_edge_at_transaction_time` — the block has
the identical shape on nodes and edges, for current-state and point-in-time
reads alike.

```jsonc
// tools/call -> "get_node"
{ "node_id": 7 }
// -> {
//      "id": 7,
//      "label": "Person",
//      "properties": { "name": "Alice" },
//      "temporal": {
//        "valid_from": "2026-07-07T12:00:00.000000Z",
//        "valid_to": null,
//        "transaction_from": "2026-07-07T12:00:00.000000Z",
//        "transaction_to": null,
//        "is_current": true
//      }
//    }
```

Conventions:

- **Timestamps are RFC 3339 strings** with microsecond precision and a `Z`
  (UTC) suffix. Intervals are half-open (`[start, end)`).
- **Open-ended bounds are explicit JSON `null`** — `valid_to`/`transaction_to`
  are always present, never omitted. `null` means "still valid" / "still the
  recorded version". In the rare case the version metadata for a returned
  entity cannot be loaded, the whole `temporal` block is omitted (mirroring
  `provenance`), while open bounds within a present block are always explicit
  `null`.
- **`is_current`** is `true` iff the version's transaction interval is still
  open (it *is* the currently-recorded version) and the wallclock now falls
  within its valid interval — i.e. the response reflects the live, current
  version. A superseded version returned by a point-in-time read, or a fact
  whose `valid_to` has passed (or whose `valid_from` has not yet arrived),
  reports `is_current: false` with its closed bounds. Within a single
  response, every entity's `is_current` is evaluated against the same
  request-scoped instant — the wallclock is captured once per tool call,
  never once per entity (Issue #3391). The valid-time
  comparison is at wallclock (microsecond) granularity, so the logical
  component of a hybrid-logical-clock commit timestamp never affects the
  answer:

```jsonc
// tools/call -> "get_node_at_time" (anchored before an update)
{ "node_id": 7, "valid_time": "2026-07-01T00:00:00Z", "transaction_time": "2026-07-01T00:00:00Z" }
// -> {
//      "node": {
//        "id": 7,
//        "label": "Person",
//        "properties": { "name": "Alice" },
//        "temporal": {
//          "valid_from": "2026-06-01T09:30:00.000000Z",
//          "valid_to": "2026-07-03T08:15:27.412000Z",
//          "transaction_from": "2026-06-01T09:30:00.000000Z",
//          "transaction_to": "2026-07-03T08:15:27.412000Z",
//          "is_current": false
//        }
//      },
//      "valid_time": "...", "transaction_time": "..."
//    }
```

The bounds always describe the version actually returned and decode to the
same microsecond values `get_node_history` reports for that version (history
keeps its existing microseconds-as-string format — that contract is
unchanged). The block is purely additive: no existing field moved or changed
shape.

## Token-budget-aware responses (Issue #3353)

An LLM's context window is its scarcest resource, yet the read tools size their
responses by *row count* (`limit`), not by *cost*: a `limit: 50` traversal can
return 500 tokens or 50,000 depending on the property payloads, and the caller
cannot know in advance. The token budget lets a caller say "spend at most N
tokens answering this" and receive a response *guaranteed* to fit, with an
explicit, machine-readable account of what was reduced and how to fetch it.

### The parameters

The **thirteen** budgetable read tools — `get_node`, `list_nodes`, `get_edge`,
`list_edges`, `get_outgoing_edges`, `get_incoming_edges`, `traverse`,
`find_similar`, `hybrid_query`, `query`, `find_nodes_at_time`,
`get_node_history`, and `get_schema` — accept these optional parameters. This is
the exact set (the code's single source of truth is `BUDGETABLE_READ_TOOLS`);
it is **not** *every* read tool — single-entity/aggregate reads such as
`get_node_at_time`, `get_edge_history`, `diff_node_versions`, `temporal_extent`,
`database_stats`, and `count_nodes` are out of scope. The three parameters are
injected into each budgetable tool's advertised `inputSchema.properties`, so a
client that introspects the schema discovers them (with correct types) rather
than relying on the prose description alone. Omitting all of them leaves the
tool's behavior **completely unchanged**.

| Parameter | Meaning |
|-----------|---------|
| `max_response_tokens` | Maximum response size in **estimated tokens**. The serialized **success** response, *including the truncation metadata itself*, is guaranteed not to exceed this. |
| `max_response_bytes` | Byte-exact alternative. When both are set, the **tighter** bound wins. |
| `priority_properties` | Array of property keys to protect from elision; they out-survive unprotected properties at every degradation rung. |

The budget bounds **success** responses. A structured *error* response (for
example the too-small-budget `INVALID_ARGUMENT` below) is itself small and is
returned intact. In the rare case a budgetable tool returns a non-object success
payload (a JSON scalar/array, or plain text) it cannot degrade along the entity
ladder, but the byte cap is still enforced: the payload is truncated with a
disclosed marker rather than emitted unbounded.

A **misspelled or unknown budget key** (e.g. `max_tokens` instead of
`max_response_tokens`) is **ignored** — consistent with the surface's
unknown-field tolerance — and the full, unbudgeted response is returned. Use the
exact key names above so a budget you intend to apply is actually applied.

**Token-estimation basis:** tokens are estimated as `ceil(utf8_byte_len / 4)`.
Four bytes per token is the standard approximation of GPT/Claude-family BPE
tokenizers for English-plus-JSON text and holds within ~10% at the 1K-token
scale. Callers needing an exact wire bound use `max_response_bytes`, which is
enforced byte-for-byte.

### The degradation ladder (deterministic, disclosed)

Over budget, the response degrades along a fixed, ordered ladder. The same
request at the same budget on the same data always degrades **identically**:

1. **`full`** — nothing reduced.
2. **`elided_properties`** — inside each entity's `properties`, any value whose
   serialized size exceeds a threshold (and is not a protected
   `priority_properties` key) is replaced with an `{ "elided": true, ... }`
   descriptor, mirroring the vector-elision convention of #3220. A value is
   elided **only when the descriptor is actually smaller** than the value it
   replaces, so this rung can never enlarge the response.
3. **`entity_summaries`** — each entity's `properties` is reduced to the
   protected keys only. Result *structure* — ids, labels, relationships,
   temporal coordinates, provenance and similarity scores — survives because it
   lives *beside* `properties`, never inside it.
4. **`counts_and_handles`** — entity arrays are truncated to the prefix that
   fits; the omitted tail is disclosed as a count plus a fetch handle, **and the
   object's own pagination/count siblings are rewritten** to describe the
   retained prefix — `count`/`row_count` become the retained length,
   `has_more`/`truncated` become `true`, and `next_offset` (on offset-paginated
   tools) or `cursor` (on a cursor page) moves to exactly the cut point. This keeps a paginating caller
   gap-free and duplicate-free: following the disclosed resume call yields the
   dropped rows and nothing else. (`total_matching`, when present, still counts
   the full matching set and is left unchanged.)

`find_similar` and `hybrid_query` **never reach rung 4**: their ranked results
are never dropped or reordered to meet a budget — only the per-result payloads
degrade. Temporal responses never omit the temporal coordinates that make a
result interpretable.

Every response carries a `budget` block naming the rung applied per section:

```jsonc
// tools/call -> "get_node"
{ "node_id": 7, "max_response_tokens": 400 }
// -> {
//      "id": 7,
//      "label": "Person",
//      "properties": {
//        "name": "Alice",
//        "bio": {
//          "elided": true, "reason": "budget", "type": "string", "size_bytes": 4002,
//          "fetch": { "tool": "get_node",
//                     "arguments": { "node_id": 7, "include_vectors": true } }
//        }
//      },
//      "temporal": { /* ... always preserved ... */ },
//      "budget": {
//        "applied": true,
//        "rung": "elided_properties",
//        "token_estimation_basis": "ceil(utf8_bytes / 4)",
//        "requested_max_tokens": 400,
//        "effective_max_bytes": 1600,
//        "priority_properties": [],
//        "sections": [ { "section": "properties", "rung": "elided_properties",
//                        "elided_values": 1 } ]
//      }
//    }
```

### Fetch handles — nothing is lost

Every elision/truncation site carries a **fetch handle**: a concrete follow-up
call (`tool` + `arguments`) that retrieves exactly the omitted content.

- A **per-entity elision** in a read of the current state points at
  `get_node`/`get_edge` with `include_vectors: true`.
- A **per-entity elision** in a read of the past points at
  `get_node_at_time`/`get_edge_at_time` with the time the row was read at, so a
  later update or delete does not change what it returns (#4224). This covers
  `find_nodes_at_time`, `traverse` with `as_of_*`, `hybrid_query` with
  `valid_time` / `transaction_time`, `query` with `AS OF`, and every cursor page,
  which reads the snapshot of its scan. A `query` with `BETWEEN` can show several
  versions of one entity; the handle of each row returns the version in that row.
- A **history version** elision (`get_node_history`/`get_edge_history`) points at
  `get_node_at_time`/`get_edge_at_time` addressing the *exact superseded
  version* — the parent entity id (taken from the history wrapper) plus that
  version's own `valid_from`/`transaction_from` coordinates. A plain `get_node`
  would return the current state, not the historical version, so the handle uses
  the point-in-time tool instead.
- The handle of an **entity outside the `default` namespace** has
  `"namespace": "all"`, because these tools read only `default` when the argument
  is left out (#4234).
- A **truncated array** on an offset-paginated tool
  (`list_nodes`/`traverse`/`find_nodes_at_time`) carries a concrete resume call:
  the original arguments with the budget knobs stripped, `offset` advanced to
  the first dropped row and, when more rows follow the page, `limit` reduced to
  what is left of the page. The offset counts the scan's rows before a
  provenance filter, so on a filtered page it can move by more than the number of
  rows kept. The call stops where the requested page stopped, and its
  `next_offset` is the start of the next page (composing with the #3226
  completeness signal). To page on past it, use your own `limit` again. A
  cut **cursor page** of any cursorable tool carries `{ "cursor": ... }` instead
  (see [Composing with token budgets](#composing-with-token-budgets-issue-3353)).
  On a tool that does **not** page by offset (e.g. `get_outgoing_edges`,
  `get_schema`, `query`) the handle honestly discloses the truncation and tells
  the caller to re-request with a larger budget — it never fabricates an `offset`
  argument the tool does not accept.

An agent that follows the handles can reconstruct the full, unbudgeted response.

### Budgets too small to satisfy

If the budget is too small to return even the minimal rung, the tool returns a
structured #3234 `INVALID_ARGUMENT` error stating the **minimum viable budget** —
never a silently empty success. The reported minimum is **self-consistent**:
re-issuing the same request at `min_viable_tokens`, at `min_viable_bytes`, or at
both succeeds — the figure already accounts for the disclosed `budget` block's
own numbers, which differ in length between these forms.

```jsonc
{ "error": {
    "code": "INVALID_ARGUMENT",
    "message": "requested budget is too small to return even the minimal response for this request; minimum viable budget is approximately 1222 tokens (4888 bytes)",
    "retriable": false,
    "details": { "min_viable_tokens": 1222, "min_viable_bytes": 4888,
                 "requested_tokens": 1200, "requested_bytes": null }
} }
```

### Composition and scope

- **Composes with #3220 vector elision** (already-elided vectors are left as-is),
  **#3226 completeness signals** (truncation handles reference `next_offset`),
  and the **#3234 error contract** (the too-small-budget error is `INVALID_ARGUMENT`).
- **Read tools only.** Write and admin tools are out of scope (their responses
  are already small and fixed-shape). Cursor continuation of large results
  (#3360) is a complementary, now-landed feature — see
  [Paging large results](#paging-large-results-cursor-continuation) below for how
  the two compose.

## Paging large results (cursor continuation)

Offset pagination (`offset`/`next_offset`, Issue #3226) works, but over a
*concurrently written* database it is quietly unsafe: between fetching page 1
and page 2 other agents write, offsets shift, and the reader sees duplicates
or misses rows — and each page is computed against a *different* database
state, so an agent assembling "all Persons matching X" across five pages can
return a set that never existed at any single moment. It also degrades
linearly (page 50 recomputes and discards 4,900 rows).

**Cursor continuation (Issue #3360)** fixes this. Set `use_cursor: true` on
the first call to a bounded read tool; the response includes an opaque
`cursor` token. Pass that token back — *with no other parameters* — to fetch
the next page. When no `cursor` is present in a response, the scan is
complete.

### The consistency guarantee

Every page of one cursor scan is evaluated at the **bi-temporal coordinate
captured on the first page** (disclosed in each response as
`snapshot_valid_time` / `snapshot_transaction_time`), leveraging AletheiaDB's
existing point-in-time read semantics. Concretely, for the whole scan:

- a node/edge **created** after the first page is **never** seen (it did not
  exist in the snapshot) — no post-cursor leakage;
- a node/edge **deleted** after the first page is **still** seen (the snapshot
  predates the deletion) — no omission;
- a node/edge **updated** after the first page is returned **as it was** at
  the snapshot.

So the union of all pages equals *exactly* the unbounded result at one
consistent moment — zero duplicates, zero gaps — even under concurrent
mutation. This is uniquely cheap for
AletheiaDB: the bi-temporal engine already answers "the database as of
coordinate T" natively, so consistent paging falls out of existing semantics
rather than requiring a held-open transaction (contrast Qdrant/Weaviate/Milvus
scroll APIs, which drift under concurrent writes because they have no
coordinate to anchor to).

**The snapshot is a closed moment.** When the first page pins "now", it pins a
transaction time just before the next commit. A commit that is in flight while
the first page runs is in none of the pages. A transaction time you give that is
still ahead (the end of today, or "now" from a clock that runs fast) is lowered
to that same moment, because commits made between two pages would fall inside it.
The first page has the same rows either way, and `snapshot_transaction_time`
shows the time that was used. A valid time ahead of now is used as given.

**Candidate cap (`sampled`).** A node-scan page (`list_nodes`,
`find_nodes_at_time`) reads at most `max_schema_as_of_entities` candidates
(default 50,000). The cap does not end the scan: a page that reaches it ends
early, may hold fewer rows than `limit` or none, and still carries a `cursor`.
Follow the cursor until it is absent; do not stop at a short page.
`total_matching` is counted once, on the first page, and every page repeats it.
`sampled: true` means that count stopped at the cap, so the scan can return
more rows than `total_matching`.

**Current-state vs. bi-temporal-at-now divergence.** `get_outgoing_edges`,
`get_incoming_edges`, and `traverse` in cursor mode (with no `as_of_*`
coordinate supplied) pin the snapshot at "now" on the first page and answer via
the bi-temporal **as-of-now** read path — *not* the plain current-state path
their default (non-cursor) mode uses. The practical consequence: a cursor scan
**excludes future-valid** rows (an edge or node whose `valid_from` is in the
future, e.g. a #3221 forward-dated fact), whereas a plain current-state
`get_outgoing_edges` / `traverse` call returns them. This is the same tradeoff
`find_nodes_at_time` (and #3236) already documents for point-in-time reads: a
future-dated `valid_from` row is in current state but not yet visible at
`(now, now)`. If you specifically need future-valid rows, use the tool's
non-cursor mode.

### The cursor loop

```jsonc
// Page 1 — opt in. `label` is required (an unlabeled list has no ordered set).
// tools/call -> "list_nodes"
{ "label": "Person", "use_cursor": true, "limit": 100 }
// -> {
//      "nodes": [ ...up to 100, ascending by id... ],
//      "count": 100,
//      "total_matching": 2500,
//      "has_more": true,
//      "paging": "cursor",
//      "snapshot_valid_time": "2026-07-09T12:00:00.000000Z",
//      "snapshot_transaction_time": "2026-07-09T12:00:00.000000Z",
//      "cursor": "aletheiadb.cursor.v1.eyJ2Ijox...==.Qk9x...",   // opaque
//      "cursor_ttl_seconds": 300
//    }

// Page 2..N — pass the cursor back verbatim, nothing else.
// tools/call -> "list_nodes"
{ "cursor": "aletheiadb.cursor.v1.eyJ2Ijox...==.Qk9x..." }
// -> { ...next 100..., "cursor": "aletheiadb.cursor.v1.…", ... }

// Last page: no `cursor` field and `has_more: false`. Stop.
```

An agent completing a 10K-row scan therefore sends the query text **once**
(one full request + N cursor-only continuations), not N filtered re-queries.

### Which tools are cursorable

| Tool | Cursor support | Ordering / continuation |
|------|----------------|-------------------------|
| `list_nodes` | Yes (requires `label`) | Ascending node id — **keyset** |
| `find_nodes_at_time` | Yes | Ascending node id — **keyset**; snapshot is the request's `(valid_time, transaction_time)`, with a transaction time ahead of now lowered to now |
| `get_outgoing_edges` | Yes | Ascending edge id — **keyset** |
| `get_incoming_edges` | Yes | Ascending edge id — **keyset** |
| `traverse` | Yes | Deterministic DFS order — snapshot-pinned **offset** in v1 |
| `query` | Yes, for unsorted results | Ascending id of the start node — **keyset**, plus the rows already read for that node; see [Cursors on `query`](#cursors-on-query) |
| `list_edges` | No | Does not enumerate edges; returns `INVALID_ARGUMENT` pointing at `get_outgoing_edges`/`get_incoming_edges` |

A **keyset** page starts at the row after the last one the page before it read,
so a page deep in a scan costs about the same as an early one. The first page
of a node or adjacency scan costs more, because it counts `total_matching`.
`traverse` pins the snapshot, so its pages are consistent, but it continues by
an internal offset: every page walks the graph from the start again.

### Cursors on `query`

`use_cursor: true` works on AQL and Cypher queries whose rows have no order of
their own. `limit` is the page size.

```jsonc
// tools/call -> "query"
{ "language": "aql", "query": "MATCH (n:Person)-[:KNOWS]->(m) RETURN m",
  "use_cursor": true, "limit": 100 }
// -> { "rows": [ ...up to 100... ], "has_more": true, "cursor": "aletheiadb.cursor.v1.…",
//      "snapshot_valid_time": "…", "snapshot_transaction_time": "…", ... }

// Next page: the cursor alone. The statement and its params are in the token.
{ "cursor": "aletheiadb.cursor.v1.…" }
```

- Every page reads one snapshot: the `AS OF` point of the statement, or the
  moment of the first page. An `AS OF` transaction time that is still ahead is
  lowered to the moment of the first page.
- `SKIP` and `LIMIT` at the end of the statement apply to the whole scan, not
  to each page.
- A page may be short or empty and still carry a `cursor`. Follow the cursor
  until it is absent.
- When a token budget cuts a page, the `cursor` resumes at the first dropped
  row, as on the other cursor tools.
- If one start node has more rows than fit on a page, the next page reads that
  node's rows again and skips the ones already returned.
- These return `unsupported_construct`, because a page of them needs the whole
  result first: `ORDER BY`, `DISTINCT`, aggregates and `count`, vector search
  or ranking, `BETWEEN`, a leading `OPTIONAL MATCH`, `LIMIT` or `SKIP` in the
  middle of a query, `UNWIND`, `EXPLAIN` and `PROFILE`, and Cypher patterns
  that return more than one variable. Use `LIMIT` for a sorted top-N.
- A statement with parameters so long that the token would pass 8 KiB returns
  `INVALID_ARGUMENT`.

### Parallel cursors

One cursor is read page by page, so one client reads a scan at the speed of one
request at a time. `parallel: N` on the first call of `list_nodes`,
`find_nodes_at_time` or `query` splits the scan into up to `N` cursors (1 to
64) that can be read at the same time. `use_cursor` is not needed with it.

```jsonc
// tools/call -> "query"
{ "language": "aql", "query": "MATCH (n:Person)-[:KNOWS]->(m) RETURN m",
  "parallel": 4, "limit": 1000 }
// -> { "rows": [], "row_count": 0, "paging": "parallel_cursors", "has_more": true,
//      "cursors": [ "aletheiadb.cursor.v1.…", … 4 tokens … ],
//      "snapshot_valid_time": "…", "snapshot_transaction_time": "…", ... }

// Each worker follows one token to its end, as with any cursor.
{ "cursor": "aletheiadb.cursor.v1.…" }
```

- The first call returns no rows. The cursors together return every row of the
  scan exactly once, at one snapshot, whatever is written while they are read.
- Each cursor covers its own range of start-node ids. The ranges hold about the
  same number of nodes, counted over all labels, so a label whose nodes were
  written together can end up in a few of the cursors. Ask for more cursors
  than workers if that matters, and let a free worker take the next one.
- There can be fewer than `N` cursors: a small database has fewer ranges, and a
  `query` that starts at given node ids has one cursor.
- On the node tools, `total_matching` counts the part of that cursor. Add them
  up for the whole scan.
- Each cursor has its own expiry and its own slot under the live-cursor cap
  until its scan ends. The set opens as a whole or not at all: past the cap the
  call returns `FAILED_PRECONDITION` and opens nothing.
- `query` refuses what a cursor refuses, and also `SKIP` and `LIMIT`, because
  parallel readers cannot share one count. `traverse` and the adjacency tools
  read from one start node and return `INVALID_ARGUMENT` for `parallel`.

The gain depends on free cores and on the server's memory allocator; see
[ADR-0086](../adr/0086-parallel-cursors-split-the-id-range.md) for numbers.

### Token, lifecycle, and error contract

- **Opaque and LLM-safe.** The token is a printable, bounded-length,
  base64url string (`aletheiadb.cursor.v1.<payload>.<signature>`) with no
  escaping hazards — safe to echo back verbatim. It is *self-describing to the
  server*: the originating tool, the pinned snapshot, the keyset position, the
  page size, and the query filters are all encoded inside it and signed with a
  per-process secret. Continuation needs no other parameters.
- **Stateless design.** No server-side scan state is held, so there is no
  unbounded memory growth. A tiny in-process registry tracks only live cursor
  *ids* (not pages) to enforce the cap and make reclamation observable.
- **TTL.** Cursors expire after a documented, configurable TTL (default 5
  minutes, surfaced as `cursor_ttl_seconds`), refreshed on each page (an idle
  timeout between successive fetches). Expired cursors pin no storage.
- **Live-cursor cap.** A configurable per-connection cap (default 128) bounds
  concurrently open scans; continuation pages of one scan reuse its slot, so a
  thousand-page scan holds exactly one. The slot is free again when the last
  page is answered, or when the cursor expires.
- **Cross-restart.** Cursors do **not** survive a server restart (the signing
  secret is per-process); a stale token simply fails verification and the
  caller re-issues the query.
- **Structured errors** (Issue #3234): a **tampered**, malformed, or
  wrong-tool token returns `INVALID_ARGUMENT` (never wrong data); an
  **expired** cursor or one **exceeding the cap** returns `FAILED_PRECONDITION`
  with remediation guidance (re-issue the query). Both are `retriable: false`.

### Composing with token budgets (Issue #3353)

Cursors and token-budget truncation (#3353) are both available and complementary.
They compose along a fixed order: within one `call_tool` the cursor page is
produced **first** (the handler pages the snapshot-anchored scan), then the token
budget shapes **that page** — a budget-constrained page simply ends up smaller
(fewer rows retained, or degraded payloads), while the cursor still resumes the
same consistent scan on the next call. Budgeting shapes *one* call; cursors move
data *across* calls; the snapshot is unchanged between pages.

When a budget drops rows from a cursor page (rung `counts_and_handles`), the
response's `cursor` resumes at the first dropped row (Issue #4164). Following it
gives every row of the scan exactly once, at any budget that keeps at least one
row per page. This also holds for the last page of a scan: it has no `cursor`
until a cut gives it one, with `has_more: true`. The fetch handle of the cut is
that same call, so follow either one, not both:

```jsonc
// tools/call -> "list_nodes"
{ "label": "P", "limit": 5, "use_cursor": true, "max_response_tokens": 900 }
// -> { "nodes": [ ...2 of the 5 rows... ], "count": 2, "has_more": true,
//      "cursor": "aletheiadb.cursor.v1.…",          // resumes at the third row
//      "budget": { "sections": [ { "section": "nodes", "omitted_count": 3,
//        "fetch": { "tool": "list_nodes",
//                   "arguments": { "cursor": "aletheiadb.cursor.v1.…" } } } ] } }
```

The cursor keeps the page size of the scan, so the next page can hold up to
`limit` rows, not just the dropped ones. It does not keep the budget: pass
`max_response_tokens` again if the next page must fit it too.

### When to prefer cursors over offsets

Use a **cursor** whenever you scan a result set that may span multiple pages
while the graph is being written — you need snapshot consistency, no
duplicates/gaps, and flat latency at depth. Offset paging remains available
unchanged for backward compatibility and is fine for small, stable, one-shot
lists where re-planning per page is cheap and concurrent drift is not a
concern.

## Writes refuse an argument they do not take

`create_node`, `update_node`, `create_edge`, `update_edge`,
`create_node_with_embedding`, `update_node_embedding`, `retract_node`,
`retract_edge`, `delete_node`, `delete_edge`, `delete_node_cascade`, and the
operations of `apply_batch` refuse an argument that their input schema does not
list, at any depth. Nothing is written. For example, the responses call the
start of a fact `valid_from`, but the argument is `valid_time`:

```json
{ "error": {
    "code": "INVALID_ARGUMENT",
    "message": "`update_edge` does not take `valid_from`. It takes `derived_from`, `edge_id`, `namespace`, `properties`, `provenance`, `valid_time`. Nothing was written.",
    "retriable": false,
    "details": {
      "field": "valid_from",
      "tool": "update_edge",
      "reason": "unknown_argument",
      "accepted": ["derived_from", "edge_id", "namespace", "properties", "provenance", "valid_time"] } } }
```

- `field` is a path, such as `provenance.confidense`. In `apply_batch` it is
  `operations[1].valid_from`, and `details` also has `failed_op_index`.
- A null value counts as absent. The keys inside `properties` are yours.
- `provenance.principal` is accepted and ignored, because reads return it and
  the server stamps it.
- A retraction ends a fact at `valid_time`. The response calls that time
  `valid_to`, which is not an argument.
- The delete tools take no `provenance`. They record only the principal.
- The other tools still ignore an unknown argument other than `as_of_*`.

The daemon applies the same rule to its HTTP routes and to `/mcp`.

## Tools that take no `as_of_*` argument (Issue #4045)

A tool takes `as_of_valid_time` / `as_of_transaction_time` only if its input
schema lists them, as for `traverse` and `get_schema`. Any other tool refuses
them, because it would answer with the current state:

```json
{ "error": {
    "code": "INVALID_ARGUMENT",
    "message": "`get_node` does not take `as_of_valid_time`. For a past state, call `get_node_at_time`.",
    "retriable": false,
    "details": {
      "field": "as_of_valid_time",
      "tool": "get_node",
      "reason": "as_of_not_supported",
      "use_instead": ["get_node_at_time"] } } }
```

| Instead of | For a past state, call |
|------------|------------------------|
| `get_node` | `get_node_at_time` |
| `list_nodes` | `find_nodes_at_time` |
| `get_edge` | `get_edge_at_time` |
| `get_outgoing_edges`, `get_incoming_edges`, `list_edges` | `traverse` with `as_of_*` |
| `count_nodes`, `count_edges` | `get_schema` with `as_of_*` |
| `query` | the same tool, with an `AS OF` clause |
| `hybrid_query` | the same tool, with `valid_time` / `transaction_time` |

A `null` value counts as absent. `aletheia-daemon` refuses the keys on every
tool too, over `/mcp` and on the tool's plain HTTP route. There it checks the
query string and the top level of the JSON body, and answers with status 200
and the error above (Issue #4150).

## `hybrid_query`: how the arguments combine (Issue #4118)

Every argument applies, whatever the others are. The steps run in this order:

1. **Candidates.** With `start_node_id`: that node, or the nodes
   `traverse_depth` hops away along `traverse_edge`. Without it: every node.
2. **Time.** With `valid_time`, `transaction_time` or both, nodes, edges,
   labels and embeddings are read as of that point. A missing time is now. The
   response repeats the times under `temporal_query`.
3. **Filters.** The namespace scope, `filter_label` and the provenance filter.
4. **Ranking.** With `query_embedding`: by similarity on `vector_property`
   (default `embedding`), to the best `top_k` (default 10, maximum 1000). Nodes
   without that vector are left out.
5. **Page.** The first `limit` rows (default 100).

"Which of Alice's contacts in 2023 were most similar to X?":

```json
{ "name": "hybrid_query",
  "arguments": {
    "start_node_id": 1, "traverse_edge": "KNOWS",
    "query_embedding": [0.1, 0.2, 0.3], "top_k": 5,
    "filter_label": "Person",
    "valid_time": "2023-01-01T00:00:00Z" } }
```

- An argument that nothing can use is an `INVALID_ARGUMENT`: `traverse_edge`
  without `start_node_id`, `traverse_depth` without `traverse_edge`, and
  `top_k` or `vector_property` without `query_embedding`.
- A start node that did not exist at the requested time is `NOT_FOUND`.
- A past-time request without `start_node_id` reads every node of that time, so
  it costs more than a current one, which uses the index. It reads at most
  `max_schema_as_of_entities` nodes, and `sampled: true` says that it left some
  out.
- `similarity_score` of a `euclidean` index depends on the path: the index
  search gives the negated squared distance, and the ranking of a traversal or
  a past time gives `1 / (1 + distance)`. Higher is better in both, but do not
  compare scores across the two. `cosine` and `dot_product` scores agree.
- An index with any other metric ranks current nodes only. With `start_node_id`
  or a past time it is a `FAILED_PRECONDITION`, or an `INVALID_ARGUMENT` for a
  custom metric set through the Rust API.

## Filtering by provenance (Issue #3348)

Issue #3224 lets every version carry write-time provenance (`source`,
`confidence`, `reason`). Issue #3348 makes that metadata **queryable**: the read
tools `get_node`, `list_nodes`, `get_outgoing_edges`, `get_incoming_edges`,
`traverse`, `find_similar`, and `hybrid_query` accept an optional provenance
filter so an agent reasons only over facts whose origin and trust level meet its
bar — no fetch-everything-then-filter in application code.

### The parameters

| Parameter | Type | Meaning |
|-----------|------|---------|
| `provenance_source` | string | Keep facts whose provenance `source` **exactly equals** this value. |
| `provenance_sources` | string[] | Keep facts whose `source` is **any of** these (unioned with `provenance_source`). An empty list is rejected. |
| `min_confidence` | number `[0,1]` | Keep facts whose recorded `confidence` is `>=` this **inclusive** lower bound. |
| `include_unattributed` | bool | When `true`, re-include facts with **no recorded provenance** (default `false` = excluded). |

Semantics:

- **AND across dimensions.** Source and confidence constraints must both hold.
- **Unattributed = no bundle at all.** A version with no provenance is excluded
  whenever a filter is active, unless `include_unattributed: true`. A *partial*
  bundle (present, but missing the queried field) is **attributed** and simply
  fails the constraint on the missing field — `include_unattributed` does not
  rescue it.
- **Per-version, so it composes with time.** The filter is evaluated against the
  provenance recorded on the exact version a read returns. `traverse` takes
  `as_of_valid_time` / `as_of_transaction_time`, and there the filter uses the
  provenance **as recorded at that coordinate**, not the latest version. The
  other six tools take no `as_of_*` argument
  ([they refuse one](#tools-that-take-no-as_of_-argument-issue-4045)).
- **Omitting all four is byte-identical to today.**
- **Invalid values fail closed.** A confidence outside `[0,1]` (or NaN) or an
  empty source list returns a structured `INVALID_ARGUMENT` naming the offending
  field under `details.field` — never a silently-empty result.
- **`find_similar` / `hybrid_query` never under-truncate.** The filter is applied
  to *candidates* (over-fetched up to the vector horizon), so the returned top-k
  are all filter-passing whenever at least k passing candidates exist — ranked
  order is preserved.
- **v1 caveat: cursor paging.** A provenance filter combined with cursor paging
  (`use_cursor` / `cursor`) is rejected with `INVALID_ARGUMENT`; use offset
  paging (`limit`/`offset`) to page a provenance-filtered scan.

### Worked examples

**1. Single source.** Only facts recorded by the `crm-sync` pipeline:

```json
{ "name": "list_nodes",
  "arguments": { "label": "Customer", "provenance_source": "crm-sync" } }
```

**2. Multi-source + confidence (AND).** Facts from either `crm-sync` or
`billing`, with recorded confidence at least 0.8:

```json
{ "name": "find_similar",
  "arguments": {
    "property_name": "embedding",
    "embedding": [0.12, 0.04, ...],
    "k": 10,
    "provenance_sources": ["crm-sync", "billing"],
    "min_confidence": 0.8
  } }
```

All ten returned neighbors are guaranteed to satisfy the filter (candidates are
filtered before the top-k is cut).

**3. Temporal + provenance.** Who did Alice know on 2024-01-01, following only
edges whose recorded confidence was `>= 0.9` **as recorded at that coordinate**:

```json
{ "name": "traverse",
  "arguments": {
    "start_node_id": 42,
    "edge_label": "KNOWS",
    "depth": 2,
    "as_of_valid_time": "2024-01-01T00:00:00Z",
    "min_confidence": 0.9
  } }
```

### On `get_node`

`get_node` returns the node when the filter passes; when the node exists but
does **not** satisfy the filter it returns a `NOT_FOUND` (the node is simply not
in the filtered view) rather than a fabricated result.

### Rust and HTTP surfaces

The same semantics are available to embedders through the surface-agnostic
`aletheiadb::core::ProvenanceFilter` predicate (`ProvenanceFilter::validated(..)`
then `.matches(Option<&Provenance>)`), and on the HTTP `/query` endpoint the
`find_node`, `get_node`, and `find_neighbors` operations accept the same four
keys inline (invalid values → `400` naming the field).

`aletheia-daemon` accepts the four keys on every tool listed above, over REST
and `/mcp`, with the answers the stdio server gives. The `GET` routes take them
in the query string; `provenance_sources` is then a comma-separated list
(`?provenance_sources=crm-sync,billing`) or a repeated key
(`?provenance_sources=crm-sync&provenance_sources=billing`). Name a source that
contains a comma with `provenance_source` or `provenance_sources[]=`.

**HTTP paging is refilled, so a short page means end-of-data.** The HTTP
`find_node` / `find_neighbors` responses are bare JSON arrays with no
`has_more` / `next_offset` signal (unlike the MCP tools). When a provenance
filter is active these endpoints **over-fetch and refill**: they keep scanning
forward past the requested `limit` until the page holds `limit` filter-passing
rows or the underlying scan is exhausted. A returned page therefore has up to
`limit` rows whenever that many matches remain, and a **short or empty page
genuinely means end-of-data** — a client may use the standard "short page ⇒
stop" heuristic without under-reading later matches. The refill scan is bounded
by the same `MAX_DEEP_PAGINATION` (10,000) horizon already enforced on
`offset + limit`; in the rare case that horizon is reached before the page
fills, the shorter page is returned (the documented boundary). This preserves
the bare-array response shape exactly. (The MCP tools are unaffected: they
expose `has_more` and advance by a pre-filter page window.)

## Notes

- **AQL has no parameter binding.** Sending `params` with `language: "aql"`
  returns an `invalid_request` error — inline literal values or use Cypher.
- **Feature gating.** When AletheiaDB is built without the `cypher` feature,
  `language: "cypher"` returns `language_unavailable` rather than failing; AQL
  remains available.
- **Result cap.** Large result sets from the `query` tool are capped (default
  100, max 10000); use the `truncated` flag to detect a cap hit. To read a
  whole unsorted result, page it with a cursor (see
  [Cursors on `query`](#cursors-on-query)).
