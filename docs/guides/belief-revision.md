# Belief-Revision Audit

> **Experimental feature.** Gated on the `semantic-temporal` cohort flag
> (`aletheiadb = { version = "0.5", features = ["semantic-temporal"] }`).
> APIs in this cohort are still evolving.

## What it is

A **belief-revision audit** walks a single node's or edge's already-stored
bi-temporal version history and classifies *each transition*, so a caller — or
an LLM — can answer *"why does the database now say Y when it used to say X,
and who says so?"* in one call, instead of stitching together
`get_node_history` and per-version provenance lookups by hand.

It is a **pure read**: no writes, no storage-format change. The result is fully
determined by `(entity, options, as-of transaction time)` — running the same
audit twice at the same coordinate returns byte-identical output.

## Why it exists

An append-only bi-temporal store already records everything needed to explain a
change of mind — valid time, transaction time, and provenance — but that signal
is scattered across the version chain. This audit turns it into a single,
falsifiable classification so downstream reasoning (or a human auditor) can
distinguish *"the world changed"* from *"we corrected our record."*

## Classification

Each revision is classified purely from bi-temporal interval geometry and the
version's provenance (never NLP over free text). For versions ordered
oldest-first:

| Class | Rule |
|-------|------|
| `InitialAssertion` | the first visible version |
| `Retraction` | the version's valid interval is **closed** (`valid_to != ∞`) — a delete tombstone or a valid-time retraction |
| `Reaffirmation` | value unchanged vs. predecessor **and** provenance `source` is present and differs |
| `WorldChange` | value changed and `valid_from` advanced beyond every prior `valid_from` — the fact itself changed |
| `Correction` | value changed but `valid_from` did **not** advance — a later transaction-time rewrite or backfill of a same-or-earlier valid period |

Precedence is strict and evaluated top to bottom. A backfill of a previously
unrecorded earlier interval is classified `Correction` (a deliberate reading of
the acceptance criteria — there is no sixth `backfill` class).

## Rust API

```rust
use aletheiadb::experimental::temporal::belief_revision::RevisionOptions;
use aletheiadb::core::id::EntityId;

let options = RevisionOptions::new()
    .with_limit(100);                 // optional: cap revisions returned
    // .with_property_key("email")    // optional: scope to one property
    // .with_as_of_transaction_time(ts)

let log = db.belief_revisions(EntityId::Node(node_id), &options)?;

for rev in log.revisions() {
    println!("{:?}: {:?}", rev.class, rev.changes);
}

// Per-revision confidence, aligned with `revisions()`
let trajectory: Vec<Option<f64>> = log.confidence_trajectory();
```

Errors follow the structured code contract: `NOT_FOUND` for an unknown entity,
`INVALID_ARGUMENT` for a `limit` of 0 or an unknown `property_key`.

## MCP tool surface

The `get_belief_revisions` tool exposes the same audit over MCP (requires the
`semantic-temporal` feature; returns `FAILED_PRECONDITION` with a
`required_feature` when the cohort is not compiled in). It returns the
classified revision sequence plus the confidence trajectory. See the MCP tool
reference in [mcp-query-tool.md](mcp-query-tool.md).

## Decision review: was I wrong, or did the world move on?

`review_decision` asks the same question of a *conclusion* that declared its
[derivation lineage](derivation-lineage.md). Each premise it cites is judged at
the moment the conclusion is about, against what was on record when it was
written and what is on record now:

| Verdict | Meaning |
|---------|---------|
| `holds` | true then, still true |
| `outdated` | true then; the world has changed since, so decide again |
| `mistaken` | agreed with the record then; the record was corrected later |
| `overlooked` | the record already said otherwise when the decision was written |
| `withdrawn` | the premise was deleted later, or retracted from its start |
| `unresolved` | a needed version has left the hot tier, or a differing value was crypto-shred erased |

```rust
use aletheiadb::experimental::temporal::belief_revision::DecisionReviewQuery;

let review = db.review_decision(&DecisionReviewQuery::new(conclusion_ref))?;
if let Some(verdict) = review.verdict {
    println!("worst premise: {}", verdict.as_str());
}
for f in &review.findings {
    println!("{:?} ({} hops up): {}, see {:?}", f.premise, f.depth, f.verdict.as_str(), f.on_record);
}
```

- The walk covers the whole upstream closure (`with_max_depth`, `with_limit`
  bound it; `truncated` says a bound was hit). A premise of an intermediate
  note is judged at the note's own time, not the conclusion's.
- The moment judged is the later of the two versions' `valid_from`.
- `overlooked` includes a revision that committed between the decider's read
  and its write; `on_record_since` shows how close it was.
- `verdict` is `None` for a version with no lineage. That is not `holds`.
- Lineage is in memory only, so decisions from before a restart cannot be
  reviewed ([limitations](derivation-lineage.md#limitations-v1)).

## Semantics & caveats

- A property-scoped audit reports each surviving revision with the
  **entity-level** classification, not a per-property re-classification.
- `as_of_transaction_time` filtering relies on versions being appended in
  transaction-time-monotonic order.
- A valid-time retraction renders its `changes` as the predecessor's properties
  "removed", meaning *no longer asserted after `valid_to`* — the stored values
  are **not** erased and remain readable `AS OF` a time before `valid_to`.

## See also

- Source: `src/experimental/temporal/belief_revision.rs`
- Design plan: [../plans/2026-07-18-3362-belief-revision-audit.md](../plans/2026-07-18-3362-belief-revision-audit.md)
- Decision review plan: [../plans/2026-12-23-decision-review.md](../plans/2026-12-23-decision-review.md)
- [Knowledge Half-Life](knowledge-half-life.md) reuses this classifier as its event oracle
- [Contradiction Genealogy](contradiction-genealogy.md)
