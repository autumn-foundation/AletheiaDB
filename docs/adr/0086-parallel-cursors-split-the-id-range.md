# ADR-0086: Parallel Cursors Split the Id Range

**Status:** Accepted
**Date:** 2026-12-26
**Deciders:** AletheiaDB Core Team
**Categories:** api, query, performance
**Related:** ADR-0084 (cursor pages seek by id), Issue #3360 (cursors)

## Context

A cursor names the page after it, so the pages of one scan are read one after
another. A client with many cores, or many workers, cannot read a large result
faster than one request at a time. Splitting the work by hand, with a filter
per worker, gives each worker its own snapshot, so rows can be missed or
repeated under writes.

## Decision

`parallel: N` on the first call of `query`, `list_nodes` or
`find_nodes_at_time` returns up to `N` cursors (at most 64) and no rows.

**Split by start-node id.** ADR-0084 made every scan read its start nodes in id
order and seek to a position. A parallel cursor is that scan with an end: the
token carries `until`, the first id that is not its own. The split points come
from the list of nodes with recorded history, so the ranges hold about the same
number of nodes. They have no gap and no overlap, and the last one has no end.

**One snapshot.** The first call pins it and every token carries it. A node
written later gets an id in the last range, and the snapshot hides it.

**All or nothing.** Each cursor takes a slot under the live-cursor cap. The set
is registered under one lock: if it does not fit, no cursor opens.

**A finished scan frees its slot.** Slots were freed only by expiry. With one
cursor per scan that rarely mattered; two parallel reads of 64 would have
filled the default cap of 128 for five minutes.

**`SKIP` and `LIMIT` are refused.** They count rows over the whole result, and
parallel readers have no shared count. The rest of the `unsupported_construct`
list of ADR-0084 applies too.

## Alternatives rejected

- **Parallel execution inside one call.** The caller still gets one page at a
  time, and one client can take every core. It can be added later without
  changing this contract.
- **Split by hash of the id.** The parts are even for every label, but each
  cursor must walk all ids and drop the others' nodes, so total work grows with
  `N`.
- **Split by the rows of the query.** Even parts, but it needs the result
  before the first page.
- **The client passes id bounds.** It cannot know good bounds, and wrong ones
  lose rows silently.

## Consequences

- `benches/mcp_cursor_paging.rs`, every row of 40,000 nodes, 1,000 per page,
  one thread per cursor, on 4 cores that the client threads share:

  | Scan | 1 cursor | 2 cursors | 4 cursors |
  |------|----------|-----------|-----------|
  | `list_nodes` | 115 ms | 69 ms | 39 ms |
  | `query`, all nodes | 192 ms | 226 ms | 102 ms |
  | `query`, one hop | 271 ms | 247 ms | 121 ms |

- `query` gains little or nothing at 2 cursors with the glibc allocator. Stack
  samples show the worker threads waiting on the lock of one malloc arena. The
  same benchmark with jemalloc preloaded: 150, 80 and 50 ms for all nodes, 227,
  127 and 82 ms for one hop. The read path itself scales.
- The parts are even over all nodes, not per label or per row. A label written
  in one block can fall into a few of the ranges, and start nodes with many
  rows make a part slow. A client can open more cursors than it has workers.
- A client that stops reading keeps its slots until the cursors expire.
