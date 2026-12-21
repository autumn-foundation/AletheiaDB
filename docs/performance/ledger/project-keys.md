# Ledger: AQL `RETURN n.a, n.b` looks up every projected key by name, per row

Harness: `examples/ledger_order_limit_workload.rs` (fixture and statements in
[order-limit.md](order-limit.md): 5,000 nodes by default, `Person` 85%,
`Company` 10%, `Doc` 5%, 1 to 60 versions per node, power-law `KNOWS`
edges, deletions, retractions and a second namespace). Four
`RETURN <props> ORDER BY ... LIMIT` statements through
`AletheiaDB::execute_aql`, 20 iterations each inside `run_queries`.

The converter lowers `RETURN n.name, n.age, n.email` to `PhysicalOp::Project`
under the sort (#4084), so `ProjectIterator` rebuilds every scanned row
before the sort keeps the top k. `EXPLAIN` does not print the `Project`
operator; the plans are in [order-limit.md](order-limit.md) and are the same
before and after this change.

## Baseline (trunk `56c4939`)

For each row and each projected key, `ProjectIterator::next` calls
`PropertyMap::get(&str)` (the global interner's `DashMap<Arc<str>, _>`:
SipHash of the key, a shard read lock, a probe) and then
`PropertyMapBuilder::try_insert(&str, _)`, which interns the same key again
through the same `DashMap`. Two by-name interner lookups per projected key
per row, for keys that do not change during the query.

### Instructions (callgrind, `--toggle-collect='*run_queries*'`)

`project own` = `ProjectIterator::next` inclusive minus its input iterators
(scan, filter). `get` / `try_insert` = the two by-name calls it makes, with
call counts.

| Nodes | total | project own | `get` | `try_insert` |
|---:|---:|---:|---:|---:|
| 1,000 | 178,075,359 | 76,840,522 (43.2%) | 23,406,007 (75,144x) | 41,429,252 (75,144x) |
| 5,000 | 762,917,352 | 380,285,926 (49.8%) | 117,537,302 (376,226x) | 207,517,713 (376,226x) |
| 20,000 | 2,914,672,107 | 1,536,398,571 (52.7%) | 471,326,715 (1,506,347x) | 831,223,125 (1,506,347x) |

Per statement at 5,000 nodes (`LEDGER_ONLY`):

| | total | project own |
|---|---:|---:|
| q0 `RETURN n.name, n.age, n.email` (4,157 rows) | 402,079,256 | 244,652,610 (60.8%) |
| q1 same, `WHERE n.city = ...` (~100 rows) | 38,591,616 | 20,485,188 (53.1%) |
| q2 `RETURN n.email` (~950-2,500 rows) | 138,389,992 | 41,254,258 (29.8%) |
| q3 `RETURN n.name, n.age`, `WHERE n.age > k` | 183,578,034 | 77,582,731 (42.3%) |

At 5,000 nodes each projected key costs ~312 Ir in `get` and ~552 Ir in
`try_insert`; by-name interner lookups per projected key: 2.

### Equivalence baseline

- `LEDGER_MODE=verify`: `queries=272 oracle_rows=3045 mismatched_queries=0`.
- `LEDGER_MODE=dump`: 1,000 nodes `1a0bedb61eee77aa`, 5,000 nodes
  `376025d48f1c551b` (4,160 statements, 120 expected errors).
- Guard: `src/query/executor/iterators/project_tests.rs`, a differential
  proptest of `ProjectIterator` against the builder reference (same
  entries, same `cached_size`, `cached_size` equal to a from-scratch
  count), with keys interned before the iterator is built, keys interned
  only after, keys never interned, duplicate and empty projections,
  non-node rows, input errors and a value too deep to size.

### Reproduce

```text
cargo build --profile bench --features cypher --example ledger_order_limit_workload
E=target/release/examples/ledger_order_limit_workload
for n in 1000 5000 20000; do
  LEDGER_NODES=$n valgrind --tool=callgrind --toggle-collect='*run_queries*' \
    --callgrind-out-file=/tmp/cg_$n.out $E
done
LEDGER_MODE=verify $E
LEDGER_NODES=1000 LEDGER_MODE=dump $E; LEDGER_MODE=dump $E
```
