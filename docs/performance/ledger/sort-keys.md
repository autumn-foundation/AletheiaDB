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

## After: each row's sort keys are read once

`SortIterator` reads every row's sort values in one pass before the sort. The
values stay borrowed from the rows, and the stable sort orders row positions
(`usize`) by those values, so a comparison does no lookup and moves no
`QueryRow`. Rows are then returned in position order. The provenance keys
(Issue #3354), which already did this in a separate path, now use the same
one, and still resolve each row's bundle once.

A top-N sort (`ORDER BY ... LIMIT`) keeps the values of its held rows next to
them, and reads a new row's keys once, stopping at the first that decides.
The plans are unchanged: the change is inside `Sort`.

### Instructions (same harness, same fixture)

`LEDGER_SET=full`:

| Nodes | before | after | delta | stable sort before | after |
|---:|---:|---:|---:|---:|---:|
| 1,000 | 530,595,038 | 170,467,681 | -67.9% | 445,235,346 | 54,531,184 |
| 5,000 | 3,458,906,358 | 998,385,737 | -71.1% | 2,961,145,542 | 358,809,493 |
| 20,000 | 16,215,599,404 | 3,996,362,015 | -75.4% | 14,615,405,795 | 1,760,064,563 |

| 5,000 nodes | before | after | delta |
|---|---:|---:|---:|
| f0 (every person, 2 keys) | 1,493,341,920 | 366,797,771 | -75.4% |
| f1 (`status`, 1 key) | 531,601,740 | 238,241,432 | -55.2% |
| f2 (range, 3 keys) | 929,095,011 | 250,027,456 | -73.1% |
| f3 (one hop, 2 keys) | 485,012,936 | 131,713,666 | -72.8% |

`LEDGER_SET=limit` (below the 20% floor on its own; it gains because it
shares the comparator):

| Nodes | before | after | delta |
|---:|---:|---:|---:|
| 1,000 | 176,774,484 | 146,210,522 | -17.3% |
| 5,000 | 758,907,012 | 668,924,683 | -11.9% |
| 20,000 | 2,904,106,763 | 2,613,650,509 | -10.0% |

### Work counter: property lookups by name

`PropertyMap::get(&str)` calls in the whole run (callgrind call counts; the
rest of the calls are the `RETURN` projection):

| Nodes | `full` before | after | delta | `limit` before | after | delta |
|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 966,888 | 84,323 | -91.3% | 199,834 | 112,952 | -43.5% |
| 5,000 | 6,416,372 | 424,395 | -93.4% | 791,924 | 546,920 | -30.9% |
| 20,000 | 31,787,978 | 1,704,386 | -94.6% | 2,927,987 | 2,169,194 | -25.9% |

A full sort goes from `O(n log n)` lookups to one per row and key. Tests pin
it: `a_full_sort_reads_each_key_once_per_row` and
`a_top_n_sort_reads_each_dropped_row_once`.

Allocations (DHAT, whole `full` run with setup, 1,000 nodes): 118,328,906 ->
111,562,310 bytes, 270,762 -> 273,887 blocks (setup alone varies by about
4,000 blocks between runs); peak 19.67 -> 19.83 MB.

What is left at 5,000 nodes: one lookup by name per row and key
(`PropertyMap::get`, 13% of `full`, shared with the projection). Resolving the
key's name to its interned id once per sort would remove it.

### Equivalence

- `verify`: `full` 272 statements and 635,070 rows, `limit` 272 statements
  and 3,045 rows, 0 mismatches against the ordered oracle, before and after.
- `dump` digests unchanged for both sets at 1,000 and 5,000 nodes: ties with
  no tiebreaker, absent keys, `Int`/`Float` keys, three-key sorts, edge fields,
  a provenance key, `DISTINCT`, aggregation, `SKIP`, empty inputs, deleted,
  retracted and namespaced nodes, three namespace scopes, and Cypher.
- `sort_model_tests.rs` and `sort_limit_tests.rs` pass with their existing
  cases unchanged.
- Sort keys whose values mix types (#4075) have no total order. Their order is
  wrong before and after, and can differ between the two.

## Reproduce

```bash
cargo build --profile bench --features cypher --example ledger_order_limit_workload
E=target/release/examples/ledger_order_limit_workload
export LEDGER_SET=full                 # or limit
LEDGER_MODE=verify $E
LEDGER_MODE=dump $E                    # also LEDGER_NODES=1000
LEDGER_MODE=explain $E
valgrind --tool=callgrind --toggle-collect='*run_queries*' \
    --callgrind-out-file=/tmp/ledger.cg $E     # LEDGER_NODES, LEDGER_ONLY=0..3
```
