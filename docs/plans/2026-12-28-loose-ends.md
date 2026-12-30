# Loose ends: which facts should have changed by now because another one did?

Status: implemented (experimental, `semantic-temporal`)
Date: 2026-12-28

## Spark

An agent writes that Alice changed employer. Her work email, title and office stay on
record. The staleness reads cannot help: they judge a fact by its own age, and those
facts are exactly as old as they were yesterday. The evidence is in the history of
everyone else, where a new employer came with a new work email within weeks.

## API

`src/experimental/temporal/half_life/loose_ends.rs`, behind `semantic-temporal`. The
`AletheiaDB` method is in the parent file, so there is no new `crate::` path up the
layer map.

```rust
let query = LooseEndsQuery::new(Cohort::NodeLabel("Person".into()));
let everyone = db.loose_ends(&query)?;
let alice = db.loose_ends(&query.for_entity(EntityId::Node(alice)))?;
```

Errors: `INVALID_ARGUMENT` for a property cohort, a `window` under a microsecond or past
representable time, a `min_share` outside `(0, 1]`, a `min_lift` below 1, a zero `limit`,
`min_events` or `max_entities`, or an empty cohort name.

## Rule

**Changes** come from the lifespans of the recheck schedule, one timeline per property,
in valid time. A change is a value replaced or removed. The first value of a property is
not one, and neither is the end of the whole record: a delete would otherwise read as a
change of everything at once.

**Learning.** Take each change of property A, on a record that had a value for B just
before it, whose window has closed. It counts as *together* if B changed no more than
`window` before or after. Both orders count, because a new email is often recorded
before the new employer. A record that ended inside the window teaches nothing.

**Background.** A property that changes every day also changes after every change of A.
So the share is compared with that of any other moment: of all the time that records had
a value for B, the part with a change of B no further than `window` away. Time counts
from the first record of the entity, or from its first change if that is earlier, so a
`valid_from` of 1980 does not pass for decades of calm. Before that time, nobody would
have seen a change.

**A pair counts** if A changed at least `min_events` times (20), the share is at least
`min_share` (0.8), and the share is at least `min_lift` (2) times the background. The
answer returns the counts and the background, so a caller can judge the pair.

**A loose end** is a B that had a value when A last changed and has not changed since
`window` before that. It is settled by a change of B at any later time, or by a write
that states B again and is recorded after the change of A.

The change of A may itself be the late one. Read the changes of both in order: a change
of one answers those of the other since its own last change, however late. If B had
changed and A had not answered yet, then A was the one left behind, and its change
settles both. Without this rule, correcting a stale email would list the employer.

A loose end is listed at once, with `due_by` as the end of the window: the best time to
ask about the email is when the employer changes. `overdue` counts those past it.

If several properties point to the same B, the one with the largest share is named.

## Limits

- It learns from what was recorded. If nobody ever updates the email, the share is low
  and the pair is not found. Wrong answers of this kind are silence, not noise.
- Pairs only. "The email changes if both employer and country do" is not seen, nor is a
  pair that spans an edge.
- The window must be short compared to how often B changes. If B changes about once per
  window, its background is near 1 and no pair can stand out.
- Changes on one record are counted one by one, so a few busy records can carry a pair.
- An update is a patch, and storage does not keep which keys it named. A value written
  again *together with* a changed one reads as carried over. To confirm a value, write it
  in an update that changes nothing else.
- A lone change of B that A never answered hides the next loose end of B: the next change
  of A reads as the answer. Until then, A itself is listed.
- A change that only removed A lists nothing, though it does teach.
- A new value that is scheduled, with a `valid_from` after now, is not seen yet.
- A property that was first recorded shortly before the change of A is still listed.
- Hot tier only: an entity whose oldest versions went cold is skipped and counted. An
  erased (crypto-shred) property is left out and counted.
- Store-wide, across namespaces, like the rest of the half-life reads.
  A scope was added since: [2026-12-30-half-life-scope.md](2026-12-30-half-life-scope.md).

## Cost

One history rebuild per entity in the cohort, then one pass over its timelines per
property, and for each change one lookup per other property. Asking for one entity costs
the same, because the pairs are learned from all of them. Measured once in a release
build: 0.7 s for 10,000 nodes with 20 properties and 5 updates each, where
`knowledge_half_life` took 0.1 s. Not a hot path; no benchmark.

## Tests

`src/experimental/temporal/half_life/loose_ends/tests.rs`:

- hand-worked cases on a simulated clock, one per rule above;
- a proptest of the real write path, late writes included, against a day-by-day walk over
  the writes as issued: counts, background and the list. In the same run, an answer as of
  a past time must equal the one given then.

## Not done

- No MCP tool (experimental cohorts ship in no build yet).
- No pairs across an edge ("the company moved, so its people's office did"). See
  [knock-ons](2026-12-29-knock-ons.md).
- No cache of the pairs. A caller that asks after every write needs one.
