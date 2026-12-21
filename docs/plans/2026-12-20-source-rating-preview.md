# Source re-rating preview: what if this source is wrong?

Status: implemented (experimental, `semantic-reasoning`)
Date: 2026-12-20

## Spark

An agent that keeps memory in AletheiaDB writes facts from many sources: a
web scraper, a tool, another model, a person. Trust propagation turns those
declared confidences into a computed confidence for every derived
conclusion. Sooner or later the agent learns that one source is worse than
it thought (the scraper misreads tables) or better (the registry was right
all along). The question then is not "which facts did this source write?"
(a provenance filter answers that) but "which of my conclusions would cross
my action line if I re-rated it, and by how much?".

[Retraction preview](2026-12-11-retraction-preview.md) answers the extreme
case, confidence zero and dominating. This is the general case, and it is
per source, not per fact.

## API

`src/experimental/reasoning/retraction_preview.rs`, behind
`semantic-reasoning`. No new module, no new `crate::` path up the layer map.

```rust
use aletheiadb::experimental::reasoning::retraction_preview::SourceRatingQuery;

let preview = db.preview_source_rating(
    &SourceRatingQuery::new("scraper", 0.2).with_threshold(0.7),
)?;
for fact in &preview.rated { /* fact.fact, fact.head, fact.declared */ }
for i in &preview.impacts {
    // i.fact moves from i.before to i.after (i.change()), i.depth hops from a
    // rated fact; i.crossing is Some(Falling | Rising) if it crosses 0.7.
}
```

Errors: `INVALID_ARGUMENT` for an empty source, a confidence or threshold
outside `[0, 1]` or not finite, or `max_depth == 0`. An unknown source is an
empty preview, not an error.

## Rule

1. Rated facts: every fact some lineage record cites whose visible head (at
   one transaction time `tt`, valid time now) is live, has no visible lineage
   (a leaf), and has provenance source exactly `source`. Nothing else from
   the source is read by the evaluator: a derived fact's own declared
   confidence is ignored, a retracted fact scores `0.0`, an uncited fact
   feeds nothing. The head decides: a fact written by the scraper and then
   confirmed by the registry is the registry's.
2. Candidates: trust dependents of the rated facts (ADR-0076), at `tt`.
3. `before` and `after`: one scalar evaluation each, at `tt`. `after`
   replaces the declared confidence of each rated head version with `c`.
4. Reported iff `after != before`; ordered by `|after - before|` descending,
   then depth, then entity. `crossing` uses the tripwire's rule
   (`classify_crossing`, both directions).

## Design

`src/db/trust.rs`'s `Hypothesis` (a predicate of retracted entities) became
a small struct with a second hook, `rerated: Fn(VersionId) -> Option<f64>`,
applied where the evaluator scores a leaf. Keyed on the head version, not the
entity, so a concurrent write that moves a head between the rated-set scan
and an evaluation is simply not re-rated rather than mis-rated. New
`pub(crate)` helpers: `computed_confidence_if_rerated` and
`cited_leaves_from_source`. `computed_confidence_if_retracted` keeps its
signature. The trust breakdown path is unchanged.

Cost: one pass over lineage records for the rated set, one for the reach
index, two memoized evaluations per candidate. Read-only, no new lock.

## Tests

`src/experimental/reasoning/retraction_preview/source_rating_tests.rs`:
downgrade/vindicate with threshold crossings, noisy-OR keeps other sources'
weight, ordering, derived/uncited/retracted facts not rated, missing
confidence rated, head decides the source, old-version citations follow the
head, edges, unchanged count, truncation, read-only, errors, and a proptest
over random lineage DAGs with mixed sources and both combinators and all
missing-confidence policies: the rated set equals the cited leaves from the
source, and each `after` equals `computed_confidence` once every rated fact
is really rewritten with the new confidence.

## Not done

- No MCP tool (experimental cohorts ship in no build yet; see #3995).
- No `AS OF` form; the preview is about a write you are about to make.
- Per-fact re-rating (a list of `(fact, confidence)`) is a small extension of
  the same hook if a caller asks for it.
