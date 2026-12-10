# Stale premises: which live conclusions rest on facts that have since changed

Status: implemented (experimental, `semantic-temporal`)
Date: 2026-12-10

## Spark

Two things already exist and have not met:

- **derivation lineage** (`AletheiaDB::create_node_with_lineage`, Issue #3371)
  pins the exact version of every fact a conclusion was computed from;
- **version history** knows, for each of those pinned versions, whether a newer
  version has been written since, or whether the entity is gone.

Lineage answers "what was this derived from?" and "what was derived from
this?", one root at a time. Nobody answers the question an agent that keeps
memory in AletheiaDB asks every morning: **"which of my conclusions that are
still in force were computed from facts that have changed since?"** Today the
only way is to walk the upstream closure of every derived fact by hand and
compare each pinned version with the head.

Stale premises is that audit as one call. It returns a re-derivation queue: each
live conclusion with a stale premise, the premises that went stale and how
(revised, retracted, or inherited from another stale conclusion), and when they
went stale, upstream conclusions first.

## API

`src/experimental/temporal/stale_premises.rs`, behind `semantic-temporal`
(lineage itself is always compiled).

```rust
use aletheiadb::experimental::temporal::stale_premises::{PremiseProblem, StalePremiseQuery};

let report = db.stale_premises(&StalePremiseQuery::new().with_limit(50))?;
for conclusion in &report.conclusions {
    // conclusion.conclusion: LineageRef of the live derived version
    // conclusion.stale: each StalePremise { source, problem }
    // conclusion.fresh_premises: sources that are still current
}
// Next page: StalePremiseQuery::new().after(report.next_cursor.unwrap())
```

`find_stale_conclusions(records, freshness)` is the pure core;
`AletheiaDB::stale_premises` resolves freshness against storage and pages the
result.

## Rule (the spec)

Freshness of a version-pinned reference `r = (entity, v)`:

1. `Absent` if the entity is gone from current state (deleted or retracted),
   the same test `upstream_lineage` uses for `FactStatus::Absent`.
2. `Superseded` if the entity's version chain holds a non-structural version
   written after `v`. `superseded_by` is the first such version and `since` its
   commit time. Structural versions (`VersionId::is_structural`, ADR-0061) are
   carry-forwards, not changes, so they never make a premise stale.
3. `Fresh` otherwise.

A **conclusion in force** is a lineage record whose derived reference is
`Fresh`. Records whose derived version was itself superseded or deleted are
history, not conclusions, and are never reported.

A conclusion `c` in force is **stale** when at least one of its direct sources
`s` is:

- `Revised` : `s` is `Superseded`;
- `Retracted` : `s` is `Absent`;
- `Inherited` : `s` is `Fresh` and is itself a stale conclusion in force.

So staleness flows downstream through live conclusions only. A superseded
intermediate conclusion already makes everything derived from it `Revised`.

Output:

- each stale conclusion lists its stale premises in source-declaration order
  and counts the rest as `fresh_premises`;
- conclusions are ordered by derived version, ascending. A source is always
  written before what is derived from it, so an upstream conclusion is listed
  before anything that inherits staleness from it: re-deriving in report order
  fixes causes before effects;
- `limit` (default 100, 1..=10,000) bounds a page; `after` resumes after a
  derived version; `next_cursor` is set when more stale conclusions remain;
- `conclusions_checked` counts conclusions in force, stale or not.

Invariant (unit + proptest over random lineage DAGs and random freshness): a
conclusion in force is reported iff some fact in its upstream closure, reached
only through fresh conclusions, is not fresh. Compared against a naive
recursive oracle.

## Errors

- `limit == 0` or `limit > 10_000`: `INVALID_ARGUMENT` on `limit`.

## Cost

One pass over every lineage record and one version-chain walk per distinct
referenced version, under one `historical` read guard. Each page repeats the
scan. That is fine for an audit call; a changefeed-driven incremental index is
a follow-up if it ever runs on a hot path.

## Not in scope

- An MCP tool or HTTP route: needs an access-matrix row and a budget-list
  decision, and experimental tools are unreachable in shipped builds until
  #3995 is decided.
- `AS OF` audits ("what was stale on Monday?").
- Rewriting anything. The report is read-only; re-deriving is the caller's job.
- No new lock, no write, no on-disk format.
