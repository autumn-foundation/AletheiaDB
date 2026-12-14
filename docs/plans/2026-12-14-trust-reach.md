# Trust reach: whose computed confidence reads this fact?

Status: implemented (experimental, `semantic-reasoning`)
Date: 2026-12-14
Issue: #4042 (retraction preview and confidence tripwire miss conclusions that
cite an older version of a corrected fact)

## Spark

Two graphs sit on top of derivation lineage, and only one of them had a walk:

- **version-pinned lineage** (`AletheiaDB::downstream_lineage`, Issue #3371)
  follows the exact version each derivation cited;
- **trust propagation** (`AletheiaDB::computed_confidence`, Issue #3382)
  resolves every reference to the visible head and follows the head's lineage.

Correcting a fact with `update_node_with_lineage`, the documented way to record
which inputs justified a correction, makes them disagree. `C` cites `B@v1`; `B`
is corrected to `B@v2` derived from `A`. `C`'s confidence now depends on `A`,
yet no version-pinned walk from `A` reaches `C`. The retraction preview and the
confidence tripwire both used the version-pinned walk, so both missed `C`
(Snag, #4042: 46 and 54 misses over 1000 seeded DAGs, every one this shape).

Nothing in the API could answer "if this fact's confidence moves, whose can
move with it?", the question an agent asks before it retracts, re-derives, or
decides how far a correction travels.

## API

`src/experimental/reasoning/trust_reach.rs`, behind `semantic-reasoning`.

```rust
let reach = db.trust_dependents(
    &TrustReachQuery::new([EntityId::Node(a)]).with_max_depth(4).with_as_of(tt),
)?;
for d in &reach.dependents {
    // d.fact, d.head, d.depth, d.via
}
// reach.truncated
```

## Rule (the spec)

At transaction time `tt` (default now), valid time now:

1. `E` **reads** `X` iff `E`'s visible head is live and its visible lineage
   record cites some version of `X`. The one-hop view comes from the evaluator
   itself: `AletheiaDB::trust_inputs_as_of` in `src/db/trust.rs` reuses
   `resolve_ref` and `visible_lineage`, so the two cannot drift.
2. Dependents are the facts reachable from a root over reversed reads edges in
   at most `max_depth` hops, roots excluded.
3. Each carries its minimum depth and `via`, the smallest fact on the previous
   BFS level that it reads.
4. Each fact is visited once, so a head-following cycle terminates.
5. `truncated` iff the depth bound left a reader unvisited.

## Consumers changed

- `preview_retraction`: candidates are `trust_dependents(targets)` at now. A
  fact whose *old* version cited a target, but whose head no longer does, is no
  longer a candidate (it was counted `unchanged`; the evaluator never reads the
  target for it).
- `confidence_tripwire`: candidates are the union of the changed fact's trust
  dependents as of `t` and as of just before `t`, plus the fact itself for a
  `Modified` row. The trust-reach graph is cached per transaction time within
  one call.
- `MAX_DOWNSTREAM_PER_VERSION` is removed from both modules: the walk has no
  per-version entry cap any more, only `max_depth`.

## Proof obligations and tests

- `reach_levels` (pure BFS) vs a Bellman-Ford shortest-path oracle: same
  set, same depths, `via` is one level up and has the edge, ordering, and
  `truncated` iff something lies beyond `max_depth` (proptest, 256 cases).
- End to end vs the evaluator: random acyclic histories with corrections and
  deletes under weakest-link with positive leaf confidences. Among live facts
  with positive confidence, the dependents of the root are exactly the facts
  that `computed_confidence_if_retracted(root)` drives to `0.0` (proptest).
- Regression tests for #4042 in the preview and the tripwire, plus unit tests
  for corrections, superseded justifications, deleted and retracted facts,
  `as_of`, cycles, edges, multiple roots, and invalid input.
- Snag's seeded sweep (`trust_sweep.rs`, 1000 seeds) re-run on this branch.

## Cost

One pass over every lineage record and one head resolution per derived fact
under one `historical` read guard: `O(lineage records)` per call (per distinct
transaction time for the tripwire). No stored index, no write-path hook, no
new lock. An entity-keyed reverse index maintained on the write path would make
it `O(reach)`, at the cost of write-path state; not done until a caller needs
it.

## Not done

- No MCP tool. Experimental modules have no shipped surface yet (#3994, #3995).
- The pinned-walk APIs (`downstream_lineage`, stale premises, drift lineage)
  keep their version-pinned semantics: they answer "what was derived from this
  version", which is a different question.
