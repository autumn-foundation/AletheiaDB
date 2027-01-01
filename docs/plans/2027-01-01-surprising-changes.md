# Surprising changes: what changed that I should not just believe?

Status: implemented (experimental, `semantic-temporal`)
Date: 2027-01-01

## Spark

The changefeed tells an agent what changed since its last session. The half-life reads
tell it how long facts of a kind last. Nothing puts the two together: an employer that
is replaced after three days arrives in the same list, and looks the same, as a price
that changes daily.

`recheck_schedule` covers the facts that have stood for too long. This covers the
opposite: the ones that did not stand for long enough.

## API

`src/experimental/temporal/half_life/surprise.rs`, behind `semantic-temporal`. The
`AletheiaDB` method is in the parent file, so there is no new `crate::` path up the
layer map.

```rust
let news = db.surprising_changes(&SurpriseQuery::new(cohort, last_session))?;
```

Errors: `INVALID_ARGUMENT` for a `since` after the time of the analysis, a `max_chance`
outside `(0, 1)`, a zero `limit`, `min_events` or `max_entities`, or an empty cohort name.

## Rule

**Lifespans** are those of the recheck schedule, one set per property: a run of equal
values on the valid timeline. A correction rewrites one and a restated value extends it.

**What is new.** A change counts if the write that states it was recorded after `since`,
and the record as it stood at `since` had no change of that property at that valid time.
So these are not new: a change that had been announced for a later date, and a corrected
value of a change that was known. Nor is a correction of the value before, which can make
an older restatement read as a change. A change that is recorded late is new.

**What it is judged by.** Only what was on record at `since`, with ages as of `since`. A
burst of early changes would otherwise raise the chance of early changes, and so hide
itself.

**The chance.** `1 - S(age)` from the usual survival curve is zero for any age younger
than the youngest past change, also if only one value was ever watched to that age. So
the new change is added to the past ones first: at every age up to its own there is one
more value at risk, and at its own age one more change.

If every past value was seen to its end, that makes the chance a rank: `(k + 1) / (n + 1)`
where `k` of `n` past values lasted no longer. If the new value is like the old ones, each
rank is equally likely, so at most `max_chance` of ordinary changes are listed. The smallest
possible chance is one in `n + 1`, so a few precedents cannot make anything surprising.

**Watched time** is as in the [volatility shift](2026-12-27-volatility-shift.md): from the
first record of a value, not from the `valid_from` it was given. A record that was loaded
at age five says nothing about how often younger values change.

**No verdict.** A change is `unjudged` if fewer than `min_events` values were watched to
its age, unless more than `max_chance` of them would have been replaced even sooner. Then
it is ordinary, whatever happens at that age.

## Limits

- It finds early changes, not wrong ones. It does not look at the values.
- Each change is judged alone. If a hundred changes are judged, about five are listed at
  the default when nothing is unusual.
- The share holds exactly if all past values were seen to their end, and otherwise
  approximately. In a store that grows fast, young values are overrepresented among those
  that change, so more are listed.
- An entity that changes often teaches as much per change as a calm one. Its own early
  changes are then ordinary, and so are those of the calm ones.
- A wrong write that is corrected with a new `valid_from` shows up as an early change.
  One that is corrected with its own `valid_from` does not show up; that is a correction,
  and `source_track_record` counts it.
- An entity that was deleted young is not reported. Its properties count as watched until
  then.
- An erased (crypto-shred) value is left out and counted.

## Cost

The history of every entity in the cohort is rebuilt once, and each property measured on
its own. An entity with new writes is measured three times. Judging a change is two binary
searches. Not a hot path; no benchmark.

10,000 nodes with 20 properties and 5 updates each took 1.0 seconds with no new writes,
and 1.1 seconds with all million changes new, against 0.2 for `knowledge_half_life`
(one test build, in memory).

## Tests

`src/experimental/temporal/half_life/surprise/tests.rs`:

- the rank property, and the promise of `max_chance`: out of twenty values, take each as the
  new one and count the alarms;
- a proptest over late, backdated and repeated writes against a day-by-day walk over the
  writes as issued, with the chance worked out day by day. In the same run, an answer as of a
  past time must equal the one given then;
- each rule for what is new, over the real write path.

`src/experimental/temporal/half_life/scope_tests.rs` asks this read too, and
`tests/half_life_e2e.rs` asks it again after the history has moved to disk.

## Not done

- No MCP tool (experimental cohorts ship in no build yet).
- No link to provenance: whether the source of an early change is often wrong is in
  `source_track_record`.
- No push form on a changefeed subscription.
