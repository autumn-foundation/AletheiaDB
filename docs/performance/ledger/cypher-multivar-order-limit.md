# Ledger: a multi-variable Cypher `ORDER BY ... LIMIT` sorts every row

Harness: `examples/ledger_cypher_multivar_workload.rs` (`--features cypher`),
the fixture described in
[cypher-multivar-anchor.md](cypher-multivar-anchor.md): three labels, unique
`email` and `name`, skewed `city` with nulls, `age` an int (a float on every
41st node), 1 to 60 versions per node, deletions, retractions, a second
namespace, power-law `KNOWS` edges (hubs at low ids, about 4 out-edges per
node) and self-loops. Equality indexes on `(Person, email)` and
`(Person, city)`.

The statements with `ORDER BY ... LIMIT` (the others return 1 to 5 rows and
do not sort):

| # | Statement |
|---|---|
| q2 | `MATCH (a:Person)-[:KNOWS]->(b) WHERE a.city = '<c>' AND b.age > 40 RETURN a.name, b.name ORDER BY a.name, b.name LIMIT 20` |
| q4 | `MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.age = <k> RETURN a.name, b.name ORDER BY a.name, b.name LIMIT 10` |
| q5 | `MATCH (a:Person)-[:KNOWS]->(b)-[:KNOWS]->(c) WHERE a.city = '<c>' AND c.age > 40 RETURN a.name, c.name ORDER BY a.name, c.name LIMIT 20` |

Rows into the sort per statement (the `eval_value` calls inside
`order_rows`, divided by 2 keys and 20 iterations):

| Nodes | q2 | q4 | q5 |
|---:|---:|---:|---:|
| 1,000 | 99 | 30 | 353 |
| 5,000 | 522 | 151 | 1,970 |
| 20,000 | 2,246 | 627 | 8,592 |

## Mechanism

These statements go to the multi-variable evaluator
(`src/cypher/multi_pattern.rs`), not to the planner, so they do not get the
top-N `SortIterator` that AQL got in
[order-limit.md](order-limit.md). `MultiEval::order_rows` computes every
row's sort key, then runs a full stable sort (`slice::sort_by`) over all of
them, and only after that does the caller take `SKIP`/`LIMIT`. q5 sorts
about 2,000 rows at 5,000 nodes to return 20: about `n log2 n` = 22,000
comparisons where a bounded selection needs about `n`.

There is no `explain()` for this path: the multi-variable evaluator does not
build a `PhysicalPlan`. The plan shape is "match every binding, sort every
binding, slice".

## Baseline (trunk `acb2cda`)

### Instructions (callgrind, `--toggle-collect='*run_queries*'`, 20 iterations)

| Nodes | total | q2 | q4 | q5 |
|---:|---:|---:|---:|---:|
| 1,000 | 125,950,916 | 22,663,865 | 16,840,756 | 82,374,794 |
| 5,000 | 645,356,369 | 108,585,737 | 85,169,887 | 449,416,209 |
| 20,000 | 2,743,305,203 | 459,814,598 | 321,759,499 | 1,944,124,215 |

q5 is 65% to 71% of the workload, q2 17% to 18%.

`order_rows` (inclusive) and the stable sort inside it (`driftsort_main`):

| Nodes | statement | `order_rows` | share | sort | share |
|---:|---|---:|---:|---:|---:|
| 1,000 | all | 21,856,461 | 17.4% | 10,599,330 | 8.4% |
| 5,000 | all | 138,024,146 | 21.4% | 78,328,812 | 12.1% |
| 20,000 | all | 661,569,151 | 24.1% | 402,079,072 | 14.7% |
| 5,000 | q5 | 108,435,257 | 24.1% | 62,977,112 | 14.0% |
| 20,000 | q5 | 517,289,374 | 26.6% | 321,499,784 | 16.5% |
| 5,000 | q2 | 23,517,668 | 21.7% | 11,710,362 | 10.8% |

The rest of `order_rows` is the key evaluation (`eval_value` clones each
`name` string: 21.1M at 5,000 nodes for q5) and dropping the keys (9.3M).
The share of the sort grows with the data, as `n log n` does.

Profile of q5 at 5,000 nodes (inclusive): `match_env` 68%, `order_rows`
24.1%, `passes` (the pushed `c.age > 40`) 15.9%, `malloc`+`free` 25.6%.

### Result digests (`LEDGER_MODE=dump`, 1,485 statements)

| Nodes | rows | digest |
|---:|---:|---|
| 1,000 | 77,819 | `01c13aa214352301` |
| 5,000 | 414,817 | `957d31af80416218` |

`LEDGER_MODE=verify` at 5,000 nodes: 216 queries, 392 oracle rows, 0
mismatched.

### Guard

`order_by_limit_returns_a_slice_of_the_full_sort`
(`src/cypher/multi_pattern/tests.rs`) checks on random graphs (keys with 4
values and nulls, so most rows tie) that `ORDER BY ... SKIP s LIMIT n`
returns rows `s..s + n` of the same statement without `SKIP`/`LIMIT`, with
and without `DISTINCT`. It passes on the baseline (1,000 cases).

## Reproduce

```text
cargo build --profile bench --features cypher --example ledger_cypher_multivar_workload
B=target/release/examples/ledger_cypher_multivar_workload
for n in 1000 5000 20000; do
  LEDGER_NODES=$n valgrind --tool=callgrind --toggle-collect='*run_queries*' \
      --callgrind-out-file=/tmp/l$n.cg $B
  for q in 2 4 5; do
    LEDGER_NODES=$n LEDGER_ONLY=$q valgrind --tool=callgrind \
        --toggle-collect='*run_queries*' --callgrind-out-file=/tmp/l${n}_$q.cg $B
  done
done
LEDGER_NODES=5000 LEDGER_MODE=dump $B
LEDGER_MODE=verify $B
```
