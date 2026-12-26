# ADR-0079: `BETWEEN` is the union of `AS OF` over the range

**Status:** Accepted
**Date:** 2026-12-24
**Deciders:** AletheiaDB Core Team
**Categories:** query-engine, temporal
**Related:** Issue #4149, Issue #552, Issue #4003, Issue #4100

## Context

`BETWEEN a AND b` on a label scan returns every node state that is believed now
and was valid at some instant of `[a, b)`. A relationship pattern under
`BETWEEN` picked its first node this way, then followed the current edges. It
missed edges that had ended and returned edges that began later, with no error.

A hop over a range needs two rules that a label scan does not: which state of
the target node to return, and whether the edge and both nodes must be valid at
the same time.

## Decision

A `BETWEEN` query returns the union of the same query `AS OF (v, now)`, for
every instant `v` of the range. The label scan already has this meaning. It
settles both rules:

- All nodes and edges of a path must be valid together at one instant or more.
- The target gives one row for each state it had while the path was valid. On a
  single hop, each state of each edge gives its own row, because `AS OF` gives
  one row per edge (Issue #4100). An edge that was updated in the range thus
  gives two rows, whether or not the query reads the edge.

`RangeTraversalIterator` keeps, for each path, the set of instants at which the
whole path is valid. A hop intersects the set with the valid time of the edge
and of the target state, and drops the path when the set is empty. The set stays
on the row (`QueryRow::valid_instants`), so the next hop of the pattern starts
from it. At each instant a node is reached once, at its shortest depth, as in
the `AS OF` traversal.

Two cases differ from a strict union:

- `OPTIONAL MATCH` gives its null row only if nothing matches in the whole
  range, not whenever some instant has no match.
- A lookup by id gives no row outside the node's valid time. `AS OF` reports
  `NodeNotFoundAtTime`.

A transaction-time range has no such reading yet. Lookups and traversals refuse
it with `UnsupportedFeature`, as the label scan does.

## Alternatives

- **Refuse `BETWEEN` on patterns.** Small, and no more wrong rows, but the
  question "who did Alice know between 2001 and 2004?" stays unanswered.
- **Test each edge against the range alone.** Simpler, but it joins an edge of
  2001 to an edge of 2004 and reports a path that never existed.

## Consequences

- The search for one start node runs to its end before its first row, because a
  later path can add instants to a target already found. It checks the query
  deadline before each node it expands.
- The property test `between_is_the_union_of_as_of` compares `BETWEEN` with
  `AS OF` at every instant, over random histories and patterns.
