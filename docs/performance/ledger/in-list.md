# Ledger: `IN` lists and `OR` chains read the whole label past a property index

Harness: `examples/ledger_conjunctive_filter_workload.rs` with
`LEDGER_SET=in`. The fixture is the one in
[conjunctive-filter.md](conjunctive-filter.md): 5,000 nodes by default, three
labels (`Person` 85%), `city` skewed over 20 values with 30% never set and some
stored `null`, 1 to 60 versions per node, power-law `KNOWS` edges, deletions,
retractions, and a second namespace. Equality indexes on `(Person, email)` and
`(Person, city)`; `status` has none.

The workload is a caller that holds a list of keys and asks for all of them at
once:

| # | Statement |
|---|---|
| s0 | `MATCH (n:Person) WHERE n.email IN [20 emails] RETURN n.name` |
| s1 | `MATCH (n:Person) WHERE n.status = 'active' AND n.city IN [3 uncommon cities] RETURN n.name` |
| s2 | `MATCH (n:Person) WHERE n.email = .. OR n.email = .. OR n.email = .. RETURN n.name` |
| s3 | `MATCH (n:Person) WHERE n.city IN [2 uncommon cities] RETURN n.name, n.age ORDER BY n.age DESC, n.name ASC LIMIT 10` |
| s4 | `MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.email IN [20 emails] RETURN a.name, b.name` (Cypher) |
| s5 | `MATCH (n:Person) WHERE n.city IN [all 20 cities] RETURN n.name` (outside the mix, `LEDGER_ONLY=5`) |

s0 to s3 and s5 go through `execute_aql`, s4 through `execute_cypher`. `run`
does 20 rounds of s0 to s4 inside `run_queries`.

## Baseline (trunk `423847c`)

The planner uses an index for `=`, for ranges and for `STARTS WITH`. For `IN`,
and for an `OR` of equalities, it does not look for one. So the scan loads each
node of the label and the filter compares each one with each value of the list.
The multi-variable Cypher matcher has the same gap for the first node of a
pattern.

```text
s0  Filter [In { key: "email", values: [..20..] }]                  | actual rows: 16
      └─ NodeScan (rows: ~1000) [label=Person]                      | actual rows: 4157
s1  Filter [In { key: "city", values: [..3..] }]                    | actual rows: 158
      └─ PropertyScan (rows: ~100) [label=Person, key=status]       | actual rows: 2248
s2  Filter [Or([Eq email, Eq email, Eq email])]                     | actual rows: 3
      └─ NodeScan (rows: ~1000) [label=Person]                      | actual rows: 4157
s3  Limit > Sort > Filter [In { key: "city", values: [..2..] }]     | actual rows: 172
      └─ NodeScan (rows: ~1000) [label=Person]                      | actual rows: 4157
s5  Filter [In { key: "city", values: [..20..] }]                   | actual rows: 3226
      └─ NodeScan (rows: ~1000) [label=Person]                      | actual rows: 4157
```

### Instructions

callgrind, `--toggle-collect='*run_queries*'`, 20 rounds, on one core
(`taskset -c 0`), so that no part of a query runs on a thread that callgrind
does not count.

| Nodes | s0 to s4 |
|---:|---:|
| 1,000 | 218,297,957 |
| 5,000 | 1,006,920,809 |
| 20,000 | 3,858,572,577 |

| 5,000 nodes | total | the scan and its filter |
|---|---:|---:|
| s0 | 138,540,773 | 97.6% |
| s1 | 61,963,762 | 85.1% |
| s2 | 99,453,434 | not split |
| s3 | 65,141,355 | 90.1% |
| s4 | 644,077,620 | 97.1% (`first_node_matches`) |
| s5 | 234,908,188 | not split |

For scale: 20 rounds of the four single-key lookups of `LEDGER_SET=and` on the
same fixture take 72,212,238. In a session that runs both sets, the batch
lookups are 93%.

### Equivalence baseline

- `LEDGER_MODE=verify`, 5,000 nodes: `queries=340 oracle_rows=232084
  mismatched_queries=0`. The oracle is a Rust filter over every live `Person`.
- `LEDGER_MODE=dump` hashes each row of 14,880 statements in row order, under
  three namespace scopes and through Cypher: 1,000 nodes `08769ee769258a66`
  (the same with `LEDGER_ORDERED=1`), 5,000 nodes `bf4a60f63b3320c7`. The cases
  include an empty list, `null` in a list, a repeated value, mixed types,
  `Int`/`Float` twins, `NOT IN`, stored nulls, `OR` over two properties,
  `LIMIT` without `ORDER BY`, and deleted, retracted and namespaced nodes.

