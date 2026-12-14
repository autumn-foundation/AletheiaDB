# ADR-0075: Trust candidate sets follow the evaluator's head-following graph

**Status:** Proposed
**Date:** 2026-12-14
**Deciders:** Nova (R&D persona), pending review by the maintainer
**Categories:** trust propagation, derivation lineage, experimental

## Context

Derivation lineage records are version-pinned: `C` derived from `B@v1` says
exactly that. Trust propagation (`src/db/trust.rs`) deliberately does not pin:
it resolves each reference to the entity's visible head and follows the head's
lineage, so a correction flows downstream for free (staleness bound zero).

Two features need "the facts whose confidence can move when `X` moves": the
retraction preview and the confidence tripwire. Both built that set from the
version-pinned downstream closure. When an intermediate fact is corrected with
new justification, the two graphs differ in both directions:

- a fact can read `X` with no version-pinned path from `X` (Issue #4042), so
  the features silently miss conclusions;
- a fact can have a version-pinned path from `X` that the evaluator no longer
  follows, so the preview counted it as "unchanged".

## Decision

We will derive every trust candidate set from the graph the evaluator walks,
not from version-pinned lineage. `AletheiaDB::trust_inputs_as_of` (in
`src/db/trust.rs`) exposes the evaluator's one-hop view, built from the same
`resolve_ref` and `visible_lineage` calls, and
`AletheiaDB::trust_dependents` (`src/experimental/reasoning/trust_reach.rs`)
walks its reverse. The preview and the tripwire use it.

Version-pinned APIs keep their semantics: `downstream_lineage`, stale premises
and drift lineage answer "what was derived from this version".

## Consequences

### Positive

- The preview and the tripwire are exact with respect to the evaluator: a fact
  is a candidate iff its computed confidence reads a root.
- Agents get a direct answer to "whose confidence reads this fact?".

### Negative

- Each call is `O(lineage records)`, since there is no entity-keyed reverse
  index; the tripwire builds the graph once per distinct transaction time in a
  page.

### Neutral

- `MAX_DOWNSTREAM_PER_VERSION` disappears from the two experimental modules;
  `truncated` now means only "the depth bound left readers unvisited".

## Alternatives Considered

### Alternative 1: expand every version of every reached entity

Walk the version-pinned closure, but from every version of each entity reached.
This finds the #4042 misses but keeps the false candidates (old versions whose
heads no longer cite the root) and can blow up on long histories.

### Alternative 2: an entity-level reverse index maintained on writes

Exact and `O(reach)`, but it adds write-path state and recovery work for an
experimental feature. Revisit if a shipped caller needs the speed.

## Implementation Notes

Plan: `docs/plans/2026-12-14-trust-reach.md`. Tests:
`src/experimental/reasoning/trust_reach/tests.rs` (BFS vs shortest-path
oracle; end-to-end agreement with `computed_confidence_if_retracted`).
