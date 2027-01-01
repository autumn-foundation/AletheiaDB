# Ledger: a Cypher pattern that names its last node reads every first node

Harness: `examples/ledger_pattern_end_workload.rs` with `LEDGER_LANG=cypher`. The
fixture and the statements are those of [`pattern-end.md`](pattern-end.md): 5,000
nodes by default, power-law `KNOWS` edges, skewed employers, 1 to 40 versions for
each person, deleted and retracted nodes, a second namespace, and equality indexes
on `(Person, email)`, `(Company, name)`, `(Company, sector)` and
`(Company, founded)`.

Each statement names two variables or more, so `execute_cypher` answers it with
the multi-variable matcher (`src/cypher/multi_pattern.rs`). The planner, and its
`PatternEndScan`, do not run.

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
| s8 | who knows somebody in that sector (outside the mix, `LEDGER_ONLY=8`) |

`run` does 20 rounds of s0 to s5 inside `run_queries`.

## Baseline (trunk `f818567`)

The matcher uses an index only for a condition on the first node of a pattern (s1,
s3). For a condition on a later node it scans all nodes, clones and sorts each
`Person`, then loads each edge and each far node, and drops almost all of them.
The matcher has no plan to print, so the table counts its calls.

### Instructions

callgrind, `--toggle-collect='*run_queries*'`, 20 rounds, on one core.

| Nodes | s0 to s5 |
|---:|---:|
| 1,000 | 698,498,484 |
| 5,000 | 3,490,625,897 |
| 20,000 | 14,225,186,196 |

| 5,000 nodes | instructions | share of the mix |
|---|---:|---:|
| s0 | 429,885,112 | 12.3% |
| s1 | 1,101,944 | 0.03% |
| s2 | 1,838,596,750 | 52.7% |
| s3 | 1,645,155 | 0.05% |
| s4 | 309,665,423 | 8.9% |
| s5 | 916,344,757 | 26.3% |
| s6 (outside the mix) | 447,421,806 | |
| s7 (outside the mix) | 509,766,218 | |
| s8 (outside the mix) | 2,223,169,665 | |

| 5,000 nodes, s0 to s5 | instructions, inclusive | calls |
|---|---:|---:|
| `MultiEval::match_env` | 99.3% | 120 |
| `MultiEval::extend_edges` | 84.7% | 698,280 |
| `CurrentStorage::get_edge` | 12.8% | 3,398,254 |
| `CurrentStorage::get_node` | 4.3% | 1,208,697 |
| nodes tested as a first node | 2.8% | 391,400 |

The mix returns 3,254 rows: 1,044 edge loads and 371 node loads for each row.

### Equivalence baseline

- `LEDGER_MODE=verify`: `mismatched_queries=0` in 96 statements at 1,000 nodes
  (3,221 rows) and at 5,000 nodes (14,782 rows). The oracle walks the edges
  through the Rust API.
- `LEDGER_MODE=dump` hashes the rows of 6,624 statements: 1,000 nodes
  `49fc195ee57d859d` (117,728 rows), 2,500 nodes `b4b7d8e724e6c7f4` (285,343
  rows). The matcher refuses 2,712 of them (one namespace, `AS OF`, depth ranges),
  and the digest holds each refusal as one row.
- `an_index_on_a_later_node_does_not_change_the_cypher_rows` (proptest,
  `tests/integration/cypher_pattern_end_index.rs`): random graphs, about 750
  statements, the rows, their order and the errors with and without the index.

## Change

When the index of a later node gives far fewer nodes than there are first nodes,
the matcher reads that index, follows the edges against the direction of the
pattern, and tries only the first nodes it finds
(`src/cypher/multi_pattern/later_node.rs`). It uses the walk and the budget of
`PatternEndScan`: a quarter of the first nodes. The match itself does not change.

## After

Same harness, same tool.

| Nodes | before | after | |
|---:|---:|---:|---:|
| 1,000 | 698,498,484 | 53,661,840 | -92.3% |
| 5,000 | 3,490,625,897 | 153,070,297 | -95.6% |
| 20,000 | 14,225,186,196 | 211,967,353 | -98.5% |

| 5,000 nodes | before | after | |
|---|---:|---:|---:|
| s0 | 429,885,112 | 7,774,111 | -98.2% |
| s1 | 1,101,944 | 1,098,732 | -0.3% |
| s2 | 1,838,596,750 | 134,310,839 | -92.7% |
| s3 | 1,645,155 | 1,660,932 | +1.0% |
| s4 | 309,665,423 | 5,207,061 | -98.3% |
| s5 | 916,344,757 | 7,632,070 | -99.2% |
| s6 (outside the mix) | 447,421,806 | 46,413,157 | -89.6% |
| s7 (outside the mix) | 509,766,218 | 167,839,704 | -67.1% |
| s8 (outside the mix) | 2,223,169,665 | 2,240,706,205 | +0.8% |

| 5,000 nodes, s0 to s5, calls | before | after | |
|---|---:|---:|---:|
| `CurrentStorage::get_edge` | 3,398,254 | 142,121 | -95.8% |
| `CurrentStorage::get_node` | 1,208,697 | 47,940 | -96.0% |
| nodes tested as a first node | 391,400 | 7,436 | -98.1% |

The walk is 1.1% of the new total. s1 and s3 already start from an index that gives
one node, so no walk is tried. In s8 the walk has too many edges and gives up: the
0.8% is the lost walk.

The digests of `dump` are those of the baseline at 1,000 and at 2,500 nodes, also
for AQL (`e1171182eba447f9`), whose scan shares the walk. `verify` has 0
mismatches at 1,000 and at 5,000 nodes. No write path changes.
