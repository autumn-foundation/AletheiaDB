# Ledger: a `WINDOW` query searches every history once per window

Harness: `examples/ledger_window_workload.rs`. Fixture for N accounts: N
`Account` nodes with 1 to 12 versions, every 50th with 120, each update
writing one property of a seven-property map. Valid times are explicit
(2023-2024) and on midnight, so versions start exactly on window boundaries.
`mrr` is a string for 1 account in 9, `seats` is absent for 3 in 10. After a
transaction-time pin, 1 account in 17 gets a same-instant correction, 1 in 19 a
backfill and 1 in 23 is retracted. Every 13th is in a second namespace.

Statements, through `AletheiaDB::execute_aql`, 5 rounds each inside
`run_queries`, over a range that moves per round (q0: always two years):

| # | Statement | Windows |
|---|---|---:|
| q0 | `MATCH (a:Account) WINDOW 1 month ... RETURN COUNT(*), SUM(a.mrr), AVG(a.mrr)` | 24 |
| q1 | `MATCH (a:Account) WINDOW 1 week ... RETURN CHANGES(a.plan), CHANGES(*)` | 53 |
| q2 | `MATCH (a:Account {region: '<r>'}) WINDOW 1 day ... RETURN AVG(a.mrr), MAX(a.mrr), COUNT(a.mrr)` | 90 |
| q3 | `MATCH (a:Account {email: '<e>'}) WINDOW 1 day ... RETURN MIN(a.mrr), MAX(a.mrr), CHANGES(a.mrr)` | 365 |
| q4 | `MATCH (a:Account) WINDOW 1 year ... RETURN COUNT(*)` | 1 |

Monthly values and weekly changes are the two examples in
`docs/query-language-design.md`. q4 is the worst case, with one window to
fill. It is outside the mix ("all" is q0 to q3) and measured on its own.

## Baseline (trunk `7e46c30`)

### Plans (`LEDGER_MODE=explain`), the same at every size

```text
q0, q1, q4  TemporalWindowAggregate
              └─ NodeScan [label=Account]
q2          TemporalWindowAggregate
              └─ PropertyScan [label=Account, key=region]
q3          as q2, key=email
```

The plan is right. The cost is inside `TemporalWindowAggregate`.

### Instructions (callgrind, `--toggle-collect='*run_queries*'`, 5 rounds)

| Accounts | all | q0 | q1 | q2 | q3 | q4 |
|---:|---:|---:|---:|---:|---:|---:|
| 500 | 236,525,607 | 88,706,317 | 91,534,727 | 39,039,560 | 17,189,492 | 38,804,627 |
| 2,000 | 1,101,885,725 | 456,477,754 | 462,208,502 | 155,382,474 | 16,668,266 | 259,561,179 |
| 8,000 | 4,665,944,382 | 2,037,458,141 | 2,041,356,128 | 637,653,650 | 16,952,689 | 1,232,354,372 |

### Profile (all statements, 2,000 accounts, callgrind)

`TemporalWindowAggregateIterator::next` is 1,093,523,783 Ir inclusive, 99.2%
of the workload:

| Cost | Ir | share |
|---|---:|---:|
| own instructions of the operator (mostly the per-window loops) | 330,318,021 | 30.0% |
| property lookups by name (interner `_get`) | 193,277,520 | 17.5% |
| `PropertyValue::total_order`, for `MIN` and `MAX` | 34,972,420 | 3.2% |
| `HistoricalStorage::get_node_history` | 347,904,831 | 31.6% |

| Accounts | property lookups by name | histories read | versions reconstructed |
|---:|---:|---:|---:|
| 500 | 190,173 | 5,084 | 45,861 |
| 2,000 | 752,627 | 20,330 | 181,370 |
| 8,000 | 3,006,704 | 81,308 | 721,536 |

Allocations (DHAT, 2,000 accounts, 5 rounds minus a 0-round run): 681,467
blocks, 122,035,128 bytes.

### Mechanism

`TemporalWindowAggregateIterator::drain` reads each matched entity's history
once, and sorts it. Then, for every window, it searches the sorted versions
from the newest back to find the one held at the window start, and each
`CHANGES` goes through all the versions again to find those that start in the
window. That is O(windows x versions) per entity for a question that one pass
over both sorted lists answers in O(windows + versions). Each aggregate also
looks its property up by name again for every window, although the value can
only change where a version starts. All of it runs under the `historical` read
guard, which blocks writers.

### Equivalence reference

- `LEDGER_MODE=verify`: every answer equals a client-side loop of one
  `get_node_at_time` per account and window: 20 queries, 2,132 windows, 0
  mismatches at each size (`LEDGER_VERIFY_PROBES=4`).
- `LEDGER_MODE=dump`: 14 statements at 12 probes under 3 namespace scopes
  (every aggregate over mixed, absent and non-numeric values, ranges before
  and after all history, a cut-short last window, ranges one microsecond off a
  boundary, transaction-time pins, retracted accounts bound with `AS OF`, no
  match, an empty range). Digests, the same on two runs at 500: 500
  `fb8265a6c006780f`, 2,000 `60a3536307485afc`, 8,000 `5c97630a5e50ed54`.
- `src/query/executor/iterators/window_tests.rs`: a proptest compares every
  function and argument with a model that searches each whole timeline for each
  window, with mixed integers and floats, corrections, backfills, a retraction
  and a transaction-time pin.
