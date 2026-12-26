# ADR-0087: One Query Uses Several Cores

**Status:** Accepted
**Date:** 2026-12-26
**Deciders:** AletheiaDB Core Team
**Categories:** query, performance
**Related:** ADR-0086 (parallel cursors)

## Context

The query executor pulls one row at a time through a chain of iterators, so a
query over the whole graph uses one core. `QueryBuilder::parallel()` and
`ExecutionConfig::parallel` existed, and nothing read them. Parallel cursors
(ADR-0086) let several clients share a scan, but they need a client that opens
them, and they refuse sorts and aggregates.

## Decision

The executor splits a large query across the cores. It is on by default, and
the rows and their order are those of one core.

**Split by start node.** A scan, and the filters, hops and projections over it,
turn each start node into rows without looking at another one. The start nodes
split into chunks of 1,024. Each chunk runs its own copy of those operators
(`src/query/executor/parallel.rs`), and the rows come out chunk by chunk.

**Reduce in the chunk.** Passing a row between cores costs about 0.5 µs, which
is as much as a hop costs. So `DISTINCT`, `ORDER BY` with a `LIMIT`, vector
ranking, counts and aggregates run in each chunk first, and once more over the
results. Values whose sum depends on the order (`sum`, `avg`, `collect` and
`DISTINCT` arguments) are kept per chunk and added in row order, so a float sum
has the same last digit as on one core.

**Decide by measuring.** The first chunk runs on the calling thread and streams
its rows, so a small query or a small `LIMIT` never reaches the pool. The next
chunk is timed. The query moves to the pool only if a chunk takes at least
200 µs, and at least 1 µs for each row it gives. `QueryBuilder::parallel()`
skips both rules and moves to the pool after the first chunk.

**Its own rayon pool.** A chunk of an `AS OF` query waits for the historical
read lock. Other code holds that lock while it waits for work on rayon's global
pool. With chunks on the same pool, each could wait for the other forever. All
databases of a process share one query pool, with one thread per core. So many
large queries at once do not start more threads.

**Limits hold for the query.** The deadline stops every chunk, and the breach
counts once. The row and memory caps apply to the rows that leave the executor,
as before.

`AletheiaDBConfig::query_parallelism = off` turns it off.

## What stays on one core

- A page of a cursor: it stops after one page of rows.
- `PROFILE`: its per-operator counters are for one pipeline.
- A plain listing (`MATCH (n) RETURN n`), and a hop or filter whose rows cost
  less to compute than to pass on.
- A scan of a sparse id space, a Cypher pattern that returns several variables,
  and a query that starts from an index (vector search) or from 1,024 listed
  nodes or fewer.
- A sort without a `LIMIT`: its input is computed in parallel, the sort is not.

## Alternatives rejected

- **`std::thread::scope` per query.** Every query would start its own threads.
- **rayon's global pool.** See above: it can deadlock.
- **Decide from the planner's estimate.** Estimates do not know the cost of a
  hop, and a wrong one makes a small query slower. One timed chunk costs
  nothing, because its rows are used.
- **Give rows in any order.** It needs less buffering, but the same query would
  answer in a different order each time.

## Consequences

- `benches/parallel_query.rs`, 100,000 nodes with 4 edges each, on 4 cores:

  | Query | One core | All cores |
  |-------|----------|-----------|
  | Count of one hop | 236 ms | 56 ms |
  | Count of two hops | 1,325 ms | 409 ms |
  | One hop, grouped count | 342 ms | 97 ms |
  | One hop, filter on the target | 265 ms | 76 ms |
  | One hop, `ORDER BY ... LIMIT 10` | 256 ms | 104 ms |
  | `AS OF` filter | 28 ms | 19 ms |
  | Filter on a node property | 10.8 ms | 10.3 ms |
  | One hop, every row returned | 247 ms | 247 ms |

- One large query can use every core, so other work on the machine gets slower
  while it runs. A server that wants steady latency for small requests can turn
  it off.
- A query in progress buffers up to 2,048 rows for each running chunk.
- Rows with the same score in a vector ranking come in scan order. Before, the
  order of ties was not defined.
- A new operator that reads each row alone must be added to `row_local_scan`,
  or it stays on one core.
