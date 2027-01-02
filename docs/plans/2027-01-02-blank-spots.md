# Blank spots: what should I know by now, and don't?

Status: implemented (experimental, `semantic-temporal`)
Date: 2027-01-02

## Spark

Every read over the history judges facts that are there: how old, how likely still true,
changed too soon, left behind. None sees the fact that was never written. A person was
added a month ago and has no email. Nobody made a mistake, and nothing changed, so it
shows up nowhere. An agent finds out when it needs the email.

The history of the other people holds the answer: nearly all of them had one within two
days.

## API

`src/experimental/temporal/half_life/blank_spots.rs`, behind `semantic-temporal`. The
`AletheiaDB` method is in the parent file, so there is no new `crate::` path up the layer
map.

```rust
let gaps = db.blank_spots(&BlankSpotQuery::new(Cohort::NodeLabel("Person".into())))?;
```

`expected` says what records of the cohort usually have and how soon. `items` lists the
records that are past that age without it.

Errors: `INVALID_ARGUMENT` for a `min_share` outside `(0, 1)`, a zero `limit`, `min_events`
or `max_entities`, or an empty cohort name.

## Rule

**Age** is transaction time since the entity was first recorded. The question is when the
database learned something. When it was true from does not matter.

**Arrival.** A property arrives at the age at which a version first has it. So these are
not blank spots: a value that was removed again, one that a crypto-shred erased, and a null. Writing a null is how to
settle a blank spot that will never be filled.

**The share.** A plain count of who has the property is wrong in a store that grows: a
record added a minute ago has nothing yet. So the share by each age is one less the
Kaplan-Meier estimate of "still without it". At each age it counts only the records that
were watched that long. A deleted or retracted record counts until it went.

**Expected.** A property is expected from the first age by which the share reaches
`min_share` (0.9). What fewer records have is optional, and never listed.

**Listed.** A record that still stands, is at least that old, and was never given the
property. Its `share` is the one at its own age. The record itself is counted among those
without, so the share never reaches 1 for a record that is listed.

**Too little to go on.** The curve stops at the last age that `min_events` records (20)
were watched to without the property. Otherwise one old record that got a late email
could stand for everyone.

**Since.** `since` leaves out the records first written before it. A property that came
into use last month is missing on every old record, which hides it. One that went out of
use is on every old record, which makes each new one look incomplete.

## Limits

- It learns what is usual, not what is needed. A schema constraint is the tool for what
  must be there, and it refuses the write. This works where nobody wrote the rule down.
- It looks at one label as a whole. If half of the people are staff, and only staff have a
  desk, a missing desk is never listed.
- It looks at properties, not at edges that are missing.
- If a writer stops filling a property in, the new records are listed at first. After
  enough of them the property is no longer usual, and none are. Ask as of an earlier
  moment to see what used to be expected.

## Cost

The history of every entity in the cohort is rebuilt once. After that, each property costs
a sort of its arrivals, and each expected one a pass over the records. Not a hot path; no
benchmark. 1,000 nodes with 20 properties and 5 updates each took 10 ms, against 9 ms for
`knowledge_half_life` (one test build, in memory).

## Tests

`src/experimental/temporal/half_life/blank_spots/tests.rs`:

- a proptest of the shares against `kaplan_meier`, the estimator of the other reads;
- a proptest over random late, backdated and deleting writes against a day-by-day count,
  now and as of an earlier moment;
- each rule above, over the real write path.

`src/experimental/temporal/half_life/scope_tests.rs` asks this read too, and
`tests/half_life_e2e.rs` asks it again after the history has moved to disk.

## Not done

- No MCP tool (experimental cohorts ship in no build yet).
- Edges that are usual and missing: every order has a customer, except this one.
