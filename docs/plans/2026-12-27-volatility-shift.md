# Volatility shift: is this kind of fact changing faster than it used to?

Status: implemented (experimental, `semantic-temporal`)
Date: 2026-12-27

## Spark

`knowledge_half_life`, `fact_freshness` and `recheck_schedule` all pool a cohort's
whole history. They assume that facts change at the rate they always did, and
nothing in the database checks that. If the rate has moved, the half-life describes
a past that is gone and the recheck dates are wrong.

## API

`src/experimental/temporal/half_life/shift.rs`, behind `semantic-temporal`. The
`AletheiaDB` method is in the parent file, so there is no new `crate::` path up the
layer map.

```rust
let shift = db.volatility_shift(&VolatilityShiftQuery::new(cohort, split))?;
```

Errors: `INVALID_ARGUMENT` unless `from < split < to <= now`, or for a `min_z` that is
not a positive number, a zero `min_events` or `max_entities`, or an empty cohort name.

## Rule

**Lifespans** are those of the recheck schedule: a run of equal values on the valid
timeline. A correction rewrites one, a restated value extends it, and a change, a
retraction or a delete ends it.

**Periods.** The first is `(from, split]` and the second `(split, to]`, in valid time.
A lifespan that crosses the split counts in both, in each for the ages it had there.

**Watched time.** A lifespan is watched from the later of its valid start and the
first record of that start. A fact loaded on Friday and true since 2010 did not
prove itself calm for years. It was loaded because it had lasted, and the values
before it were not. This is left truncation. Counting that time would make every
period before an import look calm and every one after it `Faster`.

**The test** is the log-rank test with delayed entry. At each age at which something
changed, take the facts at risk on each side. If the split made no difference, the
changes fall on the sides in proportion. Summed over ages, that gives the expected
count and its variance, and `z` is the difference in standard errors. `rate_ratio` is
the Mantel-Haenszel estimate from the same table.

Changes per watched day would be simpler and wrong. Many kinds of fact change most
while they are new, and a store's facts are youngest at its start, so the plain rate
falls when nothing has shifted. The tests simulate this: with a steady rule, the
number of changes falls in over 90% of 1,000 runs, and the test alarms in at most 2%.

**Enough data.** `n` changes split evenly give a variance of `n / 4`, so the test asks
for `min_events / 4`. That one line covers too few changes, a lopsided comparison, and
two sides with no ages in common.

## Limits

- Each change counts as its own event. A bulk edit, or a few entities that change
  constantly, makes `z` too large. `busiest_day` shows the first; nothing shows the
  second.
- The normal approximation is what makes `min_z` 2.576 mean 1 in 100.
- It tests the date it is given. Trying many dates and keeping the best finds a shift
  in a steady history.
- Recent changes that are not recorded yet read as calm. `to` cuts them off; the
  caller picks it.
- A start that was learned late loses the time before it was learned, even if the
  entity was watched under its old value.
- Hot tier only: an entity whose oldest versions went cold is skipped and counted. An
  erased (crypto-shred) value is left out and counted.
- Store-wide, across namespaces, like the rest of the half-life reads.
  A scope was added since: [2026-12-30-half-life-scope.md](2026-12-30-half-life-scope.md).

## Cost

One history rebuild per entity in the cohort, then sorts and binary searches. Not a
hot path; no benchmark.

## Tests

`src/experimental/temporal/half_life/shift/tests.rs`:

- the Freireich leukemia trial (1963), the usual worked example, against its published
  expected counts, chi-square and medians;
- a proptest against the changes at each age drawn blindly from the facts at risk,
  summed over the outcomes, and its mirror image;
- a proptest of changes and watched time against a day-by-day walk over the writes as
  issued. In the same run, an answer as of a past time must equal the one given then;
- simulated steady and tripled rates, for false alarms, misses and the ratio.

## Not done

- No search for the date of a shift.
- No MCP tool (experimental cohorts ship in no build yet).
- `recheck_schedule` does not use only the history after a shift. That is the natural
  next step.
