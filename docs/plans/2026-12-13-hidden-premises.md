# Hidden premises: which conclusions a scope sees rest on facts it cannot see

Status: implemented (experimental, `semantic-temporal`)
Date: 2026-12-13

## Spark

Two things already exist and have not met:

- **namespaces** (Issue #3349) give several agents one database: a shared
  knowledge base plus a private scratch namespace per agent, isolated by
  default. A scoped read sees only entities whose namespace is in its scope.
- **derivation lineage** (Issue #3371) pins the exact fact versions each
  conclusion was computed from, and it ignores namespaces.

So the planner can write a note in `agent:planner`, derive a conclusion from it,
and put that conclusion in `shared`. Every other agent now sees a shared fact
whose premise reads back as `NOT_FOUND`. Nothing is wrong with that write, and
nothing in the database tells anyone it happened. For a multi-agent memory the
question matters twice:

- **"Can agent X audit everything it sees?"** A conclusion it cannot trace is a
  claim it has to take on trust.
- **"Did a private note leak into the shared knowledge base?"** The governance
  check an operator wants before trusting `shared`.

Hidden premises is both questions as one call.

## API

`src/experimental/temporal/hidden_premises.rs`, behind `semantic-temporal`
(lineage and namespaces are always compiled).

```rust
use aletheiadb::experimental::temporal::hidden_premises::HiddenPremiseQuery;

let scope = NamespaceScope::single(Namespace::new("shared")?);
let report = db.hidden_premises(&HiddenPremiseQuery::new(scope).with_limit(50))?;
for c in &report.conclusions {
    // c.conclusion: live derived version; c.namespace: its namespace (in scope)
    // c.hidden: each HiddenPremise { source, namespace, depth }
    // c.visible_premises: closure facts the scope can see
}
// Next page: HiddenPremiseQuery::new(scope).after(report.next_cursor.unwrap())
```

`find_hidden_premises(records, in_force, locate)` is the pure core;
`AletheiaDB::hidden_premises` resolves liveness and namespaces against storage
and pages the result.

## Rule (the spec)

For a reader scope `S`:

1. A **conclusion in force** is a lineage record whose derived version is
   fresh: its entity is live and no non-structural version follows it. This is
   the `stale_premises` definition, and the code reuses its check.
2. It is **audited** when its entity's namespace is in `S`.
3. Its **closure** is the transitive upstream lineage of the derived version
   over all recorded lineage, with each reached version's minimum hop depth.
   Lineage is acyclic (a source is written before what is derived from it).
4. A closure entry is **hidden** when its entity's namespace is not in `S`. The
   walk continues through hidden entries.
5. A conclusion is **reported** when its closure has a hidden entry.

Namespace resolution: a namespace is immutable per entity, so the pinned
version's namespace is the entity's namespace, even after the entity is deleted
or retracted. If the pinned version is not in memory, the head version answers.
If neither can be read, or a delta's properties fail to reconstruct, the entity
resolves to the reserved fail-closed sentinel, which no user scope contains:
an unknown namespace is reported as hidden, never as visible.

Output:

- conclusions by derived version ascending; hidden premises by depth, then
  version; `visible_premises` counts the visible rest of the closure;
- `limit` (default 100, 1..=10,000), `after` cursor, `next_cursor` when more
  remain; `conclusions_checked` counts audited conclusions, reported or not.

Invariants, checked by a proptest against a recursive oracle over random
lineage DAGs, random liveness, random namespaces and random scopes:

- a conclusion is reported iff it is in force, in scope, and its closure holds
  an out-of-scope version;
- its hidden list is exactly the out-of-scope closure with minimum depths;
- `hidden.len() + visible_premises` is the closure size.

A database test checks agreement with the scoped read API: every reported
conclusion is readable in `S`, every live hidden premise is `NOT_FOUND` in `S`
and readable under `all`.

## Errors

- `limit == 0` or `limit > 10_000`: `INVALID_ARGUMENT` on `limit`.
- A scope naming an unregistered namespace: `NOT_FOUND`; an empty scope list:
  `INVALID_ARGUMENT` (the shared `validate_scope` rule).

## Cost

One pass over every lineage record, one BFS per audited conclusion, one
liveness check and one namespace lookup per distinct version (memoized), under
one `historical` read guard. Each page repeats the scan. Fine for an audit;
not a hot path, so no benchmark.

## Safety

Namespaces are a visibility axis, not a security boundary. The report names
out-of-scope entities and their namespaces, so it is an operator's audit and
must not be handed to the scoped agent as a scoped read. An MCP tool for it
would be `admin` or `reader` with an explicit `all`-capable caller; that is a
decision for the access-control matrix, not this change.

## Not in scope

- An MCP tool or HTTP route (see Safety, and #3995 on experimental tools).
- `AS OF` audits.
- Opaque counts for the scoped agent itself ("3 of your facts rest on things
  you cannot see", without ids).
- No new lock, no write, no on-disk format. Two existing private helpers became
  `pub(crate)` / `pub(super)`: `HistoricalStorage::{node,edge}_version_namespace_id`
  and `stale_premises`'s `premise_problem`.
