# Breaking sets: how many premises must be wrong before a conclusion falls?

Status: implemented (experimental, `semantic-reasoning`)
Date: 2026-12-22

## Spark

Computed confidence is one number, and two very different conclusions can share
it. One hangs from a single source quoted three times; the other survives
losing any one of three independent sources. An agent about to act on `0.936`
cannot tell which it holds.

The corroboration audit says whether the agreement is independent. The
retraction preview says what one named fact brings down. Neither says how many
facts have to fail at once, or which combination is the weak point.
Reliability engineering has a name for this: the minimal cut sets of a fault
tree. A lineage DAG with a min / noisy-OR combinator at each node is a fault
tree with confidences on it.

## API

`src/experimental/reasoning/corroboration.rs`, behind `semantic-reasoning`. No
new module, no new `crate::` path up the layer map, no change to
`src/db/trust.rs`.

```rust
let found = db.breaking_sets(
    &BreakingSetQuery::new(conclusion, 0.7)
        .with_max_size(4)
        .with_max_evaluations(50_000),
)?;
// found.confidence, found.premises
// found.sets: Vec<BreakingSet { premises, confidence }>, smallest first
// found.resilience(): Option<usize>, found.searched_size, found.truncated
```

Errors: `INVALID_ARGUMENT` for a threshold outside `(0, 1]`, or a size or
budget that is zero or above its maximum; not found for an unknown conclusion.

## Rule

One transaction time, also used as the valid time, for every evaluation.

1. **Premises**: the live leaves (no visible lineage) the trust evaluator reads
   for the conclusion. A conclusion with no lineage is its own premise.
2. **Discredited**: the premise's head is read as declared confidence `0.0`
   (the source re-rating hypothesis, at zero).
3. **Breaking set**: a set of premises that, discredited together, puts the
   conclusion's computed confidence strictly below the threshold.
4. **Minimal**: no proper subset breaks the conclusion.
5. The empty set is the only minimal set of a conclusion already below the
   line, a retracted or deleted one included.

**Monotonicity.** Lowering one input never raises a minimum or a noisy-OR, and
a missing confidence under `Ignore` that becomes `0.0` can only lower its
parent (an all-ignored parent goes from the neutral `0.5` to `0.0`). By
induction over the DAG, discrediting more premises never raises the
conclusion. So every superset of a breaking set breaks, and the minimal sets
describe all breaking sets.

## Design choices

- **Discredit, not retract.** A retracted input zeroes its direct dependents
  under both combinators, so with retraction every directly cited premise is a
  breaking set of one and corroboration disappears from the answer.
- **The evaluator reports the premises.** The re-rating hypothesis is asked
  about each live leaf the evaluator reads. Recording those questions gives the
  premise set, with no second graph walk that could drift from the evaluator.
- **Exact and bounded, not greedy.** Finding a smallest cut set is NP-hard in
  general, and a greedy answer could overstate resilience. The search goes size
  by size, skips supersets of sets already found, and reports `searched_size`,
  so a budget cut leaves a true lower bound and never a wrong minimum.
- **Minimality needs no check.** All smaller sizes are searched first, so a
  candidate that breaks and contains no found set is minimal.

## Cost and safety

Read-only: no write, no stored index, no new lock. With `p` premises, size `k`
has `C(p, k)` candidates, each one what-if evaluation of the conclusion's
closure. `max_evaluations` (default 10,000) bounds the total. The `historical`
read guard is taken per evaluation, so writers are not held out for the length
of a search.

## Tests

`src/experimental/reasoning/corroboration/breaking_tests.rs`:

- one source behind three summaries, three independent sources, sets of
  different sizes under mixed per-label policies, agreement with real writes;
- strict threshold, leaf / edge / retracted / unknown conclusions, edge
  premises, an `Ignore`d missing confidence, size bound, budget bound at each
  boundary, argument validation;
- proptest of the pure search against a check of every subset, for random
  monotone predicates;
- proptest over random lineage DAGs and both combinators: premises and minimal
  sets equal an exhaustive model of the evaluator's rule, and really rewriting
  one set at `0.0` yields the predicted value.

## Not in this change

No MCP tool or HTTP route (shipped builds leave the cohort off, #3995). No
store-wide "most fragile conclusions" audit.
