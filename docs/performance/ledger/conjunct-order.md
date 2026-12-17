# Ledger: the property scan answers the first equality, not the indexed one

Harness: `examples/ledger_conjunctive_filter_workload.rs` with
`LEDGER_SET=order`. The fixture is the one described in
[conjunctive-filter.md](conjunctive-filter.md): `Person` 85% of nodes,
unique `email`, `city` skewed over 20 values, `status` over 5 values with
`active` at 60%, `verified` a bool, many versions per node, deletes,
retractions, a second namespace and power-law edges. Equality indexes on
`(Person, email)` and `(Person, city)`; `status` and `verified` are not
indexed.

The `order` set asks the same lookups as the `and` set of
`conjunctive-filter.md`, with the conjuncts in the order a caller happens
to write them: the indexed or more selective equality second.

| # | Statement |
|---|---|
| o0 | `MATCH (n:Person) WHERE n.status = 'pending' AND n.email = 'u<p>@ex.org' RETURN n.name` |
| o1 | `MATCH (n:Person) WHERE n.verified = true AND n.city = '<c>' RETURN n.name` |
| o2 | `MATCH (n:Person) WHERE n.city = '<c>' AND n.email = 'u<p>@ex.org' RETURN n.name` |
| o3 | `MATCH (n:Person) WHERE n.status = 'active' AND n.verified = true AND n.email = 'u<p>@ex.org' RETURN n.name` |

`run` executes 50 iterations of the four statements inside `run_queries`
through `AletheiaDB::execute_aql`. `verify` checks both sets against a Rust
oracle (every live `Person`, three-valued `AND`): 544 statements, 67,125
oracle rows, 0 mismatches at 5,000 nodes. `dump` hashes the full sorted
rows of 36 workload and edge-case statements at 40 probes, under three
namespace scopes and through Cypher.

## Baseline (trunk `b7a0df6`)

### Plan (`LEDGER_MODE=explain`, 5,000 nodes)

```text
-- o0
Filter [Eq { key: "email", value: String("u3@ex.org") }]
  └─ PropertyScan (rows: ~100) [label=Person, key=status]
-- o1
Filter [Eq { key: "city", value: String("city10") }]
  └─ PropertyScan (rows: ~100) [label=Person, key=verified]
-- o2
Filter [Eq { key: "email", value: String("u3@ex.org") }]
  └─ PropertyScan (rows: ~100) [label=Person, key=city]
-- o3
Filter [And([Eq { key: "verified", value: Bool(true) }, Eq { key: "email", value: String("u3@ex.org") }])]
  └─ PropertyScan (rows: ~100) [label=Person, key=status]
```

