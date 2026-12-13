# Ledger: AQL `AS OF` traversals (profile, no read-path change)

Harness: `examples/ledger_asof_traversal_workload.rs` (fixture described in
its module docs and in `async-wal-backpressure.md`). Statements, through
`AletheiaDB::execute_aql`, each re-parsed and re-planned per call:

| # | Statement |
|---|---|
| s0 | `AS OF '<t>' MATCH (n {id: <probe>})-[:KNOWS]->(f) RETURN f.name` |
| s1 | `AS OF '<t>' MATCH (n {id: <hub>})<-[:KNOWS]-(f) RETURN f.name` |
| s2 | `AS OF '<t>' MATCH (n {id: <probe>})-[:KNOWS]->(m)-[:KNOWS]->(f) RETURN f.name` |

`verify` compares every statement's sorted `(far node, name)` rows with a
model computed from the fixture's write schedule (edge creation, updates,
retractions and deletes, node renames), at day boundaries around every kind
of edge change: 7,722 statements, 44,025 model rows, 0 mismatches at 1,000
nodes. A hop binds each reachable node once (node-distinct reachability in
`TraversalIterator`), so parallel edges give one row; the model follows that.

## Profile (trunk `9b41b36`, 3,000 nodes, 10,957 edges, 200 iterations)

callgrind, `--toggle-collect='*run_queries*'`: 101,127,124 Ir for 600
statements and 10,229 rows.

| Statement | Ir | Share | Rows |
|---|---:|---:|---:|
| s0 (leaf probe, out) | 12,788,513 | 12.6% | 475 |
| s1 (hub, in) | 69,360,921 | 68.6% | 8,503 |
| s2 (two hops) | 23,575,762 | 23.3% | 1,251 |

Ranked inclusive costs over the whole run:

| Cost | Share |
|---|---:|
| Parse + convert (`parse_query`) | 13.8% |
| Plan (`QueryPlanner::plan`) | 5.8% |
| Far-node reconstruction (`fetch_target_node` -> `get_node_at_time`) | 16.6% |
| `RETURN f.name` projection (`ProjectIterator` minus its input) | ~14% |
| Edge visibility (`find_edge_version_at_time`) | 9.1% |
| Temporal adjacency candidates (`get_*_with_label_at_time`) | 6.8% |

For a leaf probe (s0) the front end is about half the statement: parse 31%,
plan 14%.

## Negative result

`ProjectIterator` re-interns each projected key per row (`PropertyMap::get`
and `PropertyMapBuilder::try_insert` both go through the global interner).
Resolving the keys once at construction and using `get_by_interned_key` /
`try_insert_by_key` measured -4.7% Ir on the whole run (96,402,746) and
-7.6% on s1 (64,062,083): under the 20% floor, reverted. The other per-row
costs are each under 17% of s1. The temporal-adjacency dedup set is the
subject of open PR #3887. Only the front end (no prepared-plan cache) is a
single mechanism large enough to clear the floor, and that is a feature
decision.

## Reproduce

```text
cargo build --profile bench --features cypher --example ledger_asof_traversal_workload
LEDGER_MODE=verify LEDGER_NODES=1000 target/release/examples/ledger_asof_traversal_workload
valgrind --tool=callgrind --toggle-collect='*run_queries*' \
    target/release/examples/ledger_asof_traversal_workload
LEDGER_ONLY=1 valgrind --tool=callgrind --toggle-collect='*run_queries*' \
    target/release/examples/ledger_asof_traversal_workload
```
