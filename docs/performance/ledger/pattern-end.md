# Ledger: a pattern that names its last node reads every first node

Harness: `examples/ledger_pattern_end_workload.rs`. The fixture has 5,000 nodes
by default: 95% `Person`, 5% `Company`, four power-law `KNOWS` edges for each
person (hubs, leaves, self-loops, parallel edges), employers skewed so that a few
companies employ many people, 1 to 40 versions per person, deletions that leave
their edges behind, retractions, and a second namespace. Equality indexes on
`(Person, email)`, `(Company, name)`, `(Company, sector)` and
`(Company, founded)`; `Person.status` has none.

The workload is a caller that asks about people and employers, through
`execute_aql`:

| # | Statement |
|---|---|
| s0 | `MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE c.name = .. RETURN p.name, p.title` |
| s1 | `MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE p.email = .. RETURN c.name` |
| s2 | `MATCH (a:Person)-[:KNOWS]->(b:Person)-[:WORKS_AT]->(c:Company) WHERE c.name = .. RETURN a.name, b.name` |
| s3 | `MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.email = .. RETURN b.name, b.title` |
| s4 | `MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE p.status = 'active' AND c.name = .. RETURN p.name ORDER BY p.name LIMIT 10` |
| s5 | `MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE b.email = .. RETURN a.name, r.since` |
| s6 | s0 for the largest employer (outside the mix, `LEDGER_ONLY=6`) |
| s7 | who works in the most common sector (outside the mix, `LEDGER_ONLY=7`) |

`run` does 20 rounds of s0 to s5 inside `run_queries`.

## Baseline (trunk `de63a0d`)

A plan starts at the first node of the pattern. An index is used only for a
condition on that node (s1, s3). For a condition on a later node, the scan loads
each `Person`, the traversal loads the far node of each edge, and the filter
drops almost all of them, although the index on `(Company, name)` leads to the
company and its incoming edges lead to the people.

```text
s0  Filter [Eq { key: "name", value: "C420" }]                      | actual rows: 35
      └─ Filter [HasLabel("Company")]                               | actual rows: 3378
        └─ IndexedTraversal (depth=1, dir=Outgoing) [WORKS_AT]      | actual rows: 3378
          └─ NodeScan [label=Person]                                | actual rows: 4647
s2  Filter [Eq { key: "name", value: "C420" }]                      | actual rows: 71
      └─ Filter > IndexedTraversal [WORKS_AT]                       | actual rows: 12049
        └─ Filter > IndexedTraversal [KNOWS]                        | actual rows: 18259
          └─ NodeScan [label=Person]                                | actual rows: 4647
s5  Filter [Eq { key: "email", value: "u114@ex.org" }]              | actual rows: 12
      └─ Filter > IndexedTraversal [KNOWS]                          | actual rows: 18259
        └─ NodeScan [label=Person]                                  | actual rows: 4647
```

### Instructions

callgrind, `--toggle-collect='*run_queries*'`, 20 rounds, on one core
(`taskset -c`), so that no part of a query runs on a pool thread that callgrind
does not count.

| Nodes | s0 to s5 |
|---:|---:|
| 1,000 | 833,752,656 |
| 5,000 | 3,846,084,855 |
| 20,000 | 15,385,253,971 |

| 5,000 nodes | instructions | share of the mix |
|---|---:|---:|
| s0 | 349,689,198 | 9.1% |
| s1 | 1,262,433 | 0.03% |
| s2 | 2,147,260,056 | 55.8% |
| s3 | 1,612,014 | 0.04% |
| s4 | 239,486,861 | 6.2% |
| s5 | 1,101,646,301 | 28.6% |
| s6 (outside the mix) | 361,629,515 | |
| s7 (outside the mix) | 411,082,982 | |

The four statements that name a later node are 99.9% of the instructions. The
traversals and the scans below them take 79% (`TraversalIterator::next`,
inclusive).

### Equivalence baseline

- `LEDGER_MODE=verify`: `mismatched_queries=0` in 96 statements at 1,000 nodes
  (3,221 rows) and at 5,000 nodes (14,782 rows). The oracle walks the edges
  through the Rust API.
- `LEDGER_MODE=dump` hashes the rows of 6,624 statements under three namespace
  scopes and at a past time: 1,000 nodes `e1171182eba447f9` (128,114 rows), 2,500
  nodes `9baebe90e484845c` (306,267 rows).
- `an_index_on_a_later_node_does_not_change_the_rows` (proptest,
  `tests/integration/pattern_end_index.rs`): random graphs, 600 queries, the rows
  and their order with and without the index.