`FilterScanFusion` (#4051) fuses the *first* equality conjunct into the
`PropertyScan`. It is a logical rule: it sees `Statistics`, not the index
registry. When that first equality has no index, `find_nodes_by_property`
walks every node of the label comparing the value, and the filter above
throws away all but a handful. When both are indexed, it probes the larger
bucket.

### Work counter: nodes the scan returns (`PROFILE` actual rows, scan → kept)

| Nodes | o0 | o1 | o2 | o3 |
|---:|---:|---:|---:|---:|
| 1,000 | 190 → 0 | 551 → 14 | 23 → 1 | 448 → 0 |
| 5,000 | 955 → 0 | 2,771 → 71 | 109 → 1 | 2,248 → 0 |
| 20,000 | 3,816 → 0 | 11,090 → 299 | 445 → 1 | 9,002 → 0 |

For o0, o1 and o3 the scan also compares every `Person` (831 / 4,157 /
16,636 nodes) to find those rows, because the key is not indexed.

### Profile (callgrind, `--toggle-collect='*run_queries*'`, `LEDGER_QUERY_ITERS=50`)

| Nodes | Ir in `run_queries` (`order` set) |
|---:|---:|
| 1,000 | 81,144,340 |
| 5,000 | 352,450,434 |
| 20,000 | 1,357,659,006 |

Per statement at 5,000 nodes (`LEDGER_ONLY=<n>`):

| Statement | Ir | Share | Ir per call |
|---|---:|---:|---:|
| o0 | 67,809,704 | 19.2% | 1.36M |
| o1 | 144,599,195 | 41.0% | 2.89M |
| o2 | 12,665,691 | 3.6% | 253K |
| o3 | 126,819,836 | 36.0% | 2.54M |

The `and` set (control, first equality already the best) is 179,968,891 Ir
at 5,000 nodes.

Inclusive, `order` set at 5,000 nodes: `FilterIterator::next` 86.8%,
`PropertyScanIterator::next` 52.3%, `node_ids_by_label_property_scan`
36.2% (the unindexed label walk), `FilterIterator::predicate_truth` 22.9%,
`CurrentStorage::get_node` 11.4% (cloning nodes the filter then drops).
The target, the scan on the wrong conjunct and the filtering of its rows,
is about 87% of the workload.

### Equivalence digests (`LEDGER_MODE=dump`)

| Nodes | Statements | Rows | Errors | Digest |
|---:|---:|---:|---:|---|
| 1,000 | 5,760 | 99,728 | 120 | `f1da039ec9b9146d` |
| 5,000 | 5,760 | 519,007 | 120 | `183776a251ef3072` |

## After: physical planning re-picks the fused equality

`FilterScanFusion` is unchanged and still fuses the first equality. When
the planner turns `Filter(P)` over that `PropertyScan` into a physical plan,
it now asks current storage how many rows each equality conjunct of `P`
would return from an equality index
(`CurrentStorage::indexed_property_match_count`, the length of the index
bucket; `None` when no index answers it). If one returns fewer rows than
the fused scan, or the fused scan has no index, the scan answers that
conjunct and the old one takes its place in the filter
(`src/query/planner/index_choice.rs`). Ties keep the fused scan, then the
earliest conjunct. The current scan is only probed once some other
conjunct is indexed, so a `WHERE` with no second indexed equality costs no
extra lookup. No index was added and nothing on the write path changed.

### Plan (`LEDGER_MODE=explain`, 5,000 nodes)

```text
-- o0
Filter [Eq { key: "status", value: String("pending") }]
  └─ PropertyScan (rows: ~100) [label=Person, key=email]
-- o1
Filter [Eq { key: "verified", value: Bool(true) }]
  └─ PropertyScan (rows: ~100) [label=Person, key=city]
-- o2
Filter [Eq { key: "city", value: String("city10") }]
  └─ PropertyScan (rows: ~100) [label=Person, key=email]
-- o3
Filter [And([Eq { key: "verified", value: Bool(true) }, Eq { key: "status", value: String("active") }])]
  └─ PropertyScan (rows: ~100) [label=Person, key=email]
```

### Work counter: nodes the scan returns (`PROFILE` actual rows, before → after)

| Nodes | o0 | o1 | o2 | o3 |
|---:|---:|---:|---:|---:|
| 1,000 | 190 → 1 | 551 → 23 | 23 → 1 | 448 → 1 |
| 5,000 | 955 → 1 | 2,771 → 109 | 109 → 1 | 2,248 → 1 |
| 20,000 | 3,816 → 1 | 11,090 → 445 | 445 → 1 | 9,002 → 1 |

o0, o1 and o3 no longer walk the label at all: the scan is an index probe.

### Profile (callgrind, same harness and flags)

| Nodes | Before | After | Change |
|---:|---:|---:|---:|
| 1,000 | 81,144,340 | 22,426,018 | **-72.4%** |
| 5,000 | 352,450,434 | 57,298,637 | **-83.7%** |
| 20,000 | 1,357,659,006 | 186,303,974 | **-86.3%** |

| Statement (5,000 nodes) | Before | After | Change |
|---|---:|---:|---:|
| o0 `status = 'pending' AND email = e` | 67,809,704 | 3,376,259 | -95.0% |
| o1 `verified = true AND city = c` | 144,599,195 | 46,635,564 | -67.7% |
| o2 `city = c AND email = e` | 12,665,691 | 3,406,490 | -73.1% |
| o3 `status = 'active' AND verified = true AND email = e` | 126,819,836 | 4,313,394 | -96.6% |

Control, the `and` set at 5,000 nodes (three runs each): before
179,904,828 / 179,968,891 / 182,156,457, after 177,976,323 / 178,799,472 /
180,711,866. The runs overlap; callgrind spread on this harness is about 2%
(hash seeds), so the control shows no change.

### Equivalence

- `verify`: 544 statements, 67,125 oracle rows, 0 mismatches (unchanged).
- `dump` digests identical before and after: 1,000 nodes
  `f1da039ec9b9146d`, 5,000 nodes `183776a251ef3072` (5,760 statements each:
  36 statements × 40 probes × {unscoped, `agent_a`, all namespaces,
  Cypher}). Besides the cases listed in `conjunctive-filter.md`, they cover
  an indexed equality that matches nothing behind an unindexed one, `= null`
  on an indexed key, two equalities on one indexed key, a `Float` literal
  next to an indexed equality, three equalities, `NOT`, a label without an
  index (`Company`) and `ORDER BY` + `LIMIT` behind a re-picked scan.
- Differential proptest
  (`index_choice::tests::differential::reselected_scan_equals_the_unfused_filter`):
  random nodes with absent, null, `Int`, `Float`, string and bool values on
  three keys, deletes, an equality index on any subset of the keys, and two
  to four conjuncts (mostly equalities). The `AND` form must equal its De
  Morgan form, which is never fused. 5,000 cases clean locally, and the
  #4051 proptest likewise.
- The unit tests in `index_choice/tests.rs` pin the choice rules: smallest
  bucket wins, ties keep the scan then the earliest conjunct, pseudo-keys
  and non-equalities are never candidates, `OR` is left alone.

### Write cost

None: no index added, no write-path code changed. Planning adds one
index-bucket length lookup per indexed equality conjunct of a fused
`WHERE` (a `DashMap` read, no lock held by the planner).

## Reproduce

```text
cargo build --profile bench --features cypher --example ledger_conjunctive_filter_workload
B=target/release/examples/ledger_conjunctive_filter_workload
LEDGER_MODE=verify $B
LEDGER_MODE=explain LEDGER_NODES=5000 $B
LEDGER_MODE=dump LEDGER_NODES=1000 $B
LEDGER_SET=order valgrind --tool=callgrind --toggle-collect='*run_queries*' $B
LEDGER_SET=order LEDGER_ONLY=1 valgrind --tool=callgrind --toggle-collect='*run_queries*' $B
```
