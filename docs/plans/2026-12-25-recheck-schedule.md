# Recheck schedule: which facts should I check again, and when?

Status: implemented (experimental, `semantic-temporal`)
Date: 2026-12-25

## Spark

[Knowledge half-life](../guides/knowledge-half-life.md) learns how long facts of
a kind last, and version history records when each fact was last stated. Nothing
joined them. `fact_freshness` and `staleness_inventory` go by age alone, so an old
fact that was checked yesterday stays on the worklist, and checking it changes
nothing. Spaced repetition solves the same problem for human memory: each review
moves the next one.

## API

`src/experimental/temporal/half_life/recheck.rs`, behind `semantic-temporal`. The
`AletheiaDB` method is in the parent file, so there is no new `crate::` path up
the layer map.

```rust
let schedule = db.recheck_schedule(&RecheckQuery::new(cohort).with_floor(0.8))?;
```

Errors: `INVALID_ARGUMENT` for a floor outside `(0, 1)`, a zero `limit`,
`min_events` or `max_entities`, or an empty cohort name.

## Rule

`S` is the cohort's Kaplan-Meier survival curve. A fact that began at `since` and
was last confirmed at age `c` is still true at age `t` with probability
`S(t) / S(c)`. It is due at the first age where that is at or below the floor. A
curve that never falls that far gives no date.

`S(c)` is never zero: the fact is itself in the cohort, still alive at an age of
at least `c`.

**The timeline.** Each write says what is true from its `valid_from` until the
next write's; a later write with the same `valid_from` replaces the earlier one. A
lifespan is a run of equal values. So a correction rewrites a lifespan, a restated
value extends it, and a change or a retraction ends it. A fact retracted from its
own start was never true and is not a lifespan.

**What a write states.** An update is a patch: the stored version also carries
every value the patch left alone. For a property cohort, a write counts only if it
changed that property, or if it changed nothing at all, which can only mean "this
is still so".

**What confirms a fact.** The write in force on the timeline now. A write that
restates the value for an earlier time extends the lifespan backwards, but it says
nothing new about the present, so it does not move the date.

## Differences from `knowledge_half_life`

The two read the same history, but `recheck_schedule` derives its own lifespans,
and reports them in `stats`:

- A write that restates the same record ends a lifespan in `knowledge_half_life`
  for a label or edge-type cohort. Here that would be self-defeating: the more
  often facts are checked, the shorter they would seem to live, and the more often
  they would come due (Issue #4204).
- A backdated correction before a later value is left out there: it neither starts
  nor ends a lifespan (Issue #4195). Here it rewrites the past, so it can split a
  past lifespan in two.

`knowledge_half_life` keeps its behavior; this change does not touch its rules.

## Limits

- It assumes that changes get recorded. A cohort whose changes nobody notices
  looks longer-lived than it is, and its dates come late.
- Every fact of a cohort shares one curve. A curve from few events has few steps,
  so dates cluster on them.
- Confirming one property means writing only values that already hold. A patch that
  restates one value and changes another confirms neither the first nor the rest.
- Hot tier only: an entity whose oldest versions went cold is skipped and counted.
- Crypto-shred erased values cannot be compared. They are left out and counted,
  and a write that changed only erased values reads as a restatement.
- Store-wide, across namespaces: an operator's worklist, not a scoped read.

## Cost

One history rebuild per entity in the cohort, then a sort. On 10,000 nodes with 5
writes each, a test build on 4 cores took 0.06 s, about the same as
`staleness_inventory`. Not a hot path; no benchmark.

`KmCurve::survival_at` is now a binary search, because the schedule calls it twice
per fact. Its results are the same.

## Tests

`src/experimental/temporal/half_life/recheck/tests.rs`: dates, forecasts,
confirmation, scope and bounds, erased values, and three proptests:

- whole-record lifespans, and the confirming write, against point-in-time reads
  over random patches, backfills, scheduled writes and retractions;
- property lifespans against the patches as issued;
- due ages against a scan of the curve.

## Not done

- No MCP tool (experimental cohorts ship in no build yet).
- No namespace scope.
- No weighting by how much depends on a fact. `verification_priority` ranks the
  premises of one conclusion by that.
