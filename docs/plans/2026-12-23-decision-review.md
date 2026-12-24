# Decision review: was I wrong, or did the world move on?

Status: implemented (experimental, `semantic-temporal`)
Date: 2026-12-23

## Spark

Two modules each know half of an answer. The
[belief-revision audit](2026-07-18-3362-belief-revision-audit.md) can tell a
correction from a change in the world, but only for one entity's history.
[Stale premises](2026-12-10-stale-premises.md) knows which conclusions rest on
a fact that changed, but every change looks the same to it: `revised`.

An agent that finds an old conclusion of its own on a changed premise needs the
join. "The price went up in March" and "the price was never 40" are both
revisions. The first leaves January's decision sound and asks for a new one.
The second says January's decision was wrong. A third case is worse: the
correction was already on record when the decision was made, and the decision
cited the old version anyway.

## API

`src/experimental/temporal/belief_revision.rs`, behind `semantic-temporal`. No
new module, no new `crate::` path up the layer map.

```rust
let review = db.review_decision(&DecisionReviewQuery::new(conclusion))?;
println!("{:?}", review.verdict.map(PremiseVerdict::as_str));
for f in &review.findings {
    // f.premise cited by f.cited_by, f.depth hops up, is f.verdict;
    // f.on_record (since f.on_record_since) is what the record says instead.
}
```

Errors: `NOT_FOUND` if the conclusion's version is not in the hot tier,
`INVALID_ARGUMENT` for a zero `max_depth` or a `limit` outside
`1..=MAX_REVIEW_LIMIT`.

## Rule

Each citation (a record's `derived` version citing a `source` version `p`) is
judged on its own, at the citing version's time, not the root's.

- `D`, the moment judged: the later of the two versions' `valid_from`, which is
  the first instant both claim to hold.
- `T0`: just before the citing version committed. `T1`: the read point now.
- `N`: valid time now, or `D` if that is later (a scheduled conclusion).

The claim `p` made is compared (label and properties) with four reads:

| Verdict | Rule |
|---|---|
| `holds` | the record now says the same about `D`, and about `N` |
| `outdated` | the record now says the same about `D`, but not about `N` |
| `overlooked` | the record now differs about `D`, and it already did at `T0` |
| `withdrawn` | agreed at `T0`; now nothing is on record at `D` or at `p`'s own start (deleted, or retracted from its start) |
| `mistaken` | agreed at `T0`, and differs now: learned later |
| `unresolved` | a version the rule needs has left the hot tier, or the only difference is in crypto-shred erased values |

Truth comes first: a premise that was corrected and then corrected back is not
a mistake. A version of the conclusion's own entity is not judged (replacing it
is what the update did), but its lineage is still walked.

The review's verdict is the most severe one found: `overlooked`, `mistaken`,
`withdrawn`, `outdated`, `unresolved`, `holds`. It is `None` when there was no
premise to judge, which is not the same as `holds`.

## Design

A breadth-first walk over `LineageStore::record_for`. All reads are fixed in
transaction time (`T0`, `T1`, or a version's own commit), so concurrent writes
cannot make them disagree and no guard is held across them. Point-in-time reads
go through `get_node_at_time` / `get_edge_at_time`, so crypto-shred
designations are unsealed before values are compared; a `pub(crate)`
`AletheiaDB::is_sealed` tells an erased value from a changed one. Read-only, no
new lock.

Cost per citation: up to five point reads and one walk of the premise's chain
back to the cited version.

## Tests

`src/experimental/temporal/belief_revision/review_tests.rs`: each verdict on
nodes, edges, transitive citations, self-citation, scheduled and backdated
conclusions, bounds, errors, and a proptest over random creates, backfills,
corrections, retractions and deletes against an independent model that keeps the
whole valid-time map after every write.

## Not done

- No MCP tool (experimental cohorts ship in no build yet; see #3995).
- No store-wide sweep. `stale_premises` lists the candidates; review those.
