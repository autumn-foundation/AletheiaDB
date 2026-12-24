# Trust Propagation: Computed Confidence over Lineage (Issue #3382)

Write-time [provenance](../../src/core/provenance.rs) confidence (Issue #3224)
stops at the first hop: a fact written directly from a source carries that
source's confidence, but the facts agents actually consume are **derived** — a
summary distilled from ten documents, an entity merged from three records, an
inference chained across prior inferences. Today a derived fact's confidence is
whatever its writer typed (invented, stale, or missing), and it never updates
when the evidence moves.

**Trust propagation computes over
[derivation lineage](derivation-lineage.md) (Issue #3371):** a derived fact
carries a **computed** confidence, inferred from its upstream evidence through a
declared, deterministic combination policy, with an explainable per-fact
breakdown and recomputation when the evidence changes. The writer-declared value
is kept **distinct** and is never overwritten.

> **Feature gate:** the whole feature lives behind the experimental
> `semantic-reasoning` ("Nova") cohort flag. It is compiled out entirely when
> the flag is off — zero write-path/read-path overhead — and never referenced
> from the write path or any non-trust read path. This wave is **Rust-API-only**;
> the MCP `trust_breakdown` surface is a designed, deferred follow-up.

## Declared vs computed — never conflated

`computed_confidence(reference)` returns a `ComputedConfidence`:

| Field | Meaning |
|-------|---------|
| `declared: Option<f64>` | The writer-asserted `provenance.confidence()`, **untouched**. `None` when none was written. |
| `computed: f64` | The value derived from upstream evidence under the active policy. |
| `has_lineage: bool` | `false` ⇒ the fact had no lineage, so `computed` simply equals its own declared/leaf value (nothing combined). |
| `combinator: Option<TrustCombinator>` | Which combinator produced `computed` (`None` for a leaf). |
| `has_missing_inputs: bool` | A contributing input had no confidence and a rule was applied (always flagged). |
| `has_retracted_inputs: bool` | A contributing input was retracted or absent (dominated toward `0.0`). |
| `truncated: bool` | The scalar walk hit the hard depth backstop (defence-in-depth; not normally reached). |

Computation is **lazy — never stored**. Every read recomputes from current
state, so a superseding write or an [Issue #3230](mcp-query-tool.md) retraction
of an upstream fact flows downstream **for free** (the staleness bound is zero),
and recorded history is never mutated.

## The two combinators

Given the set of *contributing* upstream confidences `c_1..c_n ∈ [0,1]` at a
derivation node:

| Combinator | Formula | Intuition |
|------------|---------|-----------|
| `WeakestLink` | `min(c_1..c_n)` | Conservative: a chain is only as strong as its weakest evidence. |
| `NoisyOr` | `1 − ∏_i (1 − c_i)` | Independence/corroboration: more supporting facts raise confidence. |

Both are deterministic, order-independent, and hand-computable. Worked example
for a node over `{0.9, 0.9, 0.3}`:

- weakest-link → `min = 0.3`.
- noisy-OR → `1 − (0.1)(0.1)(0.7) = 0.993`.

These are explicit approximations that treat evidence as **independent** per
policy — not full possible-worlds probabilistic semantics. Over a diamond DAG a
shared ancestor's value is computed once (memoized) but its influence is counted
in **each** parent under noisy-OR (the documented independence approximation), so
`noisy_or{b=0.6, c=0.6}` from a shared `r=0.6` is `0.84`, not `0.6`.

## Per-label policy + durable sidecar

A `TrustPolicy` declares the active `combinator` and the
`MissingConfidencePolicy`. Resolution per fact is **most-specific-wins**: a
per-label / per-edge-type override, else the database default. The `Default` is
the conservative `WeakestLink` + `Zero`.

```rust
use aletheiadb::AletheiaDB;
use aletheiadb::core::lineage::LineageRef;
use aletheiadb::experimental::reasoning::trust_propagation::{
    ComputedConfidenceFilter, MissingConfidencePolicy, TrustOptions, TrustPolicy,
};

let db = AletheiaDB::new()?;

// Database-wide default.
db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))?;

// Per-label override (wins for facts with this label / edge-type).
db.set_trust_policy_for_label("Merge", TrustPolicy::weakest_link(MissingConfidencePolicy::Ignore))?;

// Discover the active policies (label-sorted).
let view = db.list_trust_policies();

// Read computed confidence.
let cc = db.computed_confidence(reference)?;    // as of now
let cc_then = db.computed_confidence_as_of(reference, t)?; // as recorded at tx-time t
// Or resolve the current version of an entity directly:
let cc_node = db.node_computed_confidence(node_id)?;
```

Policies are held in a `TrustRegistry` that is **entirely off the data write
path** (a leaf, like the snapshot registry). It is durably persisted to
`{data_dir}/trust_policy.json` when index persistence is enabled (atomic
temp→fsync→rename→parent-fsync; a corrupt/future-version sidecar is quarantined
to `*.corrupt` and startup proceeds with an empty registry — it never bricks
startup), and in-memory-only for the ephemeral `AletheiaDB::new()`. A policy set
**after** the facts already exist is honored on the **next** read — nothing is
stored, so evaluation always reflects the current policy.

## Explainability: `trust_breakdown`

`trust_breakdown(reference, &TrustOptions)` returns the computation tree: each
upstream fact's `reference`, `status`, resulting `confidence`, its `source`
classification, the `combinator` applied at that node, and its `children` —
bounded by `max_depth` and `max_nodes` with a `truncated` signal.

```rust
let bd = db.trust_breakdown(reference, &TrustOptions::new().with_max_depth(4));
```

- **Truncation is honest:** the caps govern how many nodes are *serialized*,
  never how many confidences are *combined*. A truncated node still reports its
  **full-accuracy** `confidence` (the breakdown reads from a single shared memo
  computed for the whole closure — an O(n) build).
- **`max_nodes` counts descendants:** the root is always emitted and does not
  count, so `max_nodes = N` serializes up to `root + N` nodes.

## Retraction & missing-confidence rules

Per-upstream contribution:

| Upstream state | `ConfidenceSource` | Contribution |
|----------------|--------------------|--------------|
| Root with declared confidence | `Declared` | its confidence |
| Intermediate derivation | `Computed` | recursively computed |
| Root written without confidence | `Missing` | per `MissingConfidencePolicy` (`Zero` → 0.0 / `Neutral` → 0.5 / `Ignore` → dropped), **always flagged** |
| Valid-time retracted (ended as of now) | `Retracted` | **0.0, dominates** |
| Deleted / dangling in current state | `Absent` | **0.0, dominates** |

**Retraction/absence dominates under BOTH combinators.** When any direct
contributor at a node is `Retracted` or `Absent`, the node **short-circuits to
`0.0`** — implemented by an **explicit terminal-child check** in the node
combine step, *not* by relying on `0.0` being a noisy-OR identity term (under
noisy-OR a positional `0.0` would be absorbed by a live sibling, e.g.
`noisy_or{retracted 0.0, live 0.9} = 0.9`). The cap is **local** to the node with
the terminal contributor: the resulting `0.0` flows to the parent as an ordinary
value, while `has_retracted_inputs` bubbles up the whole subtree. `Retracted` and
`Absent` are **distinct** classifications so the explanation tells "we withdrew
this as of a valid time" apart from "this is gone".

## Bi-temporal AS OF (transaction time and valid time are independent axes)

`computed_confidence_as_of(reference, T)` evaluates the policy over lineage +
confidences **as recorded at transaction time `T`**:

- Each contributing reference's confidence is read from the entity's **head as
  recorded at `T`** (the latest version with tx-time start `<= T`), which makes
  the now-eval reactive (head = current) and the as-of eval revision-stable
  (head as recorded at `T`). The version pinned in the `LineageRef` only sets the
  reference's Current-vs-Superseded status; the confidence is not read from it.
- **No-op AS OF:** with `T` at or after the latest transaction time, the result
  equals the unscoped `computed_confidence`.

**Valid-time terminality is keyed on an explicit valid-time coordinate**
(Issue #3382). Transaction time and valid time are **independent** axes: `T`
scopes *which recorded version is visible*, while the valid-time coordinate
scopes *terminality*. A fact whose valid interval has *ended at the coordinate*
(`valid_to <= valid_now`) is `Retracted`; a fact retracted **effective-after**
the coordinate (still valid there) or holding a naturally-bounded interval that
**contains** the coordinate is **live** and contributes its confidence. The
coordinate flows through the whole recursive lineage closure, so every upstream
fact is judged terminal-or-not at the same valid time.

Supply the coordinate via
`computed_confidence_as_of_bitemporal(reference, valid_time, T)` (scalar) or
`TrustOptions::with_as_of_valid_time(valid_time)` (breakdown). **Omitting it
defaults the coordinate to wallclock `time::now()`, reproducing the prior
behavior exactly:** `computed_confidence` evaluates at `(now, now)`, and
`computed_confidence_as_of(reference, T)` evaluates valid time at `now` while
scoping transaction time to `T`.

```rust
// Evaluate terminality as it stood at an earlier valid-time coordinate:
// a fact whose interval has since ended is still live at `earlier`.
let cc = db.computed_confidence_as_of_bitemporal(reference, earlier, tt)?;

// Same axis in the explainable breakdown:
let bd = db.trust_breakdown(
    reference,
    &TrustOptions::new().with_as_of_valid_time(earlier),
);
```

A version that merely **predates** `T` (not yet recorded at `T`) is `Absent` and
contributes `0.0`, but is **not** a retraction and does not flag
`has_retracted_inputs` — this transaction-time carve-out is unaffected by the
valid-time coordinate.

## Cycle & depth safety

Cycles are impossible by construction (lineage version-space is a DAG — see the
[lineage guide](derivation-lineage.md)). Defence-in-depth adds a DFS
visited/stack guard, per-version memoization (a diamond DAG evaluates each shared
ancestor once), and a hard scalar recursion ceiling (`SCALAR_MAX_DEPTH = 1024`,
distinct from the caller-facing `max_depth` default of 32). Beyond the scalar
ceiling the value is computed conservatively from what was reached and the result
is flagged `truncated` — never over-trusted.

## Predicate & fusion (AC7)

`ComputedConfidenceFilter` (`min`/`max`, inclusive; an inactive filter matches
everything) filters reads/traversal results by computed confidence and composes
with the declared-confidence
[`ProvenanceFilter`](../../src/core/provenance.rs) — both AND together:

```rust
db.computed_confidence_matches(reference, &ComputedConfidenceFilter::at_least(0.5))?;
db.passes_confidence_filters(reference, Some(&provenance_filter), &computed_filter)?;
let kept = db.filter_by_computed_confidence(&references, &ComputedConfidenceFilter::range(0.5, 1.0))?;
```

Computed confidence is also exposed as a fusion signal for provenance-weighted
retrieval (Issue #3372, behind both feature flags); #3372 owns the fusion
mechanics — this only supplies the signal.

## Confidence tripwire: who crossed the line, and why

Computed confidence is never stored, so nothing announces when it moves.
`AletheiaDB::confidence_tripwire`
([`confidence_tripwire.rs`](../../src/experimental/reasoning/confidence_tripwire.rs))
answers "between T1 and T2, which facts' computed confidence crossed θ, and which
upstream changes moved them?" It reads one changefeed page, follows the
[trust reach](#trust-reach-whose-confidence-reads-this-fact) of every changed
fact, and compares each reached fact's
computed confidence just before and at the change:

```rust
use aletheiadb::experimental::reasoning::confidence_tripwire::{TripwireQuery, TripwireWatch};

let report = db.confidence_tripwire(
    &TripwireQuery::new(0.5, since, time::now()).with_watch(TripwireWatch::Falling),
)?;
for c in &report.crossings {
    // c.fact fell from c.before to c.after at c.at;
    // c.causes[i].change is the changefeed row, c.causes[i].depth its lineage hops.
}
// Resume with report.next_cursor.
```

Falling means `before >= θ > after`; rising means `before < θ <= after`. A fact
that did not exist before the change never trips, a fact citing an *old*
version of a changed source still trips (trust follows the visible head), and
one transaction that moves several sources of the same fact gives one crossing
with several causes. It is read-only and stateless: poll it with the cursor.
Design: [plan](../plans/2026-12-08-confidence-tripwire.md).

## Retraction preview: what loses trust if I retract this?

The tripwire reports a drop after it happens. `AletheiaDB::preview_retraction`
([`retraction_preview.rs`](../../src/experimental/reasoning/retraction_preview.rs))
answers before the write: for every live conclusion whose confidence reads the
facts you are about to retract
([trust reach](#trust-reach-whose-confidence-reads-this-fact)), its computed confidence now and what it would be after.

```rust
use aletheiadb::core::id::EntityId;
use aletheiadb::experimental::reasoning::retraction_preview::RetractionPreviewQuery;

let preview = db.preview_retraction(
    &RetractionPreviewQuery::new([EntityId::Node(source)]).with_threshold(0.5),
)?;
for i in &preview.impacts {
    // i.fact falls from i.before to i.after, i.depth hops below a target;
    // i.loses_all_trust, i.crosses_threshold.
}
// preview.unchanged counts conclusions that read a target but keep their value.
```

The targets are treated exactly like recorded retractions: each contributes
`0.0` and dominates its direct dependents under both combinators. So a summary
that cites a target directly drops to `0.0`, while under noisy-OR a conclusion
two hops away with independent evidence keeps part of its trust. The "after"
value comes from the same evaluator as `computed_confidence`, so it is what
that call reports once the retraction lands. Nothing is written.
Design: [plan](../plans/2026-12-11-retraction-preview.md).

## Source re-rating preview: what if this source is wrong?

Retraction is the extreme answer to bad evidence. More often an agent learns
that a whole source is less reliable than it thought, or more.
`AletheiaDB::preview_source_rating` (in
[`retraction_preview.rs`](../../src/experimental/reasoning/retraction_preview.rs))
answers "what if every claim from this source had confidence `c`?" before
anything is rewritten:

```rust
use aletheiadb::experimental::reasoning::retraction_preview::SourceRatingQuery;

let preview = db.preview_source_rating(
    &SourceRatingQuery::new("scraper", 0.2).with_threshold(0.7),
)?;
// preview.rated: the scraper's facts the evaluator reads (cited leaves).
for i in &preview.impacts {
    // i.fact moves from i.before to i.after; i.crossing is Falling or Rising
    // when it crosses 0.7. Largest change first.
}
```

Only the facts whose declared confidence the evaluator reads are re-rated:
live leaves (no visible lineage) that some conclusion cites, whose visible
head has provenance source exactly `source`. A derived fact's own declared
confidence is never read, so it is not re-rated. The "after" value is what
`computed_confidence` reports once each rated fact is rewritten with
confidence `c`. Nothing is written.
Design: [plan](../plans/2026-12-20-source-rating-preview.md).

## Verification priority: which premise should I re-check first?

The previews above start from evidence and look down. An agent about to act on
one conclusion, with budget for one or two tool calls to re-check its
evidence, needs the other direction. `AletheiaDB::verification_priority` (in
[`retraction_preview.rs`](../../src/experimental/reasoning/retraction_preview.rs))
ranks the conclusion's premises by how far checking each one could move it:

```rust
use aletheiadb::experimental::reasoning::retraction_preview::VerificationQuery;

let plan = db.verification_priority(
    &VerificationQuery::new(conclusion).with_threshold(0.7),
)?;
// plan.confidence: the conclusion's computed confidence now.
for check in &plan.checks {
    // check.fact (check.source, check.declared), check.depth hops up:
    // the conclusion becomes check.if_confirmed if the check confirms it and
    // check.if_refuted if it refutes it; check.swing() is the spread, and
    // check.decisive says the answer decides the side of 0.7.
}
```

The premises are the live leaves the evaluator reads for the conclusion,
found by walking up the same head-following graph as trust reach. "Confirmed"
is the premise rewritten with confidence `1.0`; "refuted" is the premise
retracted. Both values are what `computed_confidence` reports after that real
write. Under weakest-link, refuting any premise zeroes the conclusion, so the
weakest premise ranks first; under noisy-OR, a premise with independent
corroboration swings less than one that carries the conclusion alone.
Nothing is written.
Design: [plan](../plans/2026-12-21-verification-priority.md).

## Trust reach: whose confidence reads this fact?

Derivation lineage is version-pinned; computed confidence is not. The evaluator
resolves every reference to the entity's visible head and follows the head's
lineage, so once a fact is corrected with new justification the two graphs
part ways: if `C` cites `B@v1` and `B` is corrected to `B@v2` derived from `A`,
`C`'s confidence runs `C -> B@v2 -> A`, yet `downstream_lineage(A)` never
reaches `C`. `AletheiaDB::trust_dependents`
([`trust_reach.rs`](../../src/experimental/reasoning/trust_reach.rs)) walks the
graph the evaluator walks:

```rust
use aletheiadb::core::id::EntityId;
use aletheiadb::experimental::reasoning::trust_reach::TrustReachQuery;

let reach = db.trust_dependents(&TrustReachQuery::new([EntityId::Node(a)]))?;
for d in &reach.dependents {
    // d.fact reads `a` at d.depth hops, through d.via; d.head is its visible head.
}
// .with_as_of(tt) evaluates the graph at a past transaction time;
// reach.truncated says max_depth left readers unvisited.
```

A fact reads another iff its visible head is live and that head's visible
lineage cites some version of it. A retracted or deleted intermediate stops the
walk, because the evaluator stops there too, and a head-following cycle is
visited once. The retraction preview and the confidence tripwire take their
candidates from this walk, so neither misses a conclusion that sits behind a
correction (Issue #4042). Design: [plan](../plans/2026-12-14-trust-reach.md),
[ADR-0076](../adr/0076-trust-candidates-follow-the-evaluator.md).

## Corroboration audit: is this agreement independent?

Noisy-OR treats every premise as independent evidence, so a shared ancestor is
counted once per premise that reads it (the approximation documented above).
An agent that writes three summaries of one press release and concludes from
the three reports `1 - 0.4^3 = 0.936` for what is one `0.6` source.
`AletheiaDB::corroboration` and `AletheiaDB::corroboration_audit`
([`corroboration.rs`](../../src/experimental/reasoning/corroboration.rs))
find those echoes:

```rust
use aletheiadb::experimental::reasoning::corroboration::CorroborationQuery;

// One fact: its premises grouped by overlapping evidence.
if let Some(c) = db.corroboration(fact)? {
    // c.computed (what computed_confidence says), c.adjusted (each evidence
    // group counted once), c.inflation, c.independent_lines(),
    // c.groups[i].shared_evidence (the leaf facts the group's members share)
}

// The whole store: echoes, largest inflation first.
let audit = db.corroboration_audit(&CorroborationQuery::new().with_min_inflation(0.05))?;
```

Two premises are correlated when the facts the evaluator reads to compute them
(each followed through its visible head, the walk `trust_dependents` makes in
reverse) intersect; evidence groups are the connected components of that
relation. The adjusted value combines each group's strongest contribution once.
Under weakest-link a duplicate cannot lower a minimum, so `adjusted ==
computed`; under noisy-OR `adjusted <= computed`. When a group's members are
copies of one source the adjusted value is exact: the `0.84` diamond above
adjusts to `0.6`. It corrects only the fact's own combination; an inflated
noisy-OR premise is reported as its own finding. Read-only. Design:
[plan](../plans/2026-12-15-corroboration-audit.md).

## Breaking sets: how many premises must be wrong?

Two conclusions can both compute `0.9` while one hangs from a single source and
the other survives losing any two. `AletheiaDB::breaking_sets` (in
[`corroboration.rs`](../../src/experimental/reasoning/corroboration.rs)) tells
them apart. It is the minimal-cut-set question of fault tree analysis, asked of
a derivation:

```rust
use aletheiadb::experimental::reasoning::corroboration::BreakingSetQuery;

let found = db.breaking_sets(&BreakingSetQuery::new(conclusion, 0.7))?;
match found.resilience() {
    Some(0) => { /* already below 0.7 */ }
    Some(n) => { /* n premises must be wrong; found.sets names which */ }
    None => { /* more than found.searched_size premises must be wrong */ }
}
```

The premises are the live leaves the evaluator reads for the conclusion. A
**breaking set** is a set of them that, discredited together, puts the
conclusion strictly below the threshold; the sets listed are minimal, so no
member can be left out. "Discredited" means read at confidence `0.0`, and
`set.confidence` is what `computed_confidence` reports once every member is
rewritten at `0.0`. That is milder than a retraction, which zeroes every direct
dependent even under noisy-OR (see
[the retraction rules](#retraction--missing-confidence-rules)) and so makes any
directly cited premise a breaking set of one.

Under weakest-link every premise below the conclusion is a breaking set of
one. Noisy-OR is where the count says something: three summaries of one `0.6`
source compute `0.936` and still fall with that one source, while three
independent `0.6` sources (also `0.936`) need two failures to drop below `0.7`.

The number of candidate sets grows combinatorially, so the search is bounded by
`max_size` (default 3) and `max_evaluations` (default 10,000). Sizes are
searched in order, and `searched_size` is the largest one finished, so a `None`
is a proven lower bound. Read-only. Design:
[plan](../plans/2026-12-22-breaking-sets.md).

## Performance

Computed confidence for a fact with a ≤100-node lineage closure completes well
within the temporal-reconstruction budget; single-fact declared-confidence reads
are unaffected. The opt-in on-cost is quantified by
`benches/trust_propagation.rs` (Criterion, gated `semantic-reasoning`), sampling
`computed_confidence` and `trust_breakdown` over a fixed fixture. Zero-overhead
when the feature is disabled is guaranteed by construction and verified via
`cargo build --no-default-features`.

## See also

- [Derivation lineage](derivation-lineage.md) — the fact-to-fact structure this
  computes over (Issue #3371).
- [Design doc](../plans/2026-07-20-trust-propagation.md) — the locked design,
  test matrix, and reconciliation notes.
