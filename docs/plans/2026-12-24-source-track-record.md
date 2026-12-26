# Source track record: how often has this source been right?

Status: implemented (experimental, `semantic-temporal`)
Date: 2026-12-24

## Spark

Trust propagation takes each source's confidence at its word. The
[source re-rating preview](2026-12-20-source-rating-preview.md) answers "what if
this source deserved 0.6?", but the caller has to invent the 0.6. Version history
already holds the evidence: every write names its source, and every later write
shows whether the claim lasted, was corrected, or was overtaken by the world.

## API

`src/experimental/temporal/belief_revision/track_record.rs`, behind
`semantic-temporal`. The `AletheiaDB` method is in the parent file, so there is
no new `crate::` path up the layer map.

```rust
let report = db.source_track_record(&TrackRecordQuery::new())?;
for s in &report.sources {
    // s.source got s.mistaken of s.scored() claims wrong;
    // s.stated.map(|c| c.overconfidence()) compares that with what it said;
    // s.estimated_confidence() is a number to hand to preview_source_rating.
}
```

Filters: `label` (node label or edge type), `property_key`, `source`. Errors:
`INVALID_ARGUMENT` for a zero `max_entities` or an empty filter.

## Rule

A **claim** is one property value that one write set: its value differs from the
state the write was applied to. Updates are patches, so every other property on
the stored version was carried over and is not credited to (or held against) the
writer. The state a write is applied to is the entity's open head: the earlier
write with the latest `valid_from`, last one winning a tie.

For each property, the writes that set it form a timeline by `valid_from`; a
later write with the same `valid_from` replaces the earlier one. A claim "`x`
from `f`" is then:

| Fate | Rule |
|---|---|
| `mistaken` | the timeline now has another value at `f`: the record of that same moment was corrected |
| `outdated` | `x` at `f`, and a different value (or a retraction) from a later time: right, then the world moved |
| `withdrawn` | was still standing when the entity was deleted, or retracted from its own start: nobody said what is true instead |
| `holds` | otherwise |

`holds`, `outdated` and `mistaken` claims are scored; `withdrawn` is not. The
upheld rate is `(holds + outdated) / scored`. The estimate is Laplace's rule of
succession, `(upheld + 1) / (scored + 2)`, so one lucky claim reads 0.67 and not
1.0. Overconfidence is the mean stated confidence less the upheld rate, over
scored claims that stated a confidence.

A value replaced inside the transaction that wrote it was never on record and is
not a claim. Removing a property is evidence about earlier claims, not a claim.

## Limits

- It measures agreement with the record now, not truth. A claim nobody checked
  counts as upheld.
- A fix counts as a correction only if it is written with the `valid_from` of the
  value it fixes. A plain update means "true from now", so it reads as a change
  in the world. `outdated_by_others` counts those; for a property that cannot
  change (a birthplace), filter on it and read them as contradictions.
- A backdated write that restates the head's own value cannot be told from a
  carried-over one, so it corrects nothing.
- Hot tier only: an entity whose oldest versions went cold is skipped and counted.
- Store-wide, across namespaces: an operator's audit, not a scoped read.
- Crypto-shred erased values cannot be compared; their properties are left out
  and counted.

## Cost

One history rebuild per entity in scope. In a release-optimised test build on 4
cores, 10,000 nodes with 5 writes each took 0.15 s. Not a hot path; no
benchmark.

## Tests

`src/experimental/temporal/belief_revision/track_record/tests.rs`: each fate on
nodes and edges, patches, backfills, calibration, filters, bounds, crypto-shred,
and a proptest over random multi-property patches, retractions and deletes
against an oracle that recomputes each claim by scanning the patches as issued.

## Not done

- No MCP tool (experimental cohorts ship in no build yet).
- No credit for corroboration by a second source.
