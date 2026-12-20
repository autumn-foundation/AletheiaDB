# Ledger: AQL `RETURN COUNT(*)` returns every matched node

Harness: `examples/ledger_count_workload.rs`. Fixture: the one
`ledger_conjunctive_filter_workload` builds. Three labels (`Person` 85%,
`Company` 10%, `Doc` 5%); unique `email` and `name`; `city` skewed over 20
values, 30% never set, every 13th node later an explicit `null`; `status`
over 5 values (`active` 60%); `age` an int over 80 values, a `Float` on every
41st node; every 50th node has 60 versions, the rest 1 to 8; every 97th node
deleted, every 89th retracted; every 11th in namespace `agent_a`; power-law
`KNOWS` edges. Equality indexes on `(Person, email)` and `(Person, city)`.

Statements, through `AletheiaDB::execute_aql`, 20 iterations each inside
`run_queries`:

| # | Statement | Matched rows (5k) |
|---|---|---:|
| q0 | `MATCH (n:Person) RETURN COUNT(*)` | 4,157 |
| q1 | `MATCH (n:Person) WHERE n.city = '<c>' RETURN COUNT(*)` | ~100-700 |
| q2 | `MATCH (n:Person) WHERE n.status = '<s>' RETURN COUNT(*)` | ~950-2,250 |
| q3 | `MATCH (m:Person {email: '<e>'})-[:KNOWS]->(n) RETURN COUNT(*)` | 0-4 |

`docs/query-language-design.md` lowers `RETURN COUNT(*)` to `QueryOp::Count`
(one row, column `count`), and the parser builds a `COUNT` call for it. The
AQL converter (`src/query/converter.rs`, `convert_return`) drops every
function call in `RETURN`, so the plan has no `Count` and the caller gets
every matched node, whole.

`verify` checks every workload statement at 68 probes: the answer must be one
row whose `count` equals an independent Rust count over current state and
the row count of the same statement with `RETURN n`. `dump` hashes 27
workload and edge-case statements (`COUNT(n)`, `COUNT(n.prop)` over nulls and
absent keys, empty matches, `SKIP`/`LIMIT`/`DISTINCT`/`ORDER BY` after a
count, a variable-length traversal, `AS OF` before and after the fixture,
deleted, retracted and namespaced nodes) at 40 probes under three namespace
scopes, into a count digest and a row digest. For every statement ending in
`RETURN COUNT(*)` it also checks, under each scope, that the answer is one
row equal to the `RETURN n` row count.

Found on the way: AQL ignores a label on a traversal target.
`MATCH (m:Person {email: 'u166@ex.org'})-[:KNOWS]->(n:Person) RETURN n`
returns a `Company` neighbour too (4 rows where 3 are `Person`). The workload
statement leaves the target label out so the oracle holds.

## Baseline (trunk `29d8ade`)

Plans (`LEDGER_MODE=explain`), the same at every size. No `Count` operator:

```text
q0  NodeScan [label=Person]
q1  PropertyScan [label=Person, key=city]
q2  PropertyScan [label=Person, key=status]
q3  IndexedTraversal (depth=1, dir=Outgoing) [label=KNOWS]
      └─ PropertyScan [label=Person, key=email]
```

`verify` at 5,000 nodes: 272 statements, **272 mismatched**, 0 disagreements
between the oracle and the `RETURN n` row counts. Every answer is the
matched rows, never one `count` row.

`dump`: 3,360 statements, 0 errors, count checks 2,160, **count mismatches
2,160**. Row digests (statements without `COUNT`): 1k `6a24ec6091032299`,
5k `49b7a2af76400b2c`.

Instructions inside `run_queries` (callgrind `--toggle-collect='*run_queries*'`)
and rows the caller received, 20 iterations:

| Nodes | Statement | Ir | Rows returned |
|---:|---|---:|---:|
| 1k | all | 26,475,858 | 24,460 |
| 1k | q0 | 14,964,059 | 16,620 |
| 1k | q1 | 1,853,329 | 1,398 |
| 1k | q2 | 9,038,433 | 6,380 |
| 1k | q3 | 1,137,641 | 62 |
| 5k | all | 152,489,201 | 122,176 |
| 5k | q0 | 92,439,094 | 83,140 |
| 5k | q1 | 6,110,369 | 6,942 |
| 5k | q2 | 53,268,692 | 32,030 |
| 5k | q3 | 1,161,123 | 64 |
| 20k | all | 489,649,551 | 488,727 |
| 20k | q0 | 297,573,370 | 332,720 |
| 20k | q1 | 21,920,717 | 27,761 |
| 20k | q2 | 168,012,715 | 128,180 |
| 20k | q3 | 1,167,318 | 66 |

Profile at 5k (all statements), inclusive: `QueryResults::collect_all`
93.0%, of which growing the caller's `Vec<QueryRow>` (`grow_one` ->
`realloc` -> `memcpy`) is 20.7% and `memcpy` overall 36.7% self. The scans
(`NodeScanIterator` 16.6%, `PropertyScanIterator` 16.0%) produce one whole
node per matched row.

Allocations in the query phase (DHAT, 20 iterations minus a 0-iteration run
at 5k): 6,497 blocks, **126.9 MB** allocated.
