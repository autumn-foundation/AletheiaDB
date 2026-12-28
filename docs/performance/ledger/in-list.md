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
