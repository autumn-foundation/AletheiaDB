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
