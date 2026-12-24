# Ledger: a temporal join reads a shared participant's history once per row

Harness: `examples/ledger_temporal_join_workload.rs`. Fixture for N purchases:
N `Purchase` nodes with 1 to 4 versions, N/10 `Customer` (1 to 12 versions,
every 50th has 60), N/10 `Product` (1 to 6), N/200 `Supplier` (4 to 27).
`PLACED_BY` targets are drawn as `n * u^3`, `SUPPLIED_BY` as `n * u^2`, so a
few customers and suppliers have most of the edges. Valid times are explicit
(2023-2024). Some customers start after their first order, 1 in 17 has a
same-instant correction, 1 in 23 is retracted, 1 order edge in 19 is closed,
and some purchases and customers are in a second namespace.

Statements, through `AletheiaDB::execute_aql`, 5 rounds each inside
`run_queries`, each over a 91-day range that moves per round:

| # | Statement | Shared participant |
|---|---|---|
| q0 | `MATCH (o:Purchase)-[:PLACED_BY]->(c:Customer) ALIGN EVENTS DRIVER o ... RETURN o, c, o.total AS total, c.tier AS tier` | the customer |
| q1 | `MATCH (p:Product)-[:SUPPLIED_BY]->(s:Supplier) ALIGN OVERLAP ... RETURN p, s, p.price AS price, s.rating AS rating` | the supplier |
| q2 | `MATCH (c:Customer {email: '<e>'})<-[:PLACED_BY]-(o:Purchase) ALIGN EVENTS DRIVER o ...` | the customer |
| q3 | `MATCH (o:Purchase {ref: '<r>'})-[:PLACED_BY]->(c:Customer) ALIGN EVENTS DRIVER o ...` | none |

q0 and q1 are the two examples in `docs/guides/temporal-joins.md`. q3 is the
worst case for sharing: no entity repeats.

## Baseline (trunk `8154654`)

### Plans (`LEDGER_MODE=explain`), the same at every size

```text
q0  TemporalAlign
      └─ Filter [HasLabel("Customer")]
        └─ IndexedTraversal (depth=1, dir=Outgoing) [label=PLACED_BY]
          └─ NodeScan [label=Purchase]
q1  as q0, over SUPPLIED_BY and Product
q2  TemporalAlign
      └─ Filter [HasLabel("Purchase")]
        └─ IndexedTraversal (depth=1, dir=Incoming) [label=PLACED_BY]
          └─ PropertyScan [label=Customer, key=email]
q3  as q2, Outgoing, from Purchase.ref
```

The plan is right. The cost is inside `TemporalAlign`.

### Instructions (callgrind, `--toggle-collect='*run_queries*'`, 5 rounds)

| Purchases | all | q0 | q1 | q2 | q3 |
|---:|---:|---:|---:|---:|---:|
| 500 | 145,457,094 | 117,349,761 | 10,315,219 | 16,856,624 | 842,399 |
| 2,000 | 471,958,330 | 385,749,117 | 47,125,870 | 40,580,505 | 648,876 |
| 8,000 | 1,840,833,569 | 1,497,256,589 | 234,217,103 | 107,719,793 | 814,645 |

### Profile and storage calls (all statements, callgrind)

`TemporalJoinIterator::next` is 454,848,774 Ir inclusive at 2,000 purchases,
96.4% of the workload. The matched rows it pulls cost 34,038,844, so the join
itself is **89.2%**.

| Purchases | `get_node_history` calls | versions reconstructed |
|---:|---:|---:|
| 500 | 5,406 | 64,355 |
| 2,000 | 21,000 | 199,317 |
| 8,000 | 82,576 | 683,288 |

Allocations (DHAT, 2,000 purchases, 5 rounds minus a 0-round run): 479,551
blocks, 115,949,099 bytes.

### Mechanism

For every matched row, `TemporalJoinIterator::drain` reads the whole history
of every participant: it walks the version chain, reconstructs each version,
puts them in a map by `valid_from` and sorts them. The customer of 300 orders
is read 300 times, with the same result each time: the transaction-time
coordinate is fixed for the query, and one `historical` read guard is held for
the whole phase. This is an N+1 on history reads, O(matched rows) where the
data needs O(distinct participants), and it all happens under that guard.

### Equivalence reference

- `LEDGER_MODE=verify`: every workload answer equals an independent
  client-side loop over `get_node_history`, `get_node_at_time` and
  `get_edge_at_time`: 80 queries, 0 mismatches at each size (374,753 rows and
  day states at 2,000 purchases).
- `LEDGER_MODE=dump`: 15 statements at 12 probes under 3 namespace scopes
  (the shared node as driver, a transaction-time pin, `AS OF` binds with
  closed edges and retracted customers, parallel edges, no match). Digests,
  the same on two runs: 500 `95bbfe0322e10d62`, 2,000 `117f33ce790a6988`,
  8,000 `9dc1de6b75c6f565`.
- `src/query/executor/iterators/temporal_join_tests.rs`: a proptest checks
  that a batch of rows answers, in order, what each row answers alone, with
  repeated nodes, one node in both roles, backfills, retractions and deletes.

`temporal_join_reads_a_shared_participant_once`
(`tests/traversal_path_alloc.rs`) fails on this commit: 92 allocations per
additional order of a customer with 60 versions.
