# Ledger: grouped aggregation rebuilds and re-hashes its keys on every row

Harness: `examples/ledger_aggregate_workload.rs` (`--features cypher`).
Fixture: the one `ledger_order_limit_workload` builds. Three labels (`Person`
85%, `Company` 10%, `Doc` 5%); unique `email` and `name`; `city` skewed over
20 values, 30% never set, every 13th node later an explicit `null`; `status`
over 5 values (`active` 60%); `age` an int over 80 values, a `Float` on every
41st node; every 50th node has 60 versions, the rest 1 to 8; every 97th node
deleted, every 89th retracted; every 11th in namespace `agent_a`; power-law
`KNOWS` edges. Equality indexes on `(Person, email)` and `(Person, city)`.

Statements, through `AletheiaDB::execute_cypher`, 20 iterations each inside
`run_queries`:

| # | Statement | Rows out (5k) |
|---|---|---:|
| q0 | `MATCH (n:Person) RETURN n.city AS city, count(*) AS people ORDER BY people DESC, city ASC LIMIT 5` | 5 |
| q1 | `MATCH (n:Person) RETURN n.status AS status, count(*) AS people, avg(n.age) AS age` | 5 |
| q2 | `MATCH (n:Person) WHERE n.age > <k> RETURN n.city AS city, n.status AS status, count(n) AS people` | ~100 |
| q3 | `MATCH (n:Person) RETURN count(DISTINCT n.city) AS cities` | 1 |
| q4 | `MATCH (n:Person) RETURN min(n.age) AS lo, max(n.age) AS hi, avg(n.age) AS age` | 1 |

One more statement, q5, is outside the mix (`LEDGER_ONLY=5`) and measured
separately: `MATCH (n:Person) RETURN n.email AS email, count(*) AS people`,
one group per row, the worst case for a change to how groups are found.

## Baseline (trunk `e10d177`)

### Plans (`LEDGER_MODE=explain`)

```text
q0  Limit (count=5, offset=0)
      └─ Sort (keys=[(Property("people"), true), (Property("city"), false)])
        └─ Aggregate
          └─ NodeScan [label=Person]
q1  Aggregate
      └─ NodeScan [label=Person]
q2  Aggregate
      └─ Filter [Gt { key: "age", value: Int(<k>) }]
        └─ NodeScan [label=Person]
q3, q4, q5  as q1
```

The scan is inherent: every `Person` counts. The plan is right; the cost is
inside `Aggregate`.

### Instructions (callgrind, `--toggle-collect='*run_queries*'`, 20 iterations)

| Nodes | q0-q4 | q0 | q1 | q2 | q3 | q4 | q5 (outside) |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 194,743,865 | 39,082,690 | 44,668,442 | 43,143,317 | 31,410,213 | 36,507,599 | 151,714,388 |
| 5,000 | 896,847,976 | 178,169,921 | 217,223,173 | 173,331,849 | 152,556,617 | 176,370,770 | 790,760,267 |
| 20,000 | 3,530,901,426 | 699,552,508 | 863,073,594 | 660,607,757 | 606,932,389 | 701,830,056 | 3,113,469,291 |

### Profile (5,000 nodes)

`AggregateIterator::next` against its input (the scan with its deadline
poll, and the filter for q2), inclusive, one run per statement:

| # | `AggregateIterator::next` | input | aggregation itself | share of the statement |
|---|---:|---:|---:|---:|
| q0 | 175,779,768 | 33,349,000 | 142,430,768 | 79.9% |
| q1 | 215,773,159 | 33,349,000 | 182,424,159 | 84.0% |
| q2 | 169,373,535 | 56,074,714 | 113,298,821 | 65.4% |
| q3 | 151,632,970 | 33,349,000 | 118,283,970 | 77.5% |
| q4 | 174,853,658 | 33,349,000 | 141,504,658 | 80.2% |

Together 697,942,376, **77.8%** of the workload. In the q0-q4 run:

