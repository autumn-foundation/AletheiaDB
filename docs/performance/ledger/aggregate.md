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
