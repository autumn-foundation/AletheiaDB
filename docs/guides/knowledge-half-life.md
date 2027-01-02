# Knowledge Half-Life Analytics

> **Experimental feature.** Gated on the `semantic-temporal` cohort flag
> (`aletheiadb = { version = "0.7", features = ["semantic-temporal"] }`).
> APIs in this cohort are still evolving.

## What it is

Every knowledge base silently decays: a person's `email` changes every couple
of years, a company's `stock_price` changes hourly, a country's `capital`
almost never. **Knowledge half-life analytics** performs *survival analysis*
over AletheiaDB's full supersession history — per node label, per edge type,
per property — to answer *how long does a fact of this kind survive before it
is superseded?*

These read-only products fall out of that one measurement:

- **Volatility statistics** (`knowledge_half_life`) — the median survival time
  (the "half-life"), a dispersion measure, and observation / event / censored
  counts for a cohort.
- **Freshness scores** (`fact_freshness`) — a single fact's age expressed in
  cohort half-lives plus an estimated survival probability ("recorded 3.2
  half-lives ago; treat as probably stale").
- **Staleness inventories** (`staleness_inventory`) — the operator's
  re-verification worklist: facts in a scope exceeding an age threshold,
  paginated.
- **Recheck schedules** (`recheck_schedule`) — which facts to check again, and
  when, given when each was last confirmed. See
  [below](#recheck-schedule-which-facts-should-i-check-again-and-when).
- **Nowcasts** (`nowcast`) — how many facts began in a window, counting those
  nobody has recorded yet. See
  [below](#nowcast-how-much-of-last-week-have-i-not-heard-about-yet).
- **Volatility shifts** (`volatility_shift`) — whether facts change faster, or
  slower, since a date. See
  [below](#volatility-shift-is-this-kind-of-fact-changing-faster-than-it-used-to).
- **Surprising changes** (`surprising_changes`) — which values changed since a
  moment, and sooner than values of their kind do. See
  [below](#surprising-changes-what-changed-that-i-should-not-just-believe).
- **Loose ends** (`loose_ends`) — which facts stayed as they were when a fact that
  usually changes with them did. See
  [below](#loose-ends-which-facts-should-have-changed-with-this-one).
- **Knock-ons** (`knock_ons`) — the same across an edge: which linked records stayed
  as they were when a node changed. See
  [below](#knock-ons-which-linked-records-should-have-changed-too).
- **Blank spots** (`blank_spots`) — what is not on record, and by now usually would be.
  See [below](#blank-spots-what-should-i-know-by-now-and-dont).

It is a **pure read** over already-stored history: no writes, no storage-format
change. Its result is fully determined by `(cohort, options, as-of transaction
time)`.

## Why it exists

AletheiaDB records the raw material — every fact's full lifespan across valid
and transaction time — that other engines discard. Measuring decay turns that
history into an actionable staleness signal for retrieval ranking, cache
invalidation, and human re-verification worklists.

## The estimator

A fact still current at analysis time has *not yet* been superseded; treating
its current age as a completed lifespan would bias every half-life downward.
Half-life analytics uses the **Kaplan–Meier** non-parametric estimator, which
stays unbiased under such right-censoring. The half-life is the KM median: the
smallest `t` at which the survival curve `Ŝ(t) ≤ 0.5`.

One *observation* is one lifespan of a fact version. The terminating-event
oracle is reused verbatim from the [belief-revision audit](belief-revision.md):
a `WorldChange` that changes a value or a `Retraction` **terminates** a lifespan
(a completed event); a `Correction` or `Reaffirmation` does **not** (record
churn, not change-in-world); an open valid interval is a **right-censored**
observation.

Stating the same values again from a later valid time does not end a lifespan,
whoever states them: the fact was checked and had not changed. The age that
`fact_freshness` and `staleness_inventory` report also runs from when the fact
began, not from when it was last stated.
A backdated update that a later value follows changes only the past: it neither
ends the current fact's lifespan nor dates it.

## Rust API

```rust
use aletheiadb::experimental::temporal::half_life::{
    Cohort, HalfLifeOptions, StalenessThreshold,
};
use aletheiadb::core::id::EntityId;

let options = HalfLifeOptions::new()
    .with_min_events(5);        // require at least N completed events

// Cohort volatility: how long does a Person.email survive?
let stats = db.knowledge_half_life(
    Cohort::NodeProperty { label: "Person".into(), key: "email".into() },
    &options,
)?;
println!("half-life = {:?}", stats.half_life);

// One fact's freshness relative to its cohort
let freshness = db.fact_freshness(EntityId::Node(node_id), &options)?;

// Operator worklist: facts older than 3 half-lives
let page = db.staleness_inventory(
    Cohort::NodeProperty { label: "Person".into(), key: "email".into() },
    StalenessThreshold::HalfLives(3.0),
    /* offset */ 0,
    /* limit */ 50,
    &options,
)?;
```

> The exact `Cohort` constructors and `VolatilityStats` accessors are the
> single source of truth in
> `src/experimental/temporal/half_life.rs` — verify field/method names against
> source before relying on them.

Errors follow the structured code contract: `INVALID_ARGUMENT` for a `limit` of
0 or a non-finite / negative `HalfLives` threshold.

## Whose history counts: namespaces

Several agents can share one database, each in its own [namespace](namespaces-guide.md).
By default every read on this page pools all of them. Set a scope to keep an agent to
what it may see:

```rust
use aletheiadb::core::namespace::{Namespace, NamespaceScope};
use aletheiadb::experimental::temporal::half_life::HalfLifeOptions;

let scope = NamespaceScope::list(vec![
    Namespace::new("shared")?,
    Namespace::new("agent:planner")?,
])?;
let options = HalfLifeOptions::new().with_scope(scope);
```

The options go into every query, so one line covers all nine reads. The answer is the
one of a database that holds nothing else:

- Records out of scope are not listed, and **nothing is learned from them**. If another
  agent's `email` changes daily, that does not make yours look stale.
- They do not use up `max_entities` either.
- `fact_freshness` answers `NOT_FOUND` for a fact out of scope, as for one that does not
  exist. `for_entity` and `for_changed` list nothing for one.
- An edge is in scope by its own namespace. `knock_ons` also needs both of its ends in
  scope.
- A deleted record still counts in the namespace it had.

Unlike the scoped graph reads, the default is every namespace, not `default`.

## Recheck schedule: which facts should I check again, and when?

Freshness and the staleness inventory go by age. A ten-year-old address reads as
stale even if someone checked it yesterday, and checking it does not take it off
the list. The recheck schedule starts from the last time the fact was confirmed:
it was true then, so how likely is it to have lasted since?

```rust
use aletheiadb::experimental::temporal::half_life::{Cohort, RecheckQuery};

let query = RecheckQuery::new(Cohort::NodeProperty {
    label: "Person".into(),
    key: "email".into(),
})
.with_floor(0.8); // due once it is 80% likely to still be true

let schedule = db.recheck_schedule(&query)?;
println!("{} of {} are overdue", schedule.overdue, schedule.scheduled);
for item in &schedule.items {
    // item.fact, item.confirmed_at, item.still_true, item.due_at
}
```

Items come earliest due first. `unscheduled` counts the facts with no date: the
cohort has too little data, or too few of its facts have been seen to change at
that age to tell.

- **To confirm a fact, write its value again** (`update_node` with the same
  value). The write moves its date and does not end its lifespan.
- For a property, a write that changes a *different* property confirms nothing:
  an update is a patch, so it says nothing about the values it leaves alone. A
  write that changes nothing confirms the whole record.
- Set `as_of_transaction_time` to a future time for a forecast: what will be
  overdue next Friday if nobody checks anything.
- The dates assume that changes get recorded. If nobody notices when a fact of
  this kind changes, the cohort looks longer-lived than it is, and dates come
  late.
- `schedule.stats` can differ from `knowledge_half_life` for the same cohort. See
  the [design plan](../plans/2026-12-25-recheck-schedule.md#differences-from-knowledge_half_life).

It costs as much as a cold `knowledge_half_life`.

## Nowcast: how much of last week have I not heard about yet?

Facts are recorded some time after they begin, so a count over a recent window is
too low. Every fact here has both dates. The nowcast learns from them how late this
kind of fact arrives, and corrects the count.

```rust
use aletheiadb::experimental::temporal::half_life::{Cohort, NowcastQuery};

let query = NowcastQuery::new(Cohort::NodeLabel("Incident".into()), monday, next_monday);
let week = db.nowcast(&query)?;
println!("{} incidents on record", week.recorded);
if let Some(e) = &week.estimate {
    println!("about {:.0} (± {:.0}) once all are in", e.expected, e.std_error);
}
// week.settled_at: when 95% of them will be on record
// week.lags: the share recorded within each lag
```

- For a label or edge type, a fact is a record. For a property, it is a change of
  the value: "how many prices changed last week?"
- `estimate` is `None` when the history cannot support one: too few facts to learn
  the lag from, or a window so recent that nothing in it could be on record yet. An
  empty window is zero only once everything in it would have arrived.
- Set `as_of_transaction_time` to a past time to get the nowcast as it read then,
  and compare it with what was recorded since. That is how to tell if it works for
  your data.
- It needs writes that say when the fact began (`valid_from`). Without that, every
  fact seems to be recorded at once and nothing is corrected.
- It assumes that facts keep arriving as late as they used to. The limits are in the
  [design plan](../plans/2026-12-26-nowcast.md#limits).

It costs as much as a cold `knowledge_half_life`.

## Volatility shift: is this kind of fact changing faster than it used to?

A half-life, and every recheck date that follows from it, pools the whole history.
If prices changed once a quarter for years and once a week since June, the half-life
describes neither. The volatility shift tests one date:

```rust
use aletheiadb::experimental::temporal::half_life::{
    Cohort, ShiftVerdict, VolatilityShiftQuery,
};

let query = VolatilityShiftQuery::new(
    Cohort::NodeProperty { label: "Product".into(), key: "price".into() },
    june_1st,
);
let shift = db.volatility_shift(&query)?;
if shift.verdict == ShiftVerdict::Faster {
    // shift.rate_ratio: how many times as often
    // shift.before.half_life, shift.after.half_life
}
```

- Only facts of equal age are compared. Many facts change most while they are new,
  so changes per day fall as a store fills up even when nothing has shifted.
- `NotShown` means that the difference could be chance, not that there is none.
- **Check `busiest_day` before you believe a verdict.** The test takes each change as
  its own event. One bulk edit of 500 records is 500 changes, and `busiest_day` close
  to `changes` gives it away.
- **Changes that nobody has recorded yet make the end of the second period look
  calm.** End it earlier with `ending(..)`. The `lags` of a [nowcast](#nowcast-how-much-of-last-week-have-i-not-heard-about-yet)
  say how much to leave out.
- Pick the date for a reason: a release, a new supplier, a policy. If you try many
  dates or many cohorts and keep the largest, raise `min_z`.
- A fact counts from when it was recorded, not from the `valid_from` it was given. A
  history loaded in one import says nothing about the time before the import.

It costs as much as a cold `knowledge_half_life`. The
rules and limits are in the [design plan](../plans/2026-12-27-volatility-shift.md).

## Surprising changes: what changed that I should not just believe?

An agent comes back after a week and 300 facts are different. Most changes are what one
would expect. But Ann's employer changed three days after the last time, and employers
last for years. Either that is real news, or one of the two writes is wrong. Surprising
changes finds those:

```rust
use aletheiadb::experimental::temporal::half_life::{Cohort, SurpriseQuery};

let query = SurpriseQuery::new(Cohort::NodeLabel("Person".into()), last_session);
let news = db.surprising_changes(&query)?;
println!("{} of {} changes are surprising", news.surprising, news.changes);
for s in &news.items {
    // s.property: "employer"; s.lasted: 3 days; s.chance: 0.004
    // s.stated_by, s.changed_by: the two writes to look at
}
```

- Each property is judged by its own past. `chance` is how likely a value of that
  property is to be replaced so soon, or sooner. A mood that changes daily is never
  listed for changing today.
- Only what was on record at `since` is used to judge, so a bulk edit that replaces
  everything early cannot make itself look normal.
- **Some ordinary changes are listed too**, about `max_chance` of them (5% by default).
  If `surprising` is not clearly more than that share of `changes`, nothing unusual
  happened.
- `unjudged` counts the changes at an age that too few earlier values (`min_events`, 20 by
  default) were watched to. In a young store that is most of them.
- A correction is not a change, if it is written with the `valid_from` of the value it
  corrects. Nor is a value that went because its node or edge was deleted.
- It says which changes came early, not which are wrong. To see who made the two writes,
  read their provenance.

It reads each property on its own, like loose ends. The rules and limits are in the
[design plan](../plans/2027-01-01-surprising-changes.md).

## Loose ends: which facts should have changed with this one?

Alice's employer changes. Her work email stays on record, and no age-based read calls
it stale: it is as old as it was yesterday. The history of everyone else shows that a
new employer comes with a new email. Loose ends learns such pairs and lists what was
left behind:

```rust
use aletheiadb::core::id::EntityId;
use aletheiadb::experimental::temporal::half_life::{Cohort, LooseEndsQuery};

let query = LooseEndsQuery::new(Cohort::NodeLabel("Person".into()))
    .for_entity(EntityId::Node(alice));
for end in db.loose_ends(&query)?.items {
    // end.property: "email"; end.because: "employer"; end.share: 0.9
    // end.due_by: until then the change may still be on its way
}
```

- Leave out `for_entity` to list everything left behind in the cohort, latest change
  first.
- `companions` holds the pairs that were found, with their counts. By default a pair
  needs 20 changes, 80% of them with a change of the other property within 30 days, and
  twice the share that any other moment has (`background`). That last test keeps out a
  property that changes all the time.
- **To settle a loose end that is still right, write its value again in an update that
  changes nothing else.** An update is a patch, so a value written along with a changed
  one reads as carried over.
- Pick a `window` that is short compared to how often the properties change. If a price
  changes monthly, a 30-day window catches one at any moment and shows nothing.
- It learns from what was recorded. If nobody ever updates the email, there is no pair
  to find.

It rebuilds the history of the whole cohort, also for one
entity: 10,000 nodes with 20 properties and 5 updates each took 0.7 seconds, against 0.1
for `knowledge_half_life`. The rules and limits are in the
[design plan](../plans/2026-12-28-loose-ends.md).

## Knock-ons: which linked records should have changed too?

Acme moves to Berlin. The people who work there still have an office in Munich, and
nothing on their own records changed. When other companies moved, the offices of their
people moved with them. Knock-ons learns such pairs across an edge type and lists the
records that were left behind:

```rust
use aletheiadb::experimental::temporal::half_life::KnockOnQuery;

let query = KnockOnQuery::new("Company", "WORKS_AT", "Person").for_changed(acme);
for left in db.knock_ons(&query)?.items {
    // left.node: Ann; left.property: "office"
    // left.cause: Acme; left.because: "city"; left.share: 0.9
}
```

- Leave out `for_changed` to list what every company left behind, latest change first.
- Only nodes that were linked before the change and still are count. So **end the edge
  when the relation ends** (`retract_edge`), or people who left are listed too.
- `pairs` holds what was learned. By default a pair needs 20 changes of the cause, 80% of
  the linked records following within 30 days, and twice the share that any other moment
  has (`background`). Each change counts once: a company of a thousand people that moved
  once is one change.
- If both ends have the same label (`Person` `REPORTS_TO` `Person`), set the direction.
  It is seen from the node that changes: `Direction::Incoming` finds the reports of a
  manager who moved.
- **To settle one that is still right, write its value again in an update that changes
  nothing else.**
- It says which facts to check, not what they should be.

It rebuilds the history of both labels and of the edges, also
for one node. The rules, costs and limits are in the
[design plan](../plans/2026-12-29-knock-ons.md).

## Blank spots: what should I know by now, and don't?

Bob was added a month ago and has no email. Nothing about him changed and nothing on his
record is old, so no other read lists him. But 95% of the people got an email within two
days of being added. Blank spots learns that and lists who is past that age without one:

```rust
use aletheiadb::experimental::temporal::half_life::{BlankSpotQuery, Cohort};

let gaps = db.blank_spots(&BlankSpotQuery::new(Cohort::NodeLabel("Person".into())))?;
for usual in &gaps.expected {
    // usual.property: "email"; usual.within: 2 days; usual.share: 0.95
}
for blank in &gaps.items {
    // blank.entity: Bob; blank.property: "email"; blank.due_at: four weeks ago
}
```

- By default a property is expected once 90% of the records have it (`min_share`). What
  fewer have is optional and never listed.
- A record that is still young is not listed, and does not count against the property.
  Ages are in transaction time, from when the record was first written.
- **To settle one that will never be filled, write a null.** That says someone looked.
  A property that was removed, or erased by a crypto-shred, is not listed either.
- If a property came into use, or went out of it, at a known moment, set `since` to leave
  out the records first written before.
- It learns what is usual, not what is needed. For what must be there, use a
  [schema constraint](schema-constraints.md).

It costs as much as a cold `knowledge_half_life`. The rules and limits are in the
[design plan](../plans/2027-01-02-blank-spots.md).

## Semantics & caveats

- Cohort statistics are computed once per `(cohort, as-of, options)` and served from a
  warm cache (`CohortStatsCache`), so `knowledge_half_life` and `fact_freshness`
  share one Kaplan–Meier pass.
- `as_of_transaction_time` pins the analysis clock so ages and censored
  durations are reproducible; otherwise the live wall clock is used.
- Analysis reads history in memory and on disk; very large cohorts are bounded by
  `with_max_entities`.

## See also

- Source: `src/experimental/temporal/half_life.rs`,
  `src/experimental/temporal/half_life/recheck.rs`,
  `src/experimental/temporal/half_life/nowcast.rs`,
  `src/experimental/temporal/half_life/shift.rs`,
  `src/experimental/temporal/half_life/surprise.rs`,
  `src/experimental/temporal/half_life/loose_ends.rs`,
  `src/experimental/temporal/half_life/knock_ons.rs`,
  `src/experimental/temporal/half_life/blank_spots.rs`
- Design plan: [../plans/2026-07-19-knowledge-half-life-analytics.md](../plans/2026-07-19-knowledge-half-life-analytics.md)
- [Belief-Revision Audit](belief-revision.md) — the shared event oracle
- [Temporal Drift Alarms demo](drift-alarms-demo.md)