| Cost inside `AggregateIterator` | Ir | Share | Calls |
|---|---:|---:|---:|
| `HashMap<Vec<GroupKeyValue>, _>` probes | 220,354,842 | 24.6% | 744,740 key hashes, 2 per row |
| `PropertyMap::get(&str)` | 207,415,311 | 23.1% | 658,674 |
| of which the interner's `DashMap` lookup | 170,547,105 | 19.0% | |
| the owned key: one `Vec` per row, one `String` per text value (`fmt`, `malloc`, `realloc`, `free`) | the rest | | |

Allocations (DHAT, 1,000 nodes, 20 iterations, whole run minus a run with
`LEDGER_QUERY_ITERS=0`): 135,300 blocks, 6,738,489 bytes.

### Mechanism

For each input row `AggregateIterator::drain`:

1. reads every group key and every aggregate argument by name.
   `PropertyMap::get(&str)` resolves the name through the global interner (a
   SipHash, a shard read lock and a probe) although the names are fixed for
   the whole query;
2. builds an owned key: a new `Vec`, and for a text value a new `String`
   copied through `Display`, although the property already holds an
   `Arc<str>`;
3. hashes that key two times (`contains_key`, then `get_mut`), then drops it.
   A query with 5 groups and 4,157 rows builds 4,157 keys and keeps 5.

### Equivalence reference

- `LEDGER_MODE=verify`: 0 mismatches against an independent Rust aggregation
  (1,000 nodes: 378 queries, 56,844 rows; 5,000 nodes: 366 queries, 257,835
  rows).
- `LEDGER_MODE=dump` (28 statements at 40 probes under 3 namespace scopes,
  rows in order), the same on two runs:

| Nodes | statements | rows | digest |
|---:|---:|---:|---|
| 1,000 | 3,360 | 117,104 | `1188d7781b178ef2` |
| 5,000 | 3,360 | 414,390 | `b895674280dab551` |

- `src/query/executor/iterators/aggregate_tests.rs`: a proptest compares
  `AggregateIterator` (0 to 2 group keys, all six functions, plain and
  `DISTINCT`) with a reference that keeps every row: same groups, discovery
  order, key values and aggregates. It passes on the baseline with
  `PROPTEST_CASES=5000`.

## Change

`AggregateIterator::drain` (`src/query/executor/iterators.rs`):

- one `Vec<GroupKeyValue>` holds the current row's key. The group map is
  probed one time with it as a slice (`Vec<T>: Borrow<[T]>`). Only a new
  group keeps the buffer;
- `GroupKeyValue::Str` holds the property's own `Arc<str>`, not a copy. This
  covers `DISTINCT` arguments too (q3), which use the same type;
- groups live in a `Vec` in discovery order and the map gives a position in
  it, so the second list of keys (`order`) and two `expect` calls are gone;
- the names are resolved once with `ResolvedKeys`, the table `FilterIterator`
  already uses. A name no write has interned yet falls back to the lookup by
  name on each row, as before.

What makes two rows share a group is unchanged. No index, no on-disk format,
no lock, no plan change.

## After

### Instructions (callgrind, same harness and fixture)

