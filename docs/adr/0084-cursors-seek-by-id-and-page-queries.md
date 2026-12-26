# ADR-0084: Cursor Pages Seek by Id, and `query` Pages Unsorted Results

**Status:** Accepted
**Date:** 2026-12-25
**Deciders:** AletheiaDB Core Team
**Categories:** api, query, performance
**Related:** Issue #3360 (cursors), Issue #3236 (point-in-time finders), Issue
#3353 (token budgets), Issue #4164 (rows repeated across budget-cut pages)

## Context

The MCP cursors pinned a snapshot and an id, but each page ran the full
candidate scan again and dropped what came before the id. Reading a large label
to the end cost pages x rows. The scan also ended at the 50,000-candidate cap,
so a larger label could not be read to the end. The `query` tool had no cursor.

## Decision

**Seek.** A node or adjacency page starts at the id after the last one it
returned and stops one row past the page. The first page counts
`total_matching`, and the token carries that count. A page that reaches the
candidate cap ends early and gives a cursor, so the cap bounds a page and not
the scan.

**`query` cursors.** The token holds the request and a position: the start node
id, how many rows of that node are already returned, and what is left of
`SKIP` and `LIMIT`. The executor runs the plan from that start node. This is
right only when a row depends on its start node and nothing else, so any plan
with a step that needs the whole result (sort, distinct, aggregate, ranking,
mid-query limit) is refused with `unsupported_construct`.

**Snapshot.** "Now" is `AletheiaDB::stable_now()`: a transaction time just
before the next commit. With the wall clock, a commit in flight could get a
timestamp at or below the snapshot and appear only on a later page. The token
carries the logical part of the timestamps, so a page reads the same point.
A transaction time that the caller gives and that is later than `stable_now()`
is lowered to it (Issue #4225). It is not a closed moment, so commits between
two pages would fall inside it. Nothing is committed after `stable_now()` yet,
so the first page has the same rows as at the time given. Refusing such a time
was the alternative. It would fail a client whose clock runs a little fast.

## Alternatives rejected

- **Keep open result sets on the server.** They hold memory for every client
  that stops reading, and they need eviction rules. The token design (#3360)
  has no such state.
- **Row offsets for `query`.** Every page would run the query from the start,
  which is what `SKIP` does already.
- **Sorted cursors.** A page after sort key K needs an index on the key or a
  full sort per page. Neither exists yet. `ORDER BY ... LIMIT` stays the way to
  read a sorted top-N.

## Consequences

- `benches/mcp_cursor_paging.rs`, 40,000 nodes, 100 per page: a `list_nodes`
  page took 17 to 20 ms before and takes 0.19 ms at any depth. A `query` page
  takes 0.5 to 0.6 ms. The same middle page read with `SKIP` takes 2.9 ms.
- Page cost no longer grows with depth, except for `traverse`, whose position
  is a depth-first walk that does not fit in a token.
- A start node with many rows is read again from its first row when a page
  ends inside it.
- A client must follow the cursor until it is absent. A short or empty page is
  not the end.
- A page reports the position of each row, so a token budget that cuts it can
  sign a cursor for the first dropped row (Issue #4164).