## After: one index read for each value

The planner looks for a conjunct that is an `IN`, or an `OR` of equalities on one
property, with an index on that property. If its buckets hold fewer nodes than
the other choices (an indexed equality, a range, the label), it plans a
`PropertyValuesScan`. The scan reads the buckets, sorts the ids, and loads those
nodes. The whole `WHERE` stays in the filter above it. The Cypher matcher takes
the candidates for the first node of a pattern in the same way.

```text
s0  Filter > PropertyValuesScan [key=email, values=20]                 | actual rows: 16
s1  Filter > PropertyValuesScan [key=city, values=3]                   | actual rows: 261
s2  Filter > PropertyValuesScan [key=email, values=3]                  | actual rows: 3
s3  Limit > Sort > Filter > PropertyValuesScan [key=city, values=2]    | actual rows: 172
s5  Filter > PropertyValuesScan [key=city, values=20]                  | actual rows: 3226
```

### Instructions (same harness, fixture and command)

| Nodes | before | after | delta |
|---:|---:|---:|---:|
| 1,000 | 218,297,957 | 26,702,626 | -87.8% |
| 5,000 | 1,006,920,809 | 41,710,788 | -95.9% |
| 20,000 | 3,858,572,577 | 94,749,586 | -97.5% |

| 5,000 nodes | before | after | delta | rows the scan gives (`PROFILE`) |
|---|---:|---:|---:|---:|
| s0 | 138,540,773 | 4,852,167 | -96.5% | 4,157 → 16 |
| s1 | 61,963,762 | 14,115,824 | -77.2% | 2,248 → 261 |
| s2 | 99,453,434 | 1,856,746 | -98.1% | 4,157 → 3 |
| s3 | 65,141,355 | 8,979,295 | -86.2% | 4,157 → 172 |
| s4 | 644,077,620 | 13,124,198 | -98.0% | not counted |
| s5 (outside the mix) | 234,908,188 | 238,389,339 | +1.5% | 4,157 → 3,226 |

s5 keeps 78% of the label, so the index cannot help it. Two other runs gave
-2.5% and -2.6%: the index returns the ids in hash order, which is random, so the
cost of the sort varies.

### Where a list does not use the index

A values scan collects its nodes before the first row. Two shapes stop early
without it, so the planner compares them:

- `LIMIT k` without a sort reads the label until it has `k` rows. The planner
  keeps the label scan if `k * nodes / rows < rows`.
- `ORDER BY p LIMIT k` with an ordered index on `p` reads that index in order. The
  planner keeps it by the same rule, with the range of `p` in the `WHERE` as a
  bound.

### Reads while nodes move

A label scan sees a node that changes from `active` to `pending` during the scan
once. A read of the `active` bucket and then the `pending` bucket could miss it.
The index counts moves between buckets (`BucketMoves`). A read that saw one starts
again, and after 8 tries the query reads the label.
`a_node_that_moves_between_listed_values_is_never_missed` fails without the check.

### Write cost

No index is added. A write that changes an indexed value from one bucket to
another makes two more atomic additions. Instructions in
`CurrentIndexes::insert_node` over the whole build of the 1,000-node fixture:

| Indexes | before | after | delta |
|---|---:|---:|---:|
| `email`, `city` | 11,137,910 | 11,205,725 | +0.6% |
| and `age`, ordered, changed by each update | 25,823,618 | 25,908,567 | +0.3% |

Another run gave +0.1% and +0.8%, so the difference is close to the noise.

### Equivalence

- `verify`: 340 statements, 0 mismatches against the Rust oracle.
- `dump`: the digests are the same as in the baseline, 1,000 nodes
  `08769ee769258a66` and 5,000 nodes `bf4a60f63b3320c7`, with and without
  `LEDGER_ORDERED=1`. They hash the rows in order. The digest of the older sets at
  1,000 nodes is also unchanged (`8022a8ac98c2ec50`).
- `an_index_does_not_change_the_rows_of_a_value_list` (proptest): random
  histories, no index against each kind of index, in AQL and Cypher.
- `indexed_first_node_matches_the_scan` (proptest) now has lists too.
