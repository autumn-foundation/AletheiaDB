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

## After: test each valid-time hit's transaction-time entry directly

`find_version_at_point_impl` walks the valid-time hits lazily and checks
each one's transaction-time entry through the timeline's existing
`metadata_to_position` map (identity hash, O(1)). It no longer collects the
transaction-time hits or builds a HashSet. A metadata index occurs at most
once per timeline (`insert` takes a fresh index per version, `insert_batch`
deduplicates), so the check is the same membership test as before. When more
than one version is visible at the point, the lookup falls back to the old
intersection so the result order is exactly the old order.

### Instructions in `run_queries` (callgrind, `LEDGER_QUERY_ITERS=50`)

| Nodes | Before Ir | After Ir | Delta |
|---:|---:|---:|---:|
| 1,000 | 301,976,577 | 227,877,100 | -24.5% |
| 3,000 | 961,718,137 | 734,422,677 | -23.6% |
| 6,000 | 3,896,373,814 | 3,281,964,546 | -15.8% |

### `find_version_at_point_impl`, inclusive Ir

| Nodes | Calls | Before | After | Delta | Before Ir/call | After Ir/call |
|---:|---:|---:|---:|---:|---:|---:|
| 1,000 | 150,000 | 161,166,237 | 87,137,466 | -45.9% | 1,074 | 581 |
| 3,000 | 450,000 | 488,980,181 | 261,933,474 | -46.4% | 1,087 | 582 |
| 6,000 | 900,000 | 978,517,886 | 523,861,674 | -46.5% | 1,087 | 582 |

`EntityTimeline::find_indices_at_point` (900,000 calls at 3,000 nodes) and
the `HashMap<u32, ()>` build (539,850 inserts) no longer run on this path.

At 6,000 nodes the query total falls less because
`reconstruct_node_properties` grows from 290 Ir per call at 3,000 nodes to
2,514 at 6,000 (57% of the run). That looks like a property-cache capacity
cliff and is a separate target.

### Result equivalence

- `LEDGER_MODE=dump` digests 1,488,000 `get_node_at_time` reads (every node,
  62 valid-time days, 8 transaction-time marks, 1,288,546 found) and the
  sorted rows of 22,320 AQL `AS OF` statements (246,655 rows). Before and
  after: `digest=23e301b19b8c9835`.
- `LEDGER_MODE=verify` against `find_nodes_by_property_at`: 0 mismatches at
  1,000, 3,000 and 6,000 nodes.
- `src/index/temporal/tests.rs`: a reference model of the old lookup
  (`point_reference`) checked on a 60-update supersession history at every
  valid-time boundary and at past and current transaction times, on the
  single and batch insert paths, and a proptest over random overlapping,
  open, duplicate-start and closed intervals with end-time updates, including
  the order when several versions are visible.

## Reproduce

```text
cargo build --profile bench --features cypher --example ledger_asof_property_workload
LEDGER_MODE=verify target/release/examples/ledger_asof_property_workload
LEDGER_MODE=dump   target/release/examples/ledger_asof_property_workload
for n in 1000 3000 6000; do
  LEDGER_NODES=$n LEDGER_QUERY_ITERS=50 valgrind --tool=callgrind \
    --toggle-collect='*run_queries*' --callgrind-out-file=/tmp/ledger_$n.cg \
    target/release/examples/ledger_asof_property_workload
done
```
