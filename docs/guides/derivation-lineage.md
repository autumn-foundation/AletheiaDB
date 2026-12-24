# Derivation Lineage Between Facts (Issue #3371)

Write-time [provenance](../../src/core/provenance.rs) answers *"where did this
fact come from?"* for a fact written directly from an external source. It
cannot answer the question that dominates real knowledge pipelines: **"which
facts was this fact computed from?"** When an ETL job merges three records into
one, when an agent summarizes ten documents into a claim, or when
entity-resolution collapses duplicates, the output fact's true provenance is
*other facts in this database*, not a source string.

**Derivation lineage** records that fact-to-fact structure at write time and
makes it queryable in both directions:

- **Upstream** — *"what was fact B derived from?"* (the evidence chain, for
  citation-grade answers).
- **Downstream** — *"what has been derived from fact A?"* (the **blast
  radius**, for enumerating contamination when an input is found wrong or
  retracted).

Because every lineage reference pins a specific **version** (not just an
entity), lineage refers to exactly the fact that was read. Later updates to an
input never silently rewrite what a derivation was based on — the failure mode
of modelling lineage as ordinary graph edges pointing at *current* nodes.

## Concepts

| Type | Meaning |
|------|---------|
| [`LineageRef`](../../src/core/lineage.rs) | A version-pinned reference to one fact: `{ entity: NodeId \| EdgeId, version: VersionId }`. |
| `LineageRecord` | An immutable declaration: `derived` was computed from `sources`, at transaction time `recorded_at`. |
| `LineageView` | A resolved closure: entries with `depth` (min hops from the root) and a current-state `FactStatus`. |
| `FactStatus` | `Current` (referenced version is live), `Superseded` (a newer version exists), or `Absent` (entity deleted/retracted). |

### Version-space is a DAG

A declared source must already exist when the derived version is written, so
its `VersionId` was always allocated by an *earlier* write than the derived
version's. Lineage edges therefore always point from a higher-numbered version
to lower-numbered versions, which makes the lineage graph **acyclic by
construction**. The store still enforces self-derivation and transitive-cycle
guards (`LineageError::SelfDerivation` / `CycleDetected`) as defence-in-depth;
they cannot fire through the normal create/update write path.

## Rust API

Declaring lineage on writes:

```rust
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use aletheiadb::core::lineage::{LineageRef, LineageQueryOptions};

let db = AletheiaDB::new()?;

// Two source facts.
let doc_a = db.create_node("Doc", PropertyMapBuilder::new().insert("t", "A").build())?;
let doc_b = db.create_node("Doc", PropertyMapBuilder::new().insert("t", "B").build())?;

// Pin the exact versions that were read.
let a_ref = db.node_lineage_ref(doc_a).expect("current version");
let b_ref = db.node_lineage_ref(doc_b).expect("current version");

// A summary fact derived from both documents.
let summary = db.create_node_with_lineage(
    "Summary",
    PropertyMapBuilder::new().insert("text", "A+B merged").build(),
    &[a_ref, b_ref],
)?;
```

Querying the closure in both directions:

```rust
let summary_ref = db.node_lineage_ref(summary).unwrap();

// Upstream: what was the summary derived from? (evidence chain)
let evidence = db.upstream_lineage(summary_ref, LineageQueryOptions::new());
for entry in &evidence.entries {
    println!("depth {} -> {:?} [{}]", entry.depth, entry.reference, entry.status.as_str());
}

// Downstream: what has been derived from document A? (blast radius)
let blast = db.downstream_lineage(a_ref, LineageQueryOptions::new());
println!("{} downstream facts affected", blast.count());
```

`LineageQueryOptions` bounds every closure:

- `with_max_depth(n)` — transitive hop cap (`1` = direct parents/children).
- `with_limit(n)` — maximum returned entries; hitting it sets `has_more: true`.
- `with_as_of(ts)` — only follow lineage records whose `recorded_at <= ts`, so
  the closure reflects lineage as it was recorded by that transaction time.

