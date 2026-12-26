# Verification priority: which premise should I re-check first?

Status: implemented (experimental, `semantic-reasoning`)
Date: 2026-12-21

## Spark

An agent that keeps memory in AletheiaDB holds a conclusion it is about to
act on, and it can afford one or two tool calls to re-check the evidence.
Trust propagation tells it how confident the conclusion is. The
[trust breakdown](../guides/trust-propagation.md) tells it which facts feed
it. Neither tells it which fact is worth checking: the fact whose answer
moves the conclusion furthest, either way.

The retraction preview answers "what if this fact is wrong?" and the source
re-rating preview answers "what if this source is worse?". Both start from
the evidence and look down at the conclusions. This feature starts from one
conclusion and looks up: for each premise it reads, what the conclusion
becomes if a check confirms the premise and what it becomes if the check
refutes it. The spread between the two is the value of that check.

## API

`src/experimental/reasoning/retraction_preview.rs`, behind
`semantic-reasoning`. No new module, no new `crate::` path up the layer map.

```rust
use aletheiadb::experimental::reasoning::retraction_preview::VerificationQuery;

let plan = db.verification_priority(
    &VerificationQuery::new(conclusion).with_threshold(0.7),
)?;
// plan.confidence: the conclusion's computed confidence now.
for check in &plan.checks {
    // check.fact (from check.source, declared check.declared), check.depth hops
    // up; the conclusion becomes check.if_confirmed or check.if_refuted;
    // check.swing() is the spread; check.decisive: the answer decides the
    // side of 0.7.
}
```

Errors: `INVALID_ARGUMENT` for a threshold outside `[0, 1]` or not finite,
or `max_depth == 0`; not found if the conclusion does not exist. A
conclusion whose head is retracted or deleted has an empty plan with
confidence `0.0`.

## Rule

One transaction time `tt` (valid time now) for the walk and every
evaluation.

1. **Premises** are the live leaves of the conclusion's trust closure: walk
   up from the conclusion through the graph the trust evaluator reads
   (each fact's visible head, then that head's visible lineage sources, as
   in ADR-0076), at most `max_depth` hops. A fact reached with a live head
   and no visible lineage is a premise; its declared confidence is the
   value the evaluator reads. A retracted or deleted fact is not a premise
   (it already scores `0.0`). A conclusion with no visible lineage is its
   own premise, at depth 0.
2. **`if_confirmed`**: the conclusion's computed confidence with the
   premise's head re-rated to declared confidence `1.0` (the source
   re-rating hypothesis). Exactly what `computed_confidence` reports after
   the premise is rewritten with confidence `1.0`.
3. **`if_refuted`**: the conclusion's computed confidence with the premise
   treated as retracted (the retraction preview hypothesis: `0.0`,
   dominating its direct dependents). Exactly what `computed_confidence`
   reports after the premise is retracted.
4. **`swing`** = `if_confirmed - if_refuted`. Checks are ordered by swing,
   largest first, then smaller depth, then entity id.
5. **`decisive`**: a threshold is set and
   `if_refuted < threshold <= if_confirmed`: whichever way the check comes
   out decides which side of the line the conclusion lands on.
6. **`truncated`**: the walk stopped at `max_depth` with sources left
   unvisited; premises above the cut are not listed.

Under weakest-link, refuting any premise zeroes the conclusion, so the
ranking is driven by the upside: the weakest premise has the largest swing.
Under noisy-OR, a premise with independent corroboration has a small
downside, and the ranking tells the agent which single source carries the
conclusion.

## Design

Two `pub(crate)` helpers in `src/db/trust.rs`, both additive:

- `live_leaf_heads(entities, tt)`: each entity whose visible head is a live
  leaf, with head, declared confidence and provenance source. The existing
  `cited_leaves_from_source` now filters its output, so the leaf rule lives
  in one place.
- `computed_confidence_if_retracted_at(reference, tt, retracted)`: the
  retraction hypothesis at a caller-chosen coordinate;
  `computed_confidence_if_retracted` delegates with `tt = now`.

The upward walk batches each level through `trust_inputs_as_of`, the
one-hop view the trust-reach index is built from, so the premise set and
the evaluations read the same graph.

Cost: `max_depth` batched lookups for the walk, then four memoized scalar
evaluations per premise (two calls, each with a before and an after walk).
Read-only, no new lock, no stored state.

## Tests

`src/experimental/reasoning/retraction_preview/verification_tests.rs`
(written red first):

- weakest-link chain: the weakest premise ranks first, refuting zeroes;
- noisy-OR: a corroborated premise has a smaller swing than a lone one;
- decisive flag at a threshold, and not decisive when both outcomes sit on
  one side;
- the walk follows heads (a premise updated after it was cited reports the
  new head and its declared confidence);
- retracted premises are skipped, a leaf conclusion is its own premise, a
  retracted conclusion has an empty plan;
- edge premises, `max_depth` truncation, read-only, invalid arguments, not
  found;
- proptest over random lineage DAGs (both combinators, all three
  missing-confidence policies): the premise set equals a recursive oracle
  over the DAG, and every `if_confirmed` / `if_refuted` equals the computed
  confidence after the real update / real retraction.

## Not in this change

No MCP tool or HTTP route (the cohort is not in shipped builds, see
Lodestone #3995). No multi-premise plans (which pair of checks to run
together) and no cost model per source.
