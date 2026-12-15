# Corroboration audit: is the agreement behind a conclusion independent?

Status: implemented (experimental, `semantic-reasoning`)
Date: 2026-12-15

## Spark

Trust propagation's noisy-OR combinator (`1 - prod(1 - c_i)`) is the
"corroboration" combinator: more supporting facts raise confidence. The trust
guide states its approximation plainly: over a diamond, a shared ancestor's
influence is counted once per parent, so `noisy_or{b = 0.6, c = 0.6}` from one
shared `r = 0.6` computes `0.84`, not `0.6`.

That diamond is the normal shape of LLM memory. An agent reads one press
release, writes a summary, an entity extraction and a quote card from it, then
concludes from the three. Computed confidence reports three confirmations.
Nothing in the API could tell the agent (or the operator) that the
"corroboration" is one source echoing.

## API

`src/experimental/reasoning/corroboration.rs`, behind `semantic-reasoning`.

```rust
// One fact.
let c: Option<Corroboration> = db.corroboration(EntityId::Node(fact))?;
// c.fact (visible head), c.combinator, c.computed, c.adjusted, c.inflation,
// c.groups: Vec<EvidenceGroup { premises, shared_evidence, strongest }>,
// c.independent_lines(), c.contributing_premises()

// The whole store: every echo, largest inflation first.
let audit = db.corroboration_audit(
    &CorroborationQuery::new().with_limit(50).with_min_inflation(0.05),
)?;
// audit.findings, audit.facts_checked, audit.truncated
```

## Rule

For a live derived fact `F` (transaction time now, valid time now):

1. Premises: the sources cited by the lineage record of `F`'s visible head,
   with the contribution the trust evaluator combined for each.
2. Evidence of a premise: itself plus every fact the evaluator reads to compute
   it, transitively (each reference resolved to its visible head, only the
   head's lineage followed).
3. Evidence groups: connected components of "evidence sets intersect".
4. Adjusted: `F`'s combinator over each group's strongest contribution.
   Weakest-link is idempotent, so `adjusted == computed` there. Noisy-OR gives
   `max contribution <= adjusted <= computed`, equal to `computed` exactly when
   every group has one member.
5. A retracted or absent premise forces `0.0` under both combinators; then
   `adjusted == computed == 0`.
6. Inflation `= computed - adjusted`; an echo has inflation `> 0`.

Exactness: when each member of a group is a copy of one root at the root's
confidence, the group's true probability is the root's, which is its strongest
member. The guide's diamond adjusts to the exact `0.6`. Beyond that the
adjustment is a conservative heuristic, not possible-worlds inference (which is
#P-hard over general DAGs), and it corrects only `F`'s own combination; an
inflated noisy-OR premise is its own finding.

## Design choices

- **Connected components, not maximum independent sets.** "Most premises with
  pairwise-disjoint evidence" is set packing (NP-hard). Components are
  polynomial (union-find) and conservative: they never call correlated evidence
  independent.
- **Strongest member stands for the group.** Counting a correlated group once at
  its maximum is exact for copies and never exceeds the plain combination.
- **The evaluator's graph, not version-pinned lineage.** The value being audited
  is the evaluator's, so the evidence walk follows the same head-following reads
  edges as `trust_dependents` (ADR-0076). A premise corrected to cite a new
  source is read through its new justification.
- **Shared evidence names leaves.** Any shared ancestor implies shared leaves in
  an acyclic closure, and leaves are what an agent can check: the original
  sources.
- **One additive core helper.** `AletheiaDB::trust_combination` (pub(crate),
  `src/db/trust.rs`) returns the head's combinator, value and per-source
  contributions from one `eval_scalar` memo, so the module never re-implements
  the evaluator's rules (missing-confidence policies, domination).

## Cost and safety

Read-only. No write, no stored index, no on-disk format, no new lock. The reads
graph is one pass over lineage records under one `historical` read guard
(`trust_inputs_as_of`); each examined fact takes one more read guard for its
combination. Evidence is a BFS per premise: `O(premises x evidence)` per fact.
The audit examines every live derived fact; `limit` bounds the output only.

## Tests

`src/experimental/reasoning/corroboration/tests.rs`:

- the guide's diamond (0.84 -> 0.6, shared evidence `r`), independent sources
  (no inflation), evaluator agreement, one entity cited at two versions,
  premise-is-ancestor-of-premise, transitive bridge grouping;
- weakest-link never inflates, per-label policy picks the combinator,
  retracted premise, `Ignore`d missing confidence, leaf / retracted conclusion /
  unknown fact, a correction re-routing a premise's evidence;
- audit ordering, `limit` / `truncated`, `min_inflation`, nested echo reported
  on its own, empty store, bound validation;
- proptests: union-find grouping vs a connected-components oracle; adjustment
  bounds; end-to-end over random lineage DAGs vs the evaluator and an oracle
  grouping by dependency-closure intersection.

## Follow-ups

- No user surface yet: the shipped builds leave `semantic-reasoning` off (#3995).
  A reader-class MCP tool `corroboration` is the natural surface once that is
  decided.
- An opt-in `TrustCombinator::NoisyOrDeduplicated` that applies the adjustment
  recursively during evaluation would need an ADR (it changes computed values).
