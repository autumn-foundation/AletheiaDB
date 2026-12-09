# Drift lineage: tell a reader which upstream facts moved a drifted embedding

Status: implemented (experimental, `semantic-temporal`)
Date: 2026-12-09

## Spark

Two features already exist and have not met:

- **drift alarms** (`AletheiaDB::evaluate_drift_monitor_now`, Issue #3367) say
  *that* an entity's embedding moved past a threshold, and pin the two
  compared versions (`from_version`, `to_version`);
- **derivation lineage** (`AletheiaDB::upstream_lineage`, Issue #3371) says
  which fact versions a version was derived from.

An alarm says "the summary of Project X changed meaning". It never says why.
When the summary was regenerated from a revised design doc, lineage already
knows: the drifted version cites `design-doc@v2` where the past version cited
`design-doc@v1`. Drift lineage joins the two and answers "which upstream facts
changed between the two compared versions, and how far upstream are they?"

## API

`src/experimental/temporal/drift_lineage.rs`, behind `semantic-temporal` (the
feature drift alarms live in; lineage is always compiled).

```rust
let explanation = db.explain_drift_alarm(alarm.alarm_id, LineageQueryOptions::new())?;
for cause in &explanation.causes {
    // cause.entity, cause.kind (Revised / Added / Dropped),
    // cause.before_versions, cause.after_versions, cause.depth, cause.status
}
```

`compare_lineage(past, now)` is the pure core; `explain_drift_alarm` loads the
alarm and feeds it the two upstream closures.

## Rule (the spec)

Let `P = upstream_lineage(from_version)` and `N = upstream_lineage(to_version)`
under the caller's `LineageQueryOptions`. Group each closure's entries by
entity: `P(e)` and `N(e)` are the sets of versions of entity `e` reached.

1. `Revised`: `P(e)` and `N(e)` are both non-empty and differ.
2. `Added`: only `N(e)` is non-empty.
3. `Dropped`: only `P(e)` is non-empty.
4. `P(e) == N(e)` (non-empty): unchanged. Counted in `unchanged_sources`, not
   reported.
5. `depth` is the minimum hop depth on the `N` side for `Revised`/`Added` and on
   the `P` side for `Dropped`; `status` is the current-state status of the
   entry at that depth (the newest version when several share it).
6. Causes are ordered by `(depth, entity)`, so the nearest cause comes first
   and the output is deterministic.
7. `past_declares_lineage` / `now_declares_lineage` say whether each compared
   version has a direct lineage record. An update written without lineage makes
   every past source look `Dropped`; the flag lets a reader tell "derived from
   nothing" from "re-derived from something else".
8. `has_more` is the OR of both closures' `has_more`.

Invariant (unit + proptest): swapping `P` and `N` swaps `Added` with `Dropped`
and `before` with `after`, and keeps `Revised` and the unchanged count. An
entity is never reported twice.

## Errors

- An id that is not a drift-alarm node: `NOT_FOUND`, as `resolve_drift_alarm`.
- A label-centroid alarm (no single entity, so no versions to compare):
  `INVALID_ARGUMENT` on `alarm_id`.

## Not in scope

- An MCP tool (`explain_drift_alarm`): needs an access-matrix row and a
  budget-list decision; a follow-up.
- Label-centroid alarms: would need a per-member lineage diff over the label
  population at two times.
- No new lock, no write, no on-disk format. Reads only, through the public
  lineage and node APIs.