| Nodes | statement | before | after | delta |
|---:|---|---:|---:|---:|
| 1,000 | q0-q4 | 194,743,865 | 107,667,009 | -44.7% |
| 1,000 | q0 | 39,082,690 | 21,179,480 | -45.8% |
| 1,000 | q1 | 44,668,442 | 21,537,149 | -51.8% |
| 1,000 | q2 | 43,143,317 | 26,637,092 | -38.3% |
| 1,000 | q3 | 31,410,213 | 19,419,002 | -38.2% |
| 1,000 | q4 | 36,507,599 | 19,229,966 | -47.3% |
| 1,000 | q5 (outside) | 151,714,388 | 99,957,743 | -34.1% |
| 5,000 | q0-q4 | 896,847,976 | 477,287,611 | -46.8% |
| 5,000 | q0 | 178,169,921 | 91,225,716 | -48.8% |
| 5,000 | q1 | 217,223,173 | 101,259,476 | -53.4% |
| 5,000 | q2 | 173,331,849 | 103,000,004 | -40.6% |
| 5,000 | q3 | 152,556,617 | 92,799,682 | -39.2% |
| 5,000 | q4 | 176,370,770 | 89,937,715 | -49.0% |
| 5,000 | q5 (outside) | 790,760,267 | 530,819,212 | -32.9% |
| 20,000 | q0-q4 | 3,530,901,426 | 1,862,575,009 | -47.2% |
| 20,000 | q0 | 699,552,508 | 358,021,118 | -48.8% |
| 20,000 | q1 | 863,073,594 | 404,394,519 | -53.1% |
| 20,000 | q2 | 660,607,757 | 384,901,823 | -41.7% |
| 20,000 | q3 | 606,932,389 | 367,791,332 | -39.4% |
| 20,000 | q4 | 701,830,056 | 354,145,347 | -49.5% |
| 20,000 | q5 (outside) | 3,113,469,291 | 2,086,552,565 | -33.0% |

At 5,000 nodes aggregation itself falls from 697,942,376 to 283,278,899
(-59.4%; one run per statement). The input does not change
(`NodeScanIterator::next` is 25,324,040 for q0, q1, q3 and q4 before and
after). What is left is mostly the scan, the one SipHash of the key, and
moving and dropping each row.

### Calls and allocations

| Counter (q0-q4) | before | after | delta |
|---|---:|---:|---:|
| Interner name lookups, 5,000 nodes (callgrind calls) | 728,311 | 260 | -99.96% |
| `PropertyMap::get(&str)`, 5,000 nodes (callgrind calls) | 658,674 | 0 | -100% |
| Heap blocks, 1,000 nodes (DHAT, minus a run with 0 iterations) | 135,300 | 32,915 | -75.7% |
| Heap bytes, same runs | 6,738,489 | 5,180,393 | -23.1% |

Guard: `grouped_aggregation_allocates_no_key_per_row`
(`tests/traversal_path_alloc.rs`) counts the allocations of a grouped query
over 100 and 1,100 rows with the same 4 groups; the 1,000 extra rows may cost
fewer than 100 allocations.

### Equivalence

- `LEDGER_MODE=dump` digests are unchanged: 1,000 nodes `1188d7781b178ef2`
  (117,104 rows), 5,000 nodes `b895674280dab551` (414,390 rows). The
  statements cover null and absent group keys, `Int` and equal `Float` keys,
  one group per row, a repeated key, empty input with and without a group
  key, `DISTINCT` arguments, `collect`, `ORDER BY`/`SKIP`/`LIMIT` over groups,
  `AS OF` before and after the fixture, traversals, and deleted, retracted
  and namespaced nodes, under three namespace scopes.
- `LEDGER_MODE=verify`: 0 mismatches at 1,000 and 5,000 nodes.
- The proptest committed with the baseline passes unchanged.

## Reproduce

```text
cargo build --profile bench --features cypher --example ledger_aggregate_workload
B=target/release/examples/ledger_aggregate_workload
for n in 1000 5000 20000; do
  LEDGER_NODES=$n valgrind --tool=callgrind --toggle-collect='*run_queries*' \
      --callgrind-out-file=/tmp/l$n.cg $B
  for q in 0 1 2 3 4 5; do
    LEDGER_NODES=$n LEDGER_ONLY=$q valgrind --tool=callgrind \
        --toggle-collect='*run_queries*' --callgrind-out-file=/tmp/l${n}_$q.cg $B
  done
done
for i in 0 20; do LEDGER_NODES=1000 LEDGER_QUERY_ITERS=$i valgrind --tool=dhat $B; done
LEDGER_NODES=5000 LEDGER_MODE=dump $B
LEDGER_NODES=5000 LEDGER_MODE=verify $B
```
