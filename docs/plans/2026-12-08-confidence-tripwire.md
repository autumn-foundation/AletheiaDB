# Confidence tripwire: tell a reader when a derived fact's trust crosses a line

Status: implemented (experimental, `semantic-reasoning`)
Date: 2026-12-08

## Spark

Three features already exist and have not met:

- the **changefeed** (`AletheiaDB::list_changes`, Issue #3216) says *which*
  facts changed in a transaction-time window;
- **derivation lineage** (`AletheiaDB::downstream_lineage`, Issue #3371) says
  which facts were derived from a fact;
- **trust propagation** (`AletheiaDB::computed_confidence_as_of`, Issue #3382)
  says how confident a derived fact is, as of any transaction time.

Computed confidence is lazy, so nothing is ever told when it moves. An agent
that keeps a summary built from ten sources learns that the summary's trust
fell to zero only if it happens to ask again. The tripwire answers the push
question with a pull: "between T1 and T2, which facts' computed confidence
crossed θ, and which upstream changes made them cross?"

## API

`src/experimental/reasoning/confidence_tripwire.rs`, behind
`semantic-reasoning` (it needs trust propagation, which lives there).

```rust
let report = db.confidence_tripwire(
    &TripwireQuery::new(0.5, t1, t2).with_watch(TripwireWatch::Falling),
)?;
for c in &report.crossings {
    // c.fact, c.before, c.after, c.direction, c.at, c.causes[..].change
}
// resume later with report.next_cursor
```

## Firing rule (the spec)

For each changefeed row `ch` in the page, at transaction time `t = ch.tt`:

1. Skip `Created` rows: nothing can be derived from a fact before it exists.
2. Candidates: the changed entity itself (depth 0) when the row is
   `Modified`, plus every fact in the downstream lineage closure of **every
   version** of the changed entity, with lineage `AS OF t`. Trust resolves a
   version-pinned reference to the visible head, so a fact that cites an old
   version of the entity still moves when the entity moves.
3. A candidate is evaluated only if it had a version recorded strictly before
   `t`. A fact that did not exist yet cannot cross.
4. `before = computed_confidence_as_of(fact, pred(t))`,
   `after = computed_confidence_as_of(fact, t)`, where `pred(t)` is the HLC
   instant just before `t`.
5. Falling crossing iff `before >= θ && after < θ`. Rising iff
   `before < θ && after >= θ`. At most one holds; equality with θ counts as
   "at or above" (the same side as a `min_computed` filter keeps).
6. Rows of one transaction that move the same fact collapse into one crossing
   with several causes (each with its lineage depth).

Invariants checked by tests and proptest: a crossing is never reported for a
fact whose before and after are on the same side of θ; a falling crossing has
`before > after`, a rising one `before < after`; the scan is deterministic and
cursor-resumable (two half pages equal one full page).

## Bounds

- `limit` changefeed rows per call (default 100, max 1000), resumable through
  the changefeed's own cursor.
- `max_depth` lineage hops (default 32). Each closure is capped at 1000
  entries; hitting a cap sets `report.truncated`.
- Cost per row: one history read, one closure per version, two trust
  evaluations per candidate. Read-only; no write-path hook.

## Non-goals and follow-ups

- No stored state and no background thread: a caller polls with a cursor. A
  push form can sit on the changefeed subscription (Issue #3375) later.
- No MCP tool yet. Adding one needs an access-control-matrix row
  (`read`) and a `BUDGETABLE_READ_TOOLS` decision.
- No ADR: the feature adds no storage, format, lock or error code; it only
  composes three public read APIs.
