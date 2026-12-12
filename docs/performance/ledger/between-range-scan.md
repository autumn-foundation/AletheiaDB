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

## Hypothesis

The scan materializes a full `QueryRow` for every overlapping version, grows
its result `Vec` by doubling (each `realloc` copies every row stored so far),
and moves each row out again for the separate `FilterIterator`, which drops
97.8% of them. Evaluating the same predicate on each version's `Node` before
its row is stored removes the result-vector slot, the `realloc` copies, the
move and the filter stage for every dropped row. Reconstruction is unchanged:
the predicate needs each version's properties.

## Change

`QueryExecutor::build_op` builds `Filter` directly over
`TemporalNodeRangeScan` as one iterator,
`TemporalNodeRangeScanIterator::with_row_filter`, which calls
`FilterIterator::keeps_node_row` (the decision `FilterIterator::next` makes
for a node row with no traversed edge) before pushing a row. It does this
only when the plan is not profiled (`PROFILE` still reports both operators)
and the predicate has no provenance leaf (a provenance leaf reads historical
storage, whose read lock the scan holds). The namespace scope filter still
wraps the scan's output; both are row filters, so their order changes neither
the rows nor their order. The physical plan and `explain()` are unchanged.
No index, no lock-order change, no on-disk change.

## After (same harness, same fixture)

| Nodes | Before Ir | After Ir | Delta |
|---:|---:|---:|---:|
| 1,000 | 450,349,310 | 309,248,796 | -31.3% |
| 3,000 | 2,642,812,339 | 2,221,001,001 | -16.0% |
| 6,000 | 5,901,903,413 | 4,839,256,286 | -18.0% |

Per statement (`LEDGER_ONLY=<k>`):

| Nodes | Statement | Before Ir | After Ir | Delta |
|---:|---|---:|---:|---:|
| 1,000 | s0 week window, `age =` | 105,328,101 | 79,667,940 | -24.4% |
| 1,000 | s1 full history, `name =` | 299,307,015 | 188,718,061 | -36.9% |
| 1,000 | s2 no `WHERE` (not fused) | 42,959,997 | 41,769,439 | -2.8% |
| 3,000 | s0 | 378,711,444 | 294,502,918 | -22.2% |
| 3,000 | s1 | 2,021,644,377 | 1,637,852,553 | -19.0% |
| 6,000 | s0 | 859,948,765 | 710,454,751 | -17.4% |
| 6,000 | s1 | 4,930,123,672 | 4,035,032,841 | -18.2% |

The absolute saving grows with the fixture (141M, 422M, 1,063M Ir for the
whole run); the share falls past 1,000 nodes because the range scan then
misses the 10,000-version reconstruction cache, a cost this change does not
touch (`full_reconstructions` 530k at 3,000 nodes before and after; cache
capacity is not configurable, see `asof-scan-cache-cliff.md`).

At 1,000 nodes (inclusive):

| Function | Before Ir | After Ir |
|---|---:|---:|
| `FilterIterator::next` | 121,413,476 | not called |
| `RawVec<QueryRow>::grow_one` | 59,210,673 | not called |
| `__memcpy_avx_unaligned_erms` | 117,089,086 | 5,085,507 |
| `realloc` | 73,377,974 | 15,427,807 |
| `reconstruct_node_properties` | 37,896,556 | 37,902,744 |

Rows stored by the range scan over the 1,000-node run: 316,920 before, 6,977
after (the rows returned).

## Equivalence

- `LEDGER_MODE=dump` at 3,000 nodes (9,900 statements over 55 windows x 60
  probes, 1,401,612 rows; node, version, label, properties, row time and
  columns, sorted): `efa54492e78c7dbb` before and after.
- `run` sinks are identical at every size (6,977 / 18,339 / 35,296 rows).
- `between_fused_where_matches_separate_filter_on_edge_cases` (unit): 10
  `WHERE` shapes (`=`, `>`, `<>`, string equality, `IS NULL`, `IS NOT NULL`,
  equality on a missing key, `NOT` on a missing key, `OR`, `AND NOT`) x 6
  windows at and across every valid-time boundary of a fixture with a rename,
  a property change and a valid-time delete: the fused execution returns the
  rows, in order, that the profiled (unfused) execution returns.
- `fused_between_where_equals_filter_over_scan` (proptest, 48 cases): random
  many-version histories with renames, null `city`, deletes and two labels,
  random windows and predicates; same comparison.
- Provenance predicates are not fused
  (`between_provenance_where_is_not_fused`). Namespace scope, `LIMIT`,
  `ORDER BY` and projection sit above the fused iterator, unchanged.

## Reproduce

```text
cargo build --profile bench --example ledger_between_range_workload
LEDGER_MODE=verify LEDGER_NODES=1000 target/release/examples/ledger_between_range_workload
LEDGER_MODE=dump   LEDGER_NODES=3000 target/release/examples/ledger_between_range_workload
LEDGER_NODES=1000 LEDGER_QUERY_ITERS=50 valgrind --tool=callgrind \
    --toggle-collect='*run_queries*' --callgrind-out-file=/tmp/lb.cg \
    target/release/examples/ledger_between_range_workload
```
