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

## After: the sort keeps the rows the limit returns

`LimitIterator::new` now calls `limit_hint(offset + count)` on its input
(`ResultIterator::limit_hint`, a no-op by default). A nested limit forwards
`offset + min(count, hint)`, and the deadline-poll and profiling wrappers
forward the hint unchanged, so `SKIP 20 LIMIT 20` reaches the sort as 40.
`SortIterator` with a hint and no provenance key holds rows until it has more
than `keep`; it then turns them into a max-heap ordered by (sort keys, input
position) and compares each later row once with the largest kept row,
replacing it only if the new row orders before it. A tie orders after the
kept row, as in a stable sort, so the kept rows are exactly the stable
sort's first `keep`. If the input fits in `keep` rows, the same stable
`sort_by` runs as before. Every input row is still pulled, so input errors
and the deadline poll are unchanged. The plan text is unchanged: the change
is inside `Sort`.

### Instructions (same harness, same fixture)

| Nodes | before | after | delta |
|---:|---:|---:|---:|
| 1,000 | 434,727,261 | 178,302,412 | -59.0% |
| 5,000 | 2,602,784,929 | 761,260,563 | -70.8% |
| 20,000 | 11,987,344,662 | 2,904,849,397 | -75.8% |

| 5,000 nodes | before | after | delta |
|---|---:|---:|---:|
| q0 (4,157 rows, top 10) | 1,753,906,863 | 401,902,114 | -77.1% |
| q1 (~100 rows, top 10) | 121,148,675 | 38,490,327 | -68.2% |
| q2 (skip 20, top 20) | 469,388,563 | 138,316,769 | -70.5% |
| q3 (range, top 5) | 258,224,218 | 182,532,209 | -29.3% |

Work counters at 5,000 nodes (callgrind call counts): sort-key lookups
(`property_sort_value`) 3,945,662 -> 415,698 (-89.5%); `cmp_by_key`
inclusive 1,594.8M -> 166.9M Ir. Rows held by the sort: the whole input
(4,157 for q0) -> at most `keep + 1` (11), asserted by
`top_n_sort_holds_only_the_rows_the_limit_returns`. The gap between q3 and
the rest is the filter and `ProjectIterator`, which run before the sort on
every row (`ProjectIterator::next` is now 63% of the 5k run, #4084).

### Equivalence

- `verify`: 272 statements, 0 mismatches against the ordered oracle, before
  and after.
- `dump` digest identical before and after: `376025d48f1c551b` at 5,000
  nodes (4,160 statements, 623,828 rows), `1a0bedb61eee77aa` at 1,000.
- `top_n_matches_a_full_stable_sort` (proptest, 512 cases): `Limit(Sort)`
  and `Limit(Limit(Sort))` against the unhinted full sort, with `Int`,
  `Float`, string and absent keys, 1 to 2 keys in either direction, offsets
  0 to 39, counts 0 to 39 and unbounded. With the input-position tiebreak
  removed it fails, as do the tie and peak tests.
- Keys whose values mix types (#4075) have no total order; the full sort and
  the top-N sort may order them differently, and both are wrong today.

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
