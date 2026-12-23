# Ledger: `ORDER BY` looks up its sort keys by name on every comparison

Harness: `examples/ledger_order_limit_workload.rs` with `LEDGER_SET=full`
(fixture in [order-limit.md](order-limit.md): `Person` 85%, `Company` 10%,
`Doc` 5%; 1 to 60 versions per node; power-law `KNOWS` edges; explicit nulls,
absent keys, `Int`/`Float` mixes, deletions, retractions and a second
namespace). Four statements with no `LIMIT`, through
`AletheiaDB::execute_aql`, 20 iterations each inside `run_queries`:

| # | Statement | Rows sorted (5k) |
|---|---|---:|
| f0 | `MATCH (n:Person) RETURN n ORDER BY n.age DESC, n.email ASC` | 4,157 |
| f1 | `MATCH (n:Person) WHERE n.status = '<s>' RETURN n.name, n.email ORDER BY n.email ASC` | ~950-2,500 |
| f2 | `MATCH (n:Person) WHERE n.age > <k> RETURN n ORDER BY n.status ASC, n.age DESC, n.name ASC` | up to 4,157 |
| f3 | `MATCH (n:Person)-[:KNOWS]->(f) WHERE n.city = '<c>' RETURN f ORDER BY f.age DESC, f.email ASC` | ~400-2,500 |

The top-N statements of the default set (`LEDGER_SET=limit`) are measured
too, because they use the same comparator.

## Baseline (trunk `5e764e3`)

`SortIterator` compares two rows by looking up each sort key on both of them:
`PropertyMap::get(&str)` hashes the key name (SipHash), takes a shard lock in
the global interner's `DashMap`, compares the string, then probes the map. A
sort of `n` rows does that `O(n log n)` times, for values that never change.
The comparisons also move whole `QueryRow`s through the merge sort's scratch
buffer.

### Plans (same plan at every size)

```text
Sort (keys=[(Property("age"), true), (Property("email"), false)]) | actual rows: 4157
  └─ NodeScan (rows: ~1000) [label=Person] | actual rows: 4157

Sort (keys=[(Property("email"), false)]) | actual rows: 955
  └─ PropertyScan (rows: ~100) [label=Person, key=status] | actual rows: 955

Sort (keys=[(Property("status"), false), (Property("age"), true), (Property("name"), false)]) | actual rows: 4037
  └─ Filter [Gt { key: "age", value: Int(3) }] | actual rows: 4037
    └─ NodeScan (rows: ~1000) [label=Person] | actual rows: 4157
```

`EXPLAIN` runs through Cypher, which does not explain the two-variable f3.

### Instructions (callgrind, `--toggle-collect='*run_queries*'`)

`LEDGER_SET=full`; percentages are of the run's total:

| Nodes | total | stable sort | sort-key lookups (`property_sort_value`) | lookup calls |
|---:|---:|---:|---:|---:|
| 1,000 | 530,595,038 | 445,235,346 (83.9%) | 331,518,320 (62.5%) | 954,128 |
| 5,000 | 3,458,906,358 | 2,961,145,542 (85.6%) | 2,205,901,326 (63.8%) | 6,352,312 |
| 20,000 | 16,215,599,404 | 14,615,405,795 (90.1%) | 10,948,655,742 (67.5%) | 31,531,618 |

Per statement at 5,000 nodes: f0 1,493,341,920; f1 531,601,740;
f2 929,095,011; f3 485,012,936.

`LEDGER_SET=limit`:

| Nodes | total | sort-key lookups | lookup calls |
|---:|---:|---:|---:|
| 1,000 | 176,774,484 | 43,352,624 (24.5%) | 124,690 |
| 5,000 | 758,907,012 | 144,370,736 (19.0%) | 415,698 |
| 20,000 | 2,904,106,763 | 494,175,742 (17.0%) | 1,421,640 |

### Equivalence baseline

- `LEDGER_MODE=verify` against a Rust filter and total-order sort, row by row
  in order: `full` 272 statements, 635,070 rows, 0 mismatches; `limit` 272
  statements, 3,045 rows, 0 mismatches.
- `LEDGER_MODE=dump` digests: `full` 1,000 nodes `a4cf0e7f216bf89f`, 5,000
  nodes `6a0db2d4a49a481d` (2,880 statements, 5,004,204 rows, 120 expected
  errors); `limit` 1,000 nodes `66b62cc183a0fbe8`, 5,000 nodes
  `26eb6145a42c652b`.
- `src/query/executor/iterators/sort_model_tests.rs`: a proptest of
  `SortIterator` against a model that shares no code with it, over every kind
  of sort key except provenance, node and edge rows, both edge modes, with
  and without a limit hint.