The write surface has `create_node_with_lineage`, `create_edge_with_lineage`,
`update_node_with_lineage`, and `update_edge_with_lineage` (an update records
lineage against the *new* version). An edge may be derived from nodes and vice
versa — lineage is cross-kind.

## Worked scenarios

### Merge

An entity-resolution step collapses duplicate `Person` records into a canonical
one. The canonical fact declares the duplicates as its sources:

```rust
let dup1 = db.node_lineage_ref(person_a).unwrap();
let dup2 = db.node_lineage_ref(person_b).unwrap();
let canonical = db.create_node_with_lineage(
    "Person",
    PropertyMapBuilder::new().insert("name", "Ada Lovelace").build(),
    &[dup1, dup2],
)?;
// Later: upstream_lineage(canonical) cites exactly the records that were merged.
```

### Summarize

An LLM agent summarizes ten source documents into one claim. The claim's
`derived_from` is the ten version-pinned document refs, so the agent can later
produce the full evidence chain for the claim with a single
`upstream_lineage` call — grounding no longer stops one hop short of the actual
sources.

### Retraction blast radius

An input fact is found wrong and retracted (#3230). One `downstream_lineage`
call enumerates every transitively derived fact, with per-hop depth:

```rust
let poisoned = db.node_lineage_ref(bad_input).unwrap();
db.retract_node(bad_input, aletheiadb::time::now())?;

// Lineage is immutable — retraction never deletes records pointing at the input.
let contaminated = db.downstream_lineage(poisoned, LineageQueryOptions::new());
for entry in &contaminated.entries {
    // The retracted input itself resolves as `Absent`; downstream facts still resolve.
    println!("affected: {:?} (depth {})", entry.reference, entry.depth);
}
```

## MCP surface

The same capability is exposed to LLM callers over MCP (Issue #3371).

**Declaring lineage on a write.** `create_node`, `create_edge`, `update_node`,
and `update_edge` accept an optional `derived_from` array of version-pinned
references. It composes with `valid_time` and `provenance`; a nonexistent
reference fails the write with a structured error **before any commit**.

```json
// create_node
{
  "label": "Summary",
  "properties": { "text": "A+B merged" },
  "derived_from": [
    { "entity_kind": "node", "id": 12, "version": 34 },
    { "entity_kind": "node", "id": 13, "version": 35 }
  ]
}
```

The write response is the usual node/edge body (with the #3232 `temporal`
block). Every node and edge body carries `version_id`, the fact version it
shows (#4043), so the `version` of a source comes straight from the response
that wrote or read it:

```json
// create_node response
{ "id": 12, "version_id": 34, "label": "Doc", "properties": { "t": "A" }, "temporal": { ... } }
```

An as-of read (`get_node_at_time`) names the version visible at that time,
not the head. `version_id` is always a write that `get_node_history` /
`get_edge_history` lists: a structural version (ADR-0061 carry-forward or
re-assertion) reports the write it restates, which
`AletheiaDB::node_fact_version` / `edge_fact_version` also expose in Rust.

**Querying the closure.** `lineage_upstream` ("what was this derived from?")
and `lineage_downstream` ("what has been derived from this?" — the blast
radius) share one request shape:

```json
{
  "entity_kind": "node",
  "id": 99,
  "version": 100,
  "max_depth": 5,
  "limit": 100,
  "offset": 0,
  "as_of_transaction_time": "2024-06-01T00:00:00Z"
}
```

`max_depth`, `limit`, `offset`, and `as_of_transaction_time` are all optional
(`limit` defaults to 100). As on every other paginated MCP read tool, `limit`
is capped at 10,000 and `offset` at 10,000; a larger value is clamped to the
cap, so a page never walks more than 20,000 closure entries. The response is:

```json
{
  "direction": "downstream",
  "root": { "entity_kind": "node", "id": 99, "version": 100 },
  "entries": [
    { "entity_kind": "node", "id": 101, "version": 140, "depth": 1, "status": "current" },
    { "entity_kind": "edge", "id": 7,   "version": 141, "depth": 2, "status": "superseded" }
  ],
  "count": 2,
  "has_more": false
}
```

Each entry carries the version-pinned ref, its minimum `depth` from the root,
and the referenced fact's current-state `status`
(`current`/`superseded`/`absent`). When the closure is truncated at the
`limit` or `max_depth` bound, `has_more` is `true` and `next_offset` is set
(the #3226 pagination convention).

**RBAC.** The `derived_from` write parameter rides the host write tool's class
(`writer`); `lineage_upstream` / `lineage_downstream` are `reader`-class. See
[access-control-matrix.md](access-control-matrix.md).

## Immutability and retraction

Lineage records are **immutable once written** — they are part of recorded
history. Deleting or retracting a fact never deletes lineage records pointing at
it; the closure over a retracted input still resolves and marks the input's
status `Absent`. Lineage **informs**, it never auto-mutates: there is no cascade
deletion along lineage edges (out of scope per the issue).

## Errors

All are caller faults (never retriable). On the MCP surface they map to the
[#3234 structured error codes](mcp-query-tool.md#structured-error-codes-and-the-retriable-contract):

| Rust `LineageError` | MCP code |
|---------------------|----------|
| `SourceNotFound { reference }` — a declared source does not resolve to an existing version | `NOT_FOUND` |
| `SelfDerivation` / `CycleDetected` | `INVALID_ARGUMENT` |
| `AlreadyRecorded` — lineage is write-once per version | `FAILED_PRECONDITION` |

Declaring derivation from a nonexistent reference fails the write **before any
commit** — no silent dangling lineage. Omitting `derived_from` (or passing an
empty slice) reproduces today's behavior exactly.

## Limitations (v1)

- **Durability**: to keep the WAL entry format untouched while it is being
  restructured (#3413), the v1 lineage index is **in-memory**. Records are
  immutable and survive supersession/retraction within a process, but do **not
  yet survive a process restart**. Rehydrating lineage from a persisted log is a
  tracked follow-up; the record shape is deliberately serialisation-friendly for
  that work. This mirrors the honest attribution caveat in #3427.
- **Cold tier**: reference validation and status resolution consult hot-tier
  history and current state; a source version already cold-migrated is not
  resolvable for a *new* declaration until it is warmed.
- **Out of scope** (separate specs): confidence/trust propagation along lineage,
  automatic lineage capture from query patterns, lineage for facts derived
  outside the database, lineage-aware retrieval ranking, and cross-shard lineage
  federation.

## Explaining a drift alarm (experimental)

With `semantic-temporal`, `explain_drift_alarm` asks lineage why a drift alarm
fired. It diffs the upstream closures of the alarm's `from_version` and
`to_version` and names each upstream fact that was `revised` (cited at another
version), `added` or `dropped`, nearest first:

```rust
let ex = db.explain_drift_alarm(alarm.alarm_id, LineageQueryOptions::new())?;
for cause in &ex.causes {
    println!("{:?} {} at depth {}", cause.entity, cause.kind.as_str(), cause.depth);
}
```

`now_declares_lineage == false` means the drifted version was written without
lineage, so its past sources show as `dropped`. A label-centroid alarm is
`INVALID_ARGUMENT`. Code:
[`src/experimental/temporal/drift_lineage.rs`](../../src/experimental/temporal/drift_lineage.rs).

## Finding stale conclusions (experimental)

With `semantic-temporal`, `stale_premises` audits the whole store: which
conclusions still in force were derived from a fact that has changed since?
A premise is `revised` when a newer non-structural version of it exists,
`retracted` when its entity is gone from current state, and `inherited` when it
is itself a live conclusion with a stale premise. Conclusions whose own derived
version was superseded are history and are not reported.

```rust
use aletheiadb::experimental::temporal::stale_premises::StalePremiseQuery;

let report = db.stale_premises(&StalePremiseQuery::new().with_limit(50))?;
for c in &report.conclusions {
    for premise in &c.stale {
        println!("{:?} rests on {:?}: {}", c.conclusion, premise.source, premise.problem.as_str());
    }
}
// More: StalePremiseQuery::new().after(report.next_cursor.unwrap())
```

Conclusions come in derived-version order, so a conclusion is listed before
anything that inherits staleness from it: re-derive in report order and you fix
causes before effects. Re-deriving with `update_node_with_lineage` against the
new premise versions clears the entry. Each call scans every lineage record.

### What went stale since I last looked

`StalePremiseQuery::new().as_of(t)` runs the same audit as of transaction time
`t`: lineage recorded by `t`, revisions committed by `t`, and an entity counts
as live when it was in current state at `t`. Valid time does not decide
liveness, here or in the audit now: a fact valid from tomorrow is live today,
and a fact deleted or retracted from tomorrow is gone from current state as
soon as that write commits. It returns the report the audit would have given
then.

`stale_premises_since` diffs the audit at a checkpoint with the audit now.
Each change is `newly_stale` (with the current entry) or `resolved`, with the
conclusion's fate: `superseded` (a newer version was written, for example it
was re-derived), `withdrawn` (deleted or retracted) or `refreshed`.

```rust
use aletheiadb::experimental::temporal::stale_premises::{StalenessChange, StalenessSinceQuery};

let delta = db.stale_premises_since(&StalenessSinceQuery::new(last_checked))?;
for change in &delta.changes {
    if let StalenessChange::NewlyStale(c) = change {
        println!("re-derive {:?}", c.conclusion);
    }
}
let last_checked = delta.until; // the next call's checkpoint
```

`delta.until` is the read point of the "now" side, so a chain of calls misses
no change and reports none twice. `Timestamp` zero as the checkpoint lists
everything stale now. Plan:
[`docs/plans/2026-12-18-stale-premises-since.md`](../plans/2026-12-18-stale-premises-since.md).
Code:
[`src/experimental/temporal/stale_premises.rs`](../../src/experimental/temporal/stale_premises.rs).

## Finding hidden premises (experimental)

Lineage ignores [namespaces](namespaces-guide.md): a conclusion in `shared` can
be derived from a note in an agent's private scratch. A reader scoped to
`shared` sees the conclusion and cannot read what it rests on. With
`semantic-temporal`, `hidden_premises` audits a reader scope: every conclusion
still in force whose namespace is in the scope and whose upstream closure
reaches a fact whose namespace is not. Each hidden premise carries its
namespace and minimum hop depth; the walk goes through hidden facts, so a
private chain is reported in full and a visible fact behind it counts as
visible.

```rust
use aletheiadb::experimental::temporal::hidden_premises::HiddenPremiseQuery;

// Can the planner check everything it sees?
let scope = NamespaceScope::list(vec![Namespace::new("shared")?, Namespace::new("agent:planner")?])?;
let report = db.hidden_premises(&HiddenPremiseQuery::new(scope))?;
for c in &report.conclusions {
    for p in &c.hidden {
        println!("{:?} rests on {:?} in {} ({} hops)", c.conclusion, p.source, p.namespace.as_str(), p.depth);
    }
}
```

A deleted or retracted premise keeps its namespace (it is read from history).
A namespace that cannot be derived fails closed: it is reported as hidden. The
report names out-of-scope entities and namespaces, so run it as an operator,
not as the scoped agent. Each call scans every lineage record. Code:
[`src/experimental/temporal/hidden_premises.rs`](../../src/experimental/temporal/hidden_premises.rs).

## See also

- [`src/core/lineage.rs`](../../src/core/lineage.rs) — the immutable lineage store and closure algorithms.
- [`src/db/lineage.rs`](../../src/db/lineage.rs) — the database write/query API.
- [Provenance (#3224)](../../src/core/provenance.rs) — write-time attributive provenance (the external-source complement).
