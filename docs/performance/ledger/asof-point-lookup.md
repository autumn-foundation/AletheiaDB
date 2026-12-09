# Ledger: bi-temporal point lookup under valid-time supersession

Harness: `examples/ledger_asof_property_workload.rs` (same fixture and
statements as [asof-property-scan.md](asof-property-scan.md)).

Every `AS OF` read that reaches `TemporalNodeScan` resolves each candidate
node through `HistoricalStorage::find_node_version_at_time`, which asks
`TemporalIndexes::find_node_version_at_point_iter` for the version visible at
`(valid_time, transaction_time)`.

## Fixture shape that matters

The fixture writes every update through `update_node_with_valid_time`, the
append-only valid-time supersession path (ADR-0061). Each update leaves the
superseded original with a closed transaction-time end and adds a structural
copy with a closed valid interval and an **open** transaction-time interval.
So a node with `V` updates has `2V - 1` index entries and about `V` open
transaction-time intervals. Measured per lookup (`LEDGER_QUERY_ITERS=1`,
3,000 nodes, temporary `eprintln!` in `find_version_at_point_impl`):

| valid-time hits | tx-time hits | index entries | lookups |
|----:|----:|----:|----:|
| 2 | 2..8 | 3..15 | 7,557 |
| 2 | 61 | 121 | 177 (the 60-version hubs) |
| 1 | 1 | 1 | 1,071 |

The transaction-time point query returns every open interval, so each
lookup collects O(V) entries before intersecting them with two valid-time
hits. The hub lookups (2% of lookups) cross the 16-element threshold into a
SipHash `HashSet<u32>` build.

## Baseline (trunk `7b3bcd1`)

### Plan (unchanged by this work)

```text
-- EXPLAIN FOR VALID_TIME AS OF '1578182400000000' MATCH (n:Person) WHERE n.name = 'N25' RETURN n.age
Filter [Eq { key: "name", value: String("N25") }]
  └─ TemporalNodeScan (vt=1578182400000000.0, tt=<now>) [label=Person]
-- PROFILE: Filter actual rows: 1, TemporalNodeScan actual rows: 2672
```

### Profile (callgrind, `--toggle-collect='*run_queries*'`, 3,000 nodes, 150 statements)

| Function (inclusive) | Ir | Share |
|---|---:|---:|
| `TemporalNodeScanIterator::next` | 816,643,105 | 85.4% |
| `reconstruct_node_at` | 763,803,655 | 79.9% |
| `HistoricalStorage::find_node_version_at_time` | 577,877,223 | 60.4% |
| `TemporalIndexes::find_version_at_point_impl` | 488,607,273 | 51.1% |
| `EntityTimeline::find_indices_at_point` (900,000 calls) | 174,384,604 | 18.2% |
| `HashMap<u32, ()>::insert` (539,850 calls) | 97,918,250 | 10.2% |
| `HistoricalStorage::reconstruct_node_properties` | 128,689,132 | 13.5% |

### Instructions in `run_queries` (`LEDGER_QUERY_ITERS=50`)

| Nodes | Ir |
|---:|---:|
| 1,000 | 301,976,577 |
| 3,000 | 961,718,137 |
| 6,000 | 3,896,373,814 |

SipHash keys are random per run, so the same build varies by about 0.6%
between runs (956.1M and 961.7M at 3,000 nodes).

## Negative result: skip the HashSet when one side is small

Linear intersection whenever one side has fewer than 16 entries removed the
`HashMap<u32, ()>` build but still collected every transaction-time hit:
3,000 nodes 961.7M -> 929.0M (-3.4%), 1,000 nodes -3.5%, 6,000 nodes -5.4%.
Below the 20% floor; not kept.

## Reproduce

```text
cargo build --profile bench --features cypher --example ledger_asof_property_workload
LEDGER_MODE=verify target/release/examples/ledger_asof_property_workload
for n in 1000 3000 6000; do
  LEDGER_NODES=$n LEDGER_QUERY_ITERS=50 valgrind --tool=callgrind \
    --toggle-collect='*run_queries*' --callgrind-out-file=/tmp/ledger_$n.cg \
    target/release/examples/ledger_asof_property_workload
done
```
