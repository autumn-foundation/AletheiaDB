# Half-life reads in a namespace scope

Status: implemented (experimental, `semantic-temporal`)
Date: 2026-12-30

## Spark

Agents that share a database each have a namespace, and a scoped read keeps them apart.
The half-life reads did not: they pooled everything. So the planner's worklist named the
scout's private notes, and the scout's hourly prices made the planner's prices look
stale. An application with one user per namespace could not use them at all. The one known
downstream user of the module takes only the estimator from it, `summarize_with_curve`,
and feeds it observations it collects itself.

## API

One field on the options that all eight reads take already:

```rust
let options = HalfLifeOptions::new().with_scope(NamespaceScope::single(planner));
```

The default is `NamespaceScope::All`, so no existing answer changes. This differs from
the scoped graph reads, where an omitted scope means `default`. Here the parameter is new
on reads that have always covered everything, and narrowing them would change results
without a word.

Errors are those of every scoped read: `NOT_FOUND` for a namespace that is not
registered, `INVALID_ARGUMENT` for an empty list.

## Rule

**The answer in a scope is the answer of a database that holds nothing else.** Everything
below follows from that.

- Records out of scope are not listed, and they teach nothing. Filtering only the list
  would leak: a half-life or a learned pair is a summary of the records behind it.
- The scope applies before the entity cap. The cap keeps the lowest ids, so otherwise the
  agent that came first would use it up.
- The counts (`sampled`, `entities_skipped`, `erased`, totals) are of the scope.
- `fact_freshness` for a fact out of scope is the same `NOT_FOUND` as for one that does
  not exist. `for_entity` and `for_changed` give the same empty list.
- An edge is in scope by its own namespace, as in `get_edge_scoped`. `knock_ons` drops it
  if either end is out of scope, because the record at that end is not there.
- The namespace of an entity never changes, so a deleted one is in the namespace it had.
  If it cannot be derived, the entity is in no scope but `All`.

The cache of cohort statistics has the scope in its key, sorted and without duplicates.
The scope is validated before the cache is read, since a namespace can be deleted.

## Cost

A lookup per entity of the database: in the namespace index for a live entity, in history
for a deleted one. Only what is in scope has its history rebuilt, which is the larger
part. Measured once, with the optimized test profile, on 10,000 nodes with 5 updates each,
2,000 of them deleted: a cold `knowledge_half_life` took 0.13 to 0.14 s over all of them,
0.10 to 0.12 s in the scope of the agent with 90%, and 0.015 s in that of the agent with
10%. A warm `fact_freshness` took 5 to 7 µs with and without a scope. No new benchmark;
`benches/half_life.rs` covers the default.

## API changes to existing items

- `HalfLifeOptions` has a new public field. A struct literal needs `..Default::default()`.
- `with_options` on the five query types is no longer a `const fn`, because the options
  now own a list. No `const` use is known.

## Tests

`src/experimental/temporal/half_life/scope_tests.rs`:

- hand-worked cases, one per rule above;
- a proptest over all seven cohort reads: random writes, deletes and edges by two agents,
  asked as of now or a past time. The answer in one agent's scope must equal, field by
  field, that of a second database with the same writes in which the other agent's
  records have labels that no query asks about.

## Not done

- No MCP tool (experimental cohorts ship in no build yet).
- `source_track_record` still reads across namespaces. It has its own query type;
  `labelled_entities` takes a scope now, so it is a small step.
