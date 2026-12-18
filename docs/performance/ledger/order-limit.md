# Ledger: `ORDER BY ... LIMIT k` sorts every row to return k

Harness: `examples/ledger_order_limit_workload.rs` (`--features cypher` for
`explain` and the Cypher half of `dump`). Fixture: the one
`ledger_conjunctive_filter_workload` builds. Three labels (`Person` 85%,
`Company` 10%, `Doc` 5%); unique `email` and `name`; `city` skewed over 20
values, 30% never set, every 13th node later an explicit `null`; `status`
over 5 values (`active` 60%); `age` an int over 80 values, a `Float` on every
41st node; every 50th node has 60 versions, the rest 1 to 8; every 97th node
deleted, every 89th retracted; every 11th in namespace `agent_a`; power-law
`KNOWS` edges. Equality indexes on `(Person, email)` and `(Person, city)`.

Statements, through `AletheiaDB::execute_aql`, 20 iterations each inside
`run_queries`:

| # | Statement | Rows sorted (5k) | Rows returned |
|---|---|---:|---:|
| q0 | `MATCH (n:Person) RETURN n.name, n.age, n.email ORDER BY n.age DESC, n.email ASC LIMIT 10` | 4,157 | 10 |
| q1 | `MATCH (n:Person) WHERE n.city = '<c>' RETURN n.name, n.age, n.email ORDER BY n.age DESC, n.email ASC LIMIT 10` | ~100 | 10 |
| q2 | `MATCH (n:Person) WHERE n.status = '<s>' RETURN n.email ORDER BY n.email ASC SKIP 20 LIMIT 20` | ~950-2,500 | 20 |
| q3 | `MATCH (n:Person) WHERE n.age > <k> RETURN n.name, n.age ORDER BY n.name ASC LIMIT 5` | up to 4,157 | 5 |

Each statement's last sort key is unique, so `verify` checks the rows *and
their order* against a Rust oracle (filter, total-order sort, skip, take):
272 statements, 3,045 oracle rows, 0 mismatches at 5,000 nodes. `dump`
hashes the ordered rows of 26 workload and edge-case statements (ties with
no tiebreaker, absent keys in both directions, `Int`/`Float` keys, several
keys, `LIMIT 0`, `SKIP` past the end, `SKIP` without `LIMIT`, `LIMIT` above
the row count, `DISTINCT`, aggregation, a traversal, deleted, retracted and
namespaced nodes) at 40 probes under three namespace scopes, plus Cypher.

Found on the way: AQL ignores an `ORDER BY` key that `RETURN` does not
project (#4084): `RETURN n.name, n.age ORDER BY n.age DESC, n.email ASC`
leaves `email` out and returns the wrong rows on 136 of 272 probes. The
workload statements return their sort keys so the oracle holds.

## Baseline (trunk `5a8d7fb`)

The plan is `Limit(Sort(scan))` (`PROFILE`, same plan at every size):

```text
Limit (count=10, offset=0) | actual rows: 10
  └─ Sort (keys=[(Property("age"), true), (Property("email"), false)]) | actual rows: 10
    └─ NodeScan (rows: ~1000) [label=Person] | actual rows: 4157

Limit (count=20, offset=0) | actual rows: 20
  └─ Limit (count=18446744073709551615, offset=20) | actual rows: 20
    └─ Sort (keys=[(Property("email"), false)]) | actual rows: 40
      └─ PropertyScan (rows: ~100) [label=Person, key=status] | actual rows: 955
```

`SortIterator::drain` collects every input row and runs a full stable
`sort_by`; the limit then reads 10 of them. Each comparison resolves each
sort key by name on both rows (`PropertyMap::get(&str)`: SipHash of the key,
the global interner's `DashMap`, then the map probe).

### Instructions (callgrind, `--toggle-collect='*run_queries*'`, 20 iterations)

| Nodes | total |
|---:|---:|
| 1,000 | 434,727,261 |
| 5,000 | 2,602,784,929 |
| 20,000 | 11,987,344,662 |

Per statement at 5,000 nodes (`LEDGER_ONLY`):

| q0 | q1 | q2 | q3 |
|---:|---:|---:|---:|
| 1,753,906,863 | 121,148,675 | 469,388,563 | 258,224,218 |

Profile at 5,000 nodes (inclusive): `SortIterator::next` 96.1% (it drains
the whole input); the stable sort (`driftsort_main`) 72.6%;
`SortIterator::cmp_by_key` 61.3%; `property_sort_value` 53.3% for 3,945,662
calls; `PropertyMap::get` 52.7%, of which the interner's `DashMap::get`
46.5% and SipHash 12.8%; `memcpy` 12.3% self (moving 4,000-row
`QueryRow` vectors through the sort's merges). `ProjectIterator::next` is
20.2% inclusive: it rebuilds every scanned row before the sort (#4084).

## Reproduce

```bash
cargo build --profile bench --features cypher --example ledger_order_limit_workload
B=target/release/examples/ledger_order_limit_workload
LEDGER_MODE=verify $B
LEDGER_MODE=dump $B            # also LEDGER_NODES=1000
LEDGER_MODE=explain $B
valgrind --tool=callgrind --toggle-collect='*run_queries*' \
    --callgrind-out-file=/tmp/ledger.cg $B          # LEDGER_NODES, LEDGER_ONLY=0..3
```
