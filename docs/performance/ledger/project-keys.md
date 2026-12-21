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

## After: each projected key is resolved once per iterator

`ProjectIterator::new` resolves each projected key to its interned id with
one `get_id` (`ProjectedKey`). Per row, it reads the value with
`PropertyMap::get_by_interned_key` and inserts it with
`PropertyMapBuilder::try_insert_known_key`, which takes the key's length
from the name the iterator holds instead of the interner. A key with no id
yet is looked up again on each later row until it has one, so a key that a
concurrent write interns mid-query is still projected. The size check that
fails on a too-deep value runs as before, so the same rows error. The plan
is unchanged.

### Instructions (same harness, same fixture)

| Nodes | before | after | delta | project own before | after | delta |
|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 178,075,359 | 131,901,559 | -25.9% | 76,840,522 | 29,879,002 | -61.1% |
| 5,000 | 762,917,352 | 528,017,970 | -30.8% | 380,285,926 | 146,786,844 | -61.4% |
| 20,000 | 2,914,672,107 | 1,974,836,955 | -32.2% | 1,536,398,571 | 587,308,675 | -61.8% |

| 5,000 nodes | before | after | delta |
|---|---:|---:|---:|
| q0 (3 keys, 4,157 rows) | 402,079,256 | 245,599,749 | -38.9% |
| q1 (3 keys, ~100 rows) | 38,591,616 | 25,420,274 | -34.1% |
| q2 (1 key) | 138,389,992 | 117,706,441 | -14.9% |
| q3 (2 keys, `WHERE n.age > k`) | 183,578,034 | 137,012,568 | -25.4% |

### Work counter: by-name interner lookups

Calls into the interner's `DashMap<Arc<str>, _>::get` (callgrind call
counts, whole `run_queries`):

| Nodes | before | after | delta |
|---:|---:|---:|---:|
| 1,000 | 293,852 | 138,765 | -52.8% |
| 5,000 | 1,263,436 | 485,535 | -61.6% |
| 20,000 | 4,818,519 | 1,701,847 | -64.7% |

In `ProjectIterator` they go from 2 per projected key per row (752,452 at
5,000 nodes) to one per key per query. Most of what is left is the sort:
`SortIterator::property_sort_value` reads each sort key by name
(`PropertyMap::get`, 415,698 calls, 24.7% of the 5k run after this change).

### Equivalence

- `verify`: 272 statements, 0 mismatches against the ordered oracle, before
  and after.
- `dump` digests unchanged: 1,000 nodes `1a0bedb61eee77aa`, 5,000 nodes
  `376025d48f1c551b` (4,160 statements: ties, absent keys, `Int`/`Float`
  keys, `DISTINCT`, aggregation, a traversal, `AS OF`, deleted, retracted
  and namespaced nodes, three namespace scopes, and Cypher).
- `project_tests.rs` passes unchanged against the new code, including the
  late-interned key and the too-deep value.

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
