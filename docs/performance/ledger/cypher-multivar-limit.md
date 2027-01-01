# Ledger: a multi-variable Cypher `LIMIT` without `ORDER BY` reads the whole graph

Harness: `examples/ledger_cypher_multivar_workload.rs` with
`LEDGER_SET=limit` (`--features cypher`), the fixture described in
[cypher-multivar-anchor.md](cypher-multivar-anchor.md): three labels, unique
`email` and `name`, skewed `city` with nulls, 1 to 60 versions per node,
deletions, retractions, a second namespace, power-law `KNOWS` edges (hubs at
low ids, about 4 out-edges per node) and self-loops. Equality indexes on
`(Person, email)` and `(Person, city)`.

The workload is an agent that looks at a graph that it does not know:

| # | Statement |
|---|---|
| q0 | `MATCH (a:Person)-[:KNOWS]->(b) RETURN a.name, b.name LIMIT 25` |
| q1 | `MATCH (a)-[r]->(b) RETURN a, r, b LIMIT 25` |
| q2 | `MATCH (a:Person)-[:KNOWS]->(b) WHERE a.status = 'active' AND b.city = '<c>' RETURN a.name, b.name LIMIT 10` |
| q3 | `MATCH (a:Person)-[:KNOWS]->(b)-[:KNOWS]->(c) RETURN a.name, b.name, c.name SKIP 20 LIMIT 20` |
| q4 | `MATCH (a:Person)-[:KNOWS]->(b), (b)-[:KNOWS]->(c:Company) RETURN a.name, c.name LIMIT 10` |
| q5 | `MATCH (a:Person {email: '<e>'})-[:KNOWS]->(b) RETURN a.name, b.name LIMIT 10` (the index already makes this one cheap) |

Two worst cases are not in the workload. They run only with `LEDGER_ONLY`:

| # | Statement |
|---|---|
| q6 | `MATCH (a:Person)-[:KNOWS]->(b) WHERE b.age > 1000 RETURN a.name, b.name LIMIT 10` (no row passes, so the limit never fills) |
| q7 | `MATCH (a:Person)-[:KNOWS]->(b) RETURN a.name, b.name LIMIT 1000000` (larger than the result) |

## How this was found

A probe ran about 45 MCP tools and queries at 2,000 and 16,000 nodes, to find
calls whose cost grows with the graph while their answer does not.
`MATCH (a)-[r:KNOWS]->(b) RETURN a.name, b.name LIMIT 5` was the slowest
current-state query. The same `LIMIT` on a pattern with one variable did not
grow. (The probe used times only to choose a target. Nothing below uses them.)

## Mechanism

A statement that reads two or more variables goes to the multi-variable
evaluator (`src/cypher/multi_pattern.rs`), not to the planner. The evaluator
applied `SKIP` and `LIMIT` last. Before that, `MultiEval::match_env`:

1. copied every node that can be the first node, and sorted the copies by id;
2. walked every edge of each of them, and cloned a binding for each row;
3. did the same for the next comma pattern, for every row so far.

`match_env` also counts its bindings against a cap
(`max_schema_as_of_entities`, 50,000 by default). So on a graph with more than
50,000 relationships, `MATCH (a)-[r]->(b) RETURN a, r, b LIMIT 25` was not slow.
It was **refused**: "multi-pattern result exceeds 50000 intermediate bindings".

There is no `explain()` for this path: the evaluator does not build a
`PhysicalPlan`. The plan shape is "scan and copy every first node, match every
binding, slice".

## Baseline (trunk `12340a1`)

### Instructions (callgrind, `--toggle-collect='*run_queries*'`, 4 iterations)

`LEDGER_BINDING_CAP` is at its high default here, so no statement is refused.

| Nodes | total |
|---:|---:|
| 1,000 | 418,965,920 |
| 5,000 | 2,201,319,613 |
| 20,000 | 9,037,256,289 |

| 5,000 nodes | instructions | share |
|---|---:|---:|
| q0 | 228,865,575 | 10.4% |
| q1 | 304,158,519 | 13.8% |
| q2 | 82,969,250 | 3.8% |
| q3 | 970,256,855 | 44.1% |
| q4 | 616,623,421 | 28.0% |
| q5 | 423,961 | 0.0% |
| q6 (worst case) | 127,914,185 | |
| q7 (worst case) | 492,131,806 | |

Profile at 5,000 nodes (inclusive): `match_env` 79.7%, in it the edge walk
(`extend_edges`) 68.3%. Dropping the bindings that the `LIMIT` cut off is
another 15.7%. Projecting the rows that are returned is 0.7%.

### Statements that the default cap refuses

`LEDGER_BINDING_CAP=50000`, one iteration:

| Nodes | refused |
|---:|---|
| 1,000 | none |
| 5,000 | q3 |
| 20,000 | q0, q1, q3, q4 |

### Results

- `LEDGER_SET=limit LEDGER_MODE=verify` (126 statements; the rows are the
  first rows, in order, of the statement without `SKIP` and `LIMIT`): 0
  mismatched. Digest at 1,000 nodes `863f42dc954c714e` (22,002 rows), at 5,000
  nodes `b01650bfc2dcbc30` (109,329 rows).
- `LEDGER_MODE=dump` of the default set (1,485 statements): 1,000 nodes
  `6902fce0f060f952` (77,977 rows), 5,000 nodes `622386340abe6a50` (415,557
  rows).
- Guard: `limit_returns_a_slice_of_the_full_match`
  (`src/cypher/multi_pattern/tests.rs`), a property test on random graphs.
