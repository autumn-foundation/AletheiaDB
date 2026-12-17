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

## After: fuse the first equality conjunct

`FilterScanFusion` now also matches `Filter(And([..]))` over a labeled
`NodeScan`. The first conjunct that is an `Eq` on a real property (not a `_`
pseudo-key) becomes the `PropertyScan`; the other conjuncts, in their
original order, stay in a `Filter` above it. Plans that pin a time are still
left alone. No index was added and nothing on the write path changed.

### Plan (`LEDGER_MODE=explain`, 5,000 nodes)

```text
-- s0
Filter [Gt { key: "age", value: Int(40) }]
  └─ PropertyScan (rows: ~100) [label=Person, key=city]
-- s1
Filter [Eq { key: "verified", value: Bool(true) }]
  └─ PropertyScan (rows: ~100) [label=Person, key=email]
-- s2
Filter [Gte { key: "age", value: Int(3) }]
  └─ PropertyScan (rows: ~100) [label=Person, key=status]
-- s3
PropertyScan (rows: ~100) [label=Person, key=email]
```

### Work counter: nodes the scan materializes (`PROFILE` actual rows)

| Nodes | s0 scan → kept | s1 scan → kept | s2 scan → kept | s3 scan → kept |
|---:|---:|---:|---:|---:|
| 1,000 | 23 → 10 (was 831) | 1 → 0 (was 831) | 190 → 190 (was 831) | 1 → 1 |
| 5,000 | 109 → 51 (was 4,157) | 1 → 0 (was 4,157) | 955 → 955 (was 4,157) | 1 → 1 |
| 20,000 | 445 → 218 (was 16,636) | 1 → 0 (was 16,636) | 3,816 → 3,816 (was 16,636) | 1 → 1 |

s2's `status` has no index, so its `PropertyScan` still walks the label, but
it reads the property in place and clones only the 23% of nodes that match.

### Profile (callgrind, same flags)

| Nodes | Before | After | Change |
|---:|---:|---:|---:|
| 1,000 | 123,490,299 | 44,534,283 | -63.9% |
| 5,000 | 572,642,588 | 181,399,847 | -68.3% |
| 20,000 | 2,288,693,382 | 681,565,347 | -70.2% |

| Statement (5,000 nodes) | Before | After | Change |
|---|---:|---:|---:|
| s0 `city = c AND age > 40` | 185,377,954 | 36,587,939 | -80.3% |
| s1 `email = e AND verified = true` | 147,819,900 | 3,144,466 | -97.9% |
| s2 `age >= a AND status = 'pending'` | 237,367,748 | 136,743,907 | -42.4% |
| s3 `email = e` (control) | 2,262,403 | 2,262,517 | 0.0% |

### Equivalence

(The harness later gained the `order` set and more edge cases, which change
`verify` and `dump` totals; current digests are in
[conjunct-order.md](conjunct-order.md).)

- `verify`: 272 statements, 50,738 oracle rows, 0 mismatches (unchanged).
- `dump` digests identical before and after: 1,000 nodes
  `55bca91555912de7`, 5,000 nodes `fe4d5158e0965881` (3,840 statements each:
  24 statements × 40 probes × {unscoped, `agent_a`, all namespaces, Cypher}).
  The statements cover a stored `null`, `= null`, `IS NULL` / `IS NOT NULL`,
  a missing key, `Float` and `Int`/`Float` equality, two equalities on one
  key, an equality that matches nothing, `NOT`, `OR`, an unknown label,
  deleted and retracted nodes, and `ORDER BY` with a tiebreaker plus `LIMIT`
  (compared in order). The 120 errors are the same statements before and
  after.
- Differential proptest
  (`filter_scan_fusion::tests::differential::fused_and_equals_unfused_filter`):
  random nodes with absent, null, `Int`, `Float`, string and bool values on
  three keys, deletes, an equality index on or off, and one or two extra
  conjuncts. `WHERE a AND b` (fused) must equal `WHERE NOT (NOT (a) OR NOT
  (b))` (never fused; the same predicate under Kleene logic). 4,000 cases
  clean locally.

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
