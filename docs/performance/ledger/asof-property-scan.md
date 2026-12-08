# Ledger: AQL `AS OF` with a property-equality `WHERE`

Harness: `examples/ledger_asof_property_workload.rs`.

Query shape, through `AletheiaDB::execute_aql`:

```text
AS OF '<t>' MATCH (n:Person) WHERE n.name = '<v>' RETURN n.age
AS OF '<t>' MATCH (n:Person) WHERE n.age = <k> RETURN n.name
```

Fixture (`LEDGER_NODES=3000`): 2,700 `Person` and 300 `Company` nodes;
every 50th node has 60 versions, the rest 1 to 8 (about 17,000 versions in
all); every 25th node is renamed on day 5; 30% never have a `city`; every
97th node is deleted on day 6; about 11,700 power-law `KNOWS` edges.

## Baseline (trunk `5077968`)

### Plan

```text
-- EXPLAIN FOR VALID_TIME AS OF '1578182400000000' MATCH (n:Person) WHERE n.name = 'N25' RETURN n.age
Physical Plan (cost: cpu=50.0µs, io=0.0, mem=7.8KB)
PropertyScan (rows: ~100) [label=Person, key=name]

-- PROFILE (same statement)
PropertyScan (rows: ~100) [label=Person, key=name] | actual rows: 0

-- EXPLAIN FOR VALID_TIME AS OF '1578182400000000' MATCH (n:Person) WHERE n.age = 25 RETURN n.name
PropertyScan (rows: ~100) [label=Person, key=age]

-- PROFILE (same statement)
PropertyScan (rows: ~100) [label=Person, key=age] | actual rows: 0
```

The plan has no temporal operator. `FilterScanFusion` turns
`Filter(n.k = v)` over the label scan into a `PropertyScan`, which reads
current storage, and the `AS OF` clause is dropped. N25 was renamed to R25 on
day 5, so on day 4 the correct answer is one row and the plan returns none.

### Result equivalence (`LEDGER_MODE=verify`)

Every AQL `AS OF` result set, sorted by node id, against
`AletheiaDB::find_nodes_by_property_at` at valid-time days 0, 1, 2, 4, 5,
6, 30 and 61 (day 5 is checked twice: after the rename and before the
deletion) with 124 probes:

```text
verify: queries=3348 oracle_rows=35811 mismatched_queries=1734 nodes=3000
```

1,734 of 3,348 queries (51.8%) return the wrong row set. Examples:

```text
AS OF day 0  WHERE n.name = 'N25'  aql=[]    oracle=[25]
AS OF day 0  WHERE n.name = 'R25'  aql=[25]  oracle=[]   (name did not exist until day 5)
AS OF day 0  WHERE n.age = 25      aql=[]    oracle=[25, 105, 185, ...] (37 nodes)
```

### Instructions (callgrind, `--toggle-collect='*run_queries*'`)

`LEDGER_QUERY_ITERS=50` (150 statements):

| Revision | Ir in `run_queries` | Ir per statement | Wrong result sets |
|----------|--------------------:|-----------------:|------------------:|
| trunk `5077968` | 90,281,909 | 601,879 | 1,734 / 3,348 |

## Reproduce

```text
cargo build --profile bench --features cypher --example ledger_asof_property_workload
LEDGER_MODE=verify  target/release/examples/ledger_asof_property_workload
LEDGER_MODE=explain target/release/examples/ledger_asof_property_workload
LEDGER_QUERY_ITERS=50 valgrind --tool=callgrind --toggle-collect='*run_queries*' \
    --callgrind-out-file=/tmp/ledger.cg target/release/examples/ledger_asof_property_workload
```
