# Stale premises since a checkpoint: what went stale while the agent was away

Status: implemented (experimental, `semantic-temporal`)
Date: 2026-12-18

## Spark

[Stale premises](2026-12-10-stale-premises.md) answers "which of my live
conclusions rest on facts that changed?" for the store as it is now. An agent
that keeps memory in AletheiaDB does not ask that once. It asks it every time
it comes back, and what it needs then is the *difference*: which conclusions
went stale since it last looked, and which of the stale ones it left behind
have been dealt with (re-derived, overwritten or withdrawn), so it does not
redo work or re-read a 10,000-entry queue to find the three new lines.

The database is bi-temporal, so the old answer is still in it. The audit only
has to be run AS OF a past transaction time, and two of those audits diffed.

## API

`src/experimental/temporal/stale_premises.rs`, behind `semantic-temporal`. No
new module, no new `crate::` path up the layer map.

```rust
use aletheiadb::experimental::temporal::stale_premises::{
    StalePremiseQuery, StalenessChange, StalenessSinceQuery,
};

// The audit as it would have read on Monday.
let monday_report = db.stale_premises(&StalePremiseQuery::new().as_of(monday))?;

// What changed since then. `delta.until` is the next call's checkpoint.
let delta = db.stale_premises_since(&StalenessSinceQuery::new(monday))?;
for change in &delta.changes {
    match change {
        StalenessChange::NewlyStale(c) => { /* re-derive c.conclusion */ }
        StalenessChange::Resolved { conclusion, fate, .. } => { /* drop it from the queue */ }
    }
}
let checkpoint = delta.until;
```

- `StalePremiseQuery::as_of(t)`: audit as of transaction time `t`, inclusive.
- `AletheiaDB::stale_premises_since(&StalenessSinceQuery { since, limit, after })`
  returns `StalenessDelta { changes, next_cursor, until, stale_then, stale_now }`.
- `StalenessChange::NewlyStale(StaleConclusion)`: stale now, not stale at
  `since` (fresh then, or written after it). The entry is the audit's, as of now.
- `StalenessChange::Resolved { conclusion, stale_then, fate }`: stale at
  `since`, not stale now. `fate` is `Superseded { by, at }` (a newer version of
  the conclusion was written), `Withdrawn { at }` (deleted or retracted) or
  `Refreshed` (still in force with no stale premise).

## Rule

The audit as of `t` uses only:

- lineage records with `recorded_at <= t`;
- versions with `commit_timestamp <= t` as successors of a pinned version;
- liveness = a version is visible at valid time `t` and transaction time `t`
  (`find_node_version_at_time(id, t, t)`, the point `get_node_at_time(id, t, t)`
  reads).

`since(t)` is the symmetric difference of the stale sets at `t` and at
`until`, ordered by conclusion version and cursor-paged. `until` is the instant
just before the commit clock's lock-free read snapshot
(`HybridTimestamp::just_before`): the snapshot hides commits stamped at or
after it, and one stamped exactly there may still be applying, while every
commit at or before `until` has applied. So `since(until)` on the next call
starts where this one stopped, with no gap and no overlap. A conclusion stale at both points is not
a change, even if it gained another stale premise: the action (re-derive) is
the same.

## Invariants and tests

`src/experimental/temporal/stale_premises/tests.rs`:

- **Replay** (proptest, 24 random workloads of facts, conclusions, revisions,
  re-derivations, deletions and retractions): after each step the test keeps
  the current-state report and the read point `t`. At the end,
  `stale_premises(as_of t)` equals that report exactly, timestamps included,
  and `stale_premises_since(t)` equals its set difference with the final
  report, kinds and entries included.
- Happy paths: before a revision, after a deletion, conclusions recorded later,
  a conclusion re-derived after `t`, newly stale + superseded + withdrawn in one
  delta, chaining `since(delta.until)` is empty, `since(0)` lists everything.
- Pure cores: `successor_of_at` (inclusive bound), `diff_staleness` (order,
  `fate` asked only for resolved entries), paging and `limit` errors.
- Mutation checks run by hand: dropping the commit-time bound on successors
  (6 tests fail), reading current-state liveness as of `t` (3 fail), dropping
  the `recorded_at` filter (1 fails).

## Cost

Two audits per `since` call, each O(lineage records + distinct pinned
versions × chain length), under one `historical` read guard. No index, no
write, no on-disk state, no new lock.

## Not done

- No MCP tool. The experimental cohort is in no shipped build yet; a reader
  tool needs an access-matrix row and a budget-list decision first.
- Edge conclusions and premises use the same rule, but the replay proptest
  writes nodes only (edges are covered by the existing current-state tests).
