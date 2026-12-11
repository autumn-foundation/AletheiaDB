# Retraction preview: what loses trust if I retract this fact?

Status: implemented (experimental, `semantic-reasoning`)
Date: 2026-12-11

## Spark

Three features answer the retraction question only after the fact:

- **derivation lineage** (`AletheiaDB::downstream_lineage`, Issue #3371) names
  the facts derived from a fact, the "blast radius";
- **trust propagation** (`AletheiaDB::trust_breakdown`, Issue #3382) computes a
  derived fact's confidence from its upstream evidence, and a retracted input
  forces its direct dependents to `0.0`;
- the **confidence tripwire** and **stale premises** report what moved *after*
  a write landed.

An agent that is about to retract a fact (a source turned out to be wrong, a
record is a duplicate) cannot ask the one question that should decide whether
it retracts: "which of my live conclusions lose trust, and by how much, if I
do this?" The blast radius names the facts, but not how much each one loses:
under noisy-OR, a summary with three independent sources keeps most of its
confidence when one goes; under weakest-link it drops to zero.

## API

`src/experimental/reasoning/retraction_preview.rs`, behind
`semantic-reasoning` (it needs trust propagation, which lives there).

```rust
let preview = db.preview_retraction(
    &RetractionPreviewQuery::new([EntityId::Node(source)]).with_threshold(0.5),
)?;
for impact in &preview.impacts {
    // impact.fact, impact.head, impact.depth, impact.before, impact.after,
    // impact.loses_all_trust, impact.crosses_threshold
}
// preview.unchanged, preview.truncated
```

Nothing is written. The preview is a pure function of the current state.

## Rule (the spec)

Let `T` be the set of target entities.

1. **Candidates.** Every entity in the downstream lineage closure (current
   lineage, `max_depth` hops) of every version of every target, excluding the
   targets and facts absent from current state (deleted or retracted). Trust
   resolves a version-pinned reference to the visible head, so a conclusion
   that cites an old version of a target is still moved by it. A candidate
   keeps its minimum hop depth over all targets.
2. **Before.** The candidate head's computed confidence now.
3. **After.** The same evaluation with every entity in `T` treated as a
   recorded retraction: `0.0`, dominating its direct dependents under both
   combinators (the AC4 rule of trust propagation).
4. An impact is reported iff `after < before`. Candidates whose value does not
   move are counted in `unchanged`.
5. `loses_all_trust` iff `after == 0.0`. With a threshold `θ`,
   `crosses_threshold` iff `before >= θ > after` (the falling rule of the
   confidence tripwire).
6. Order: largest drop first, then smaller depth, then entity id.

## Design choice: one evaluator, one hypothesis

A first draft re-evaluated the `trust_breakdown` tree with the targets set to
zero. It was dropped: the breakdown is a tree expansion of the lineage DAG
with a node budget, and its `truncated` flag bubbles up to every ancestor of a
cut, so any cut made the whole preview approximate.

Instead the scalar evaluator in `src/db/trust.rs` (`eval_scalar`) takes a
*hypothesis*: a predicate over entities to treat as retracted. Existing callers
pass `NO_HYPOTHESIS` (always false), so their behavior is unchanged. The
preview calls the new `pub(crate)` `computed_confidence_if_retracted`, which
runs the evaluator twice at one coordinate: once with no hypothesis, once with
the targets. "After" is then the evaluator's own answer, memoized over the DAG,
with no second copy of the combine rules.

## Invariants (tested)

- **Agreement (proptest, 64 random DAGs, both combinators, all three missing
  policies, 1-2 targets):** each impact's `after` equals the computed
  confidence the database reports once the targets are actually retracted; a
  fact the preview does not report does not move; `impacts + unchanged` equals
  the live downstream closure; `after < before`; order is by drop.
- Hand-computed cases for weakest-link, noisy-OR two hops away, thresholds,
  ordering, old-version citations, multiple targets, edges as targets and as
  conclusions, already-deleted conclusions, and the depth bound.

## Errors

- `INVALID_ARGUMENT` for an empty target list, a threshold outside `[0, 1]`,
  or a zero `max_depth`.
- A not-found storage error if a target does not exist.

## Cost and safety

Read-only: no write, no new lock, no on-disk state, no background work. One
downstream closure per target version (bounded by `max_depth` and the lineage
entry limit, which set `truncated`) and two memoized trust evaluations per
candidate, each under one `historical` read guard. Compiled only with
`semantic-reasoning`.

## Not in scope

- An MCP tool. Issue #3995 records that feature-gated tools are listed but
  dead in every shipped build; a surface for this module waits for that
  decision.
- `AS OF` previews ("what would retracting X on Monday have done?").
- Previewing a supersession with a new confidence instead of a retraction.
