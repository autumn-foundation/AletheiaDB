# Ledger: an equality conjunct in `WHERE` does not reach the property scan

Harness: `examples/ledger_conjunctive_filter_workload.rs`. Fixture: three
labels (`Person` 85%, `Company` 10%, `Doc` 5%); unique `email` and `name`;
`city` skewed over 20 values with 30% never set and every 13th node later
storing an explicit `null`; `status` over 5 values with `active` at 60%;
`verified` a bool; `age` an int, stored as a `Float` on every 41st node;
every 50th node has 60 versions, the rest 1 to 8; every 97th node deleted and
every 89th retracted; every 11th node in a second namespace (`agent_a`);
power-law `KNOWS` edges. Equality indexes on `(Person, email)` and
`(Person, city)`; `status` is not indexed.

Statements, through `AletheiaDB::execute_aql`:

| # | Statement |
|---|---|
| s0 | `MATCH (n:Person) WHERE n.city = '<c>' AND n.age > 40 RETURN n.name` |
| s1 | `MATCH (n:Person) WHERE n.email = 'u<p>@ex.org' AND n.verified = true RETURN n.name` |
| s2 | `MATCH (n:Person) WHERE n.age >= <a> AND n.status = 'pending' RETURN n.name` |
| s3 | `MATCH (n:Person) WHERE n.email = 'u<p>@ex.org' RETURN n.name` (control) |

`run` executes 50 iterations of the four statements inside `run_queries`.
`verify` checks each statement's node set against a Rust oracle (every live
`Person`, three-valued `AND`): 272 statements, 50,738 oracle rows, 0
mismatches at 5,000 nodes. `dump` hashes the full sorted rows of 24 workload
and edge-case statements at 40 probes, under three namespace scopes and
through Cypher.

## Baseline (trunk `23fbd32`)

### Plan (`LEDGER_MODE=explain`, 5,000 nodes)

```text
-- s0
Filter [And([Eq { key: "city", value: String("city10") }, Gt { key: "age", value: Int(40) }])]
  └─ NodeScan (rows: ~1000) [label=Person]
-- s1
Filter [And([Eq { key: "email", value: String("u3@ex.org") }, Eq { key: "verified", value: Bool(true) }])]
  └─ NodeScan (rows: ~1000) [label=Person]
-- s2
Filter [And([Gte { key: "age", value: Int(3) }, Eq { key: "status", value: String("pending") }])]
  └─ NodeScan (rows: ~1000) [label=Person]
-- s3
PropertyScan (rows: ~100) [label=Person, key=email]
```

`FilterScanFusion` fuses `Filter(Eq)` over a labeled `NodeScan` into a
`PropertyScan`, which probes the equality index (or, without one, scans the
label without cloning non-matching nodes). It matches only a bare `Eq`. The
converter folds `a AND b` into one `Filter(And([..]))`, so as soon as the
caller adds a second condition the plan falls back to cloning every node of
the label into a row and filtering it.

### Work counter: nodes the scan materializes (`PROFILE` actual rows)

| Nodes | s0 scan → kept | s1 scan → kept | s2 scan → kept | s3 scan → kept |
|---:|---:|---:|---:|---:|
| 1,000 | 831 → 10 | 831 → 0 | 831 → 190 | 1 → 1 |
| 5,000 | 4,157 → 51 | 4,157 → 0 | 4,157 → 955 | 1 → 1 |
| 20,000 | 16,636 → 218 | 16,636 → 0 | 16,636 → 3,816 | 1 → 1 |

### Profile (callgrind, `--toggle-collect='*run_queries*'`, `LEDGER_QUERY_ITERS=50`)

| Nodes | Ir in `run_queries` |
|---:|---:|
| 1,000 | 123,490,299 |
| 5,000 | 572,642,588 |
| 20,000 | 2,288,693,382 |

Per statement at 5,000 nodes (`LEDGER_ONLY=<n>`):

| Statement | Ir | Share | Ir per call |
|---|---:|---:|---:|
| s0 | 185,377,954 | 32.4% | 3.71M |
| s1 | 147,819,900 | 25.8% | 2.96M |
| s2 | 237,367,748 | 41.5% | 4.75M |
| s3 | 2,262,403 | 0.4% | 45K |

s1 and s3 return the same single node; s1 costs 65 times as much because it
adds `AND n.verified = true`.

Inclusive, whole workload at 5,000 nodes: `FilterIterator::next` 82.1%,
`FilterIterator::predicate_truth` 34.8%, `NodeScanIterator::next` 33.2%
(node clones), `memcpy` 8.7% self, `drop_glue::<QueryRow>` 2.9% self.

### Equivalence digests (`LEDGER_MODE=dump`)

| Nodes | Statements | Rows | Errors | Digest |
|---:|---:|---:|---:|---|
| 1,000 | 3,840 | 77,577 | 120 | `55bca91555912de7` |
| 5,000 | 3,840 | 404,665 | 120 | `fe4d5158e0965881` |

## Reproduce

```text
cargo build --profile bench --features cypher --example ledger_conjunctive_filter_workload
B=target/release/examples/ledger_conjunctive_filter_workload
LEDGER_MODE=verify $B
LEDGER_MODE=explain LEDGER_NODES=5000 $B
LEDGER_MODE=dump LEDGER_NODES=1000 $B
valgrind --tool=callgrind --toggle-collect='*run_queries*' $B
LEDGER_ONLY=1 valgrind --tool=callgrind --toggle-collect='*run_queries*' $B
```
