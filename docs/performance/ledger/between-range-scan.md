# Ledger: `BETWEEN` range scans materialize every version a `WHERE` drops

Harness: `examples/ledger_between_range_workload.rs`. Fixture: the
`ledger_asof_property_workload` fixture (two labels, 60-version nodes every
50th node and 1 to 8 versions otherwise, renames on day 5, 30% null `city`,
valid-time deletes on day 6, power-law `KNOWS` edges), written through
valid-time supersession. Statements, through `AletheiaDB::execute_aql`:

| # | Statement |
|---|---|
| s0 | `BETWEEN <a> AND <a+7 days> MATCH (n:Person) WHERE n.age = <v> RETURN n.name` |
| s1 | `BETWEEN <day 0> AND <day 62> MATCH (n:Person) WHERE n.name = 'R<p>' RETURN n.age` |
| s2 | `BETWEEN <a> AND <a+1 day> MATCH (n:Company) RETURN n.name` |

`run` executes 50 iterations of the three statements inside `run_queries`.
`verify` checks each statement's `(node, version)` set against a
`get_node_at_time` oracle: 288 statements, 12,788 oracle rows, 0 mismatches
at 1,000 nodes.

## Plan (trunk `05e75f2`, `LEDGER_MODE=explain`)

```text
Project (name)
  └─ Filter [Eq { key: "age", value: Int(25) }]
    └─ TemporalNodeRangeScan (valid=[1578441600000000.0, 1579046400000000.0), tt=<now>) [label=Person]
```

`TemporalNodeRangeScanIterator::new` walks every candidate node's version
chain under one historical read lock, reconstructs each version believed at
`tt` whose valid interval overlaps the range, and pushes a full `QueryRow`
for it into a `Vec`. The `Filter` above then pulls each row out and drops
most of them.

Work counter over the `run` workload at 1,000 nodes (`explain` mode: each
statement without its `WHERE`, against the statement):

| Rows stored by the range scan | Rows returned | Kept |
|---:|---:|---:|
| 316,920 | 6,977 | 2.20% |

## Profile (callgrind, `--toggle-collect='*run_queries*'`, `LEDGER_QUERY_ITERS=50`)

| Nodes | Ir in `run_queries` |
|---:|---:|
| 1,000 | 450,349,310 |
| 3,000 | 2,642,812,339 |
| 6,000 | 5,901,903,413 |

At 1,000 nodes (inclusive):

| Function | Ir | Share |
|---|---:|---:|
| `TemporalNodeRangeScanIterator::new` | 298,210,512 | 66.7% |
| `FilterIterator::next` | 121,413,476 | 27.0% |
| `__memcpy_avx_unaligned_erms` (row moves, `realloc`) | 117,089,086 | 26.0% |
| `realloc` | 73,377,974 | 16.3% |
| `RawVec<QueryRow>::grow_one` (the scan's result `Vec`) | 59,210,673 | 13.2% |
| `HistoricalStorage::reconstruct_node_properties` | 37,896,556 | 8.4% |

At 3,000 and 6,000 nodes the scan's working set passes the 10,000-version
reconstruction cache, so `reconstruct_node_properties` grows to 54% of the
run (530,115 full reconstructions at 3,000 nodes) and `FilterIterator::next`
is 16.9% (3,000) and 18.3% (6,000).

Per statement (`LEDGER_ONLY=<k>`):

| Nodes | s0 | s1 | s2 |
|---:|---:|---:|---:|
| 1,000 | 105,328,101 | 299,307,015 | 42,959,997 |
| 3,000 | 378,711,444 | 2,021,644,377 | - |
| 6,000 | 859,948,765 | 4,930,123,672 | - |

Result digest (`LEDGER_MODE=dump`, 3,000 nodes, 9,900 statements, 1,401,612
rows): `efa54492e78c7dbb`.
