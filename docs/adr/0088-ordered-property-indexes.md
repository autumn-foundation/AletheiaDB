# ADR-0088: Ordered Property Indexes, and Index Definitions That Survive a Restart

**Status:** Accepted
**Date:** 2026-12-26
**Deciders:** AletheiaDB Core Team
**Categories:** index, query-engine, performance, api
**Related:** ADR-0084 (cursor pages), Issue #3821 and Issue #3830 (equality index)

## Context

The only property index was a hash map that answers `=`. A range and an
`ORDER BY ... LIMIT` read every node of the label. The index was also hard to
use: only the Rust API could create it, a restart forgot it, and a second
`enable` was an error.

## Decision

1. **A second kind of index, `ordered`.** It is a sorted set of
   `(value, node id)` for one label and one property, behind one `RwLock`. The
   order is `PropertyValue::total_order`, the order of `ORDER BY`.
2. **Every node of the label has an entry.** A node without the property has a
   null entry. `ORDER BY` returns such nodes, so an index without them could not
   answer it.
3. **An index never decides a result.** The planner keeps the whole `WHERE`
   above a range scan and the sort above an order scan. A range scan returns
   nodes by ascending id, as the label scan does. The sort stops early, because
   the scan tells it that the rows are in order. If an index is dropped after
   planning, a label scan takes its place in the same plan.
4. **The planner counts, it does not estimate.** It counts the entries of each
   range, up to 100,000, and takes the smallest.
5. **Only the definitions are saved**, in `property_indexes.dat` in the
   persistence directory. The entries are built again at open. A bad file is
   moved aside and does not stop the open, because an index changes no result.
6. **`enable` can be repeated.** An application that enables its indexes at each
   start must still work now that the database remembers them.

## Consequences

- On 100,000 nodes, a range that keeps 100 nodes goes from 13.8 ms to 25 µs, and
  a top 10 from 16.2 ms to 23 µs. An update of the indexed property goes from
  0.90 µs to 1.64 µs in memory.
- Each index costs memory for each node of its label, and time at each open.
- Writers of one index take one lock. It is a leaf lock, held for one or two
  tree operations.
- The scan of an equality without an index now returns nodes by ascending id. It
  returned hash order, so ties under a `LIMIT` were arbitrary.
- Not covered: `AS OF` reads, edges, several properties in one index, and
  `.albk` backups, which do not carry the definitions.

## Alternatives

- **Save the entries on disk.** A faster open, but a new file that must agree
  with the graph after a crash. The build at open cannot disagree.
- **Write the definitions to the WAL.** This would replicate them, but it is a
  format change for every reader of the WAL. An index is local tuning.
- **A lock-free skip list.** It needs a new dependency, and a value change would
  be two steps that a reader can see between. With the lock, a reader sees a
  moving node exactly once.
- **Index one `(label, a, b)` key.** Useful, but it needs a syntax for the key
  order in every API. It can be added as another kind.

## Amendment (2026-12-28): lists of values

`IN`, and an `OR` of equalities on one property, use the equality index, which
both kinds have. The rule of decision 3 holds: the scan returns nodes by
ascending id and the whole `WHERE` stays above it.

A list reads several buckets of a hash map, and a write can move a node from a
bucket not yet read to one already read. The index counts such moves. A read that
saw a move starts again, and after a few tries it reads the label instead. So a
node that matches the whole time is never lost.

## Amendment (2026-12-29): a later node of a pattern

A pattern whose `WHERE` names a later node can start from the index of that node
(`src/query/planner/pattern_end.rs`). `PatternEndScan` reads the index, follows
the edges against the direction of the pattern, and returns the first nodes it
finds. The rule of decision 3 holds: it returns nodes by ascending id, every first
node that can match is among them, and all hops and filters stay above it. So the
hops run twice, once back and once forward, and the rows and their order are those
of the label scan.

The planner knows how many nodes the index returns, but not how many edges they
have. So the scan has a budget of edges, a quarter of the first nodes, or less
under a small `LIMIT`. When the budget is used up, it reads the label instead, and
the work of the walk is lost. The budget bounds that loss.

The matcher of Cypher patterns with several variables has no plan. It does the
same itself (`src/cypher/multi_pattern/later_node.rs`, 2026-12-30), with the same
walk and the same budget, and then matches the whole pattern from the first nodes
it found.

Not covered: `OPTIONAL MATCH`.
