# Ledger: `AS OF` scans fall off the reconstruction cache past ~5,000 nodes

Harness: `examples/ledger_asof_property_workload.rs` (same fixture and
statements as [asof-property-scan.md](asof-property-scan.md)). `run` mode now
also prints the historical property-cache counters
(`HistoricalStorage::cache_metrics`) for `run_queries`.

## Symptom

Instructions in `run_queries` grow faster than the fixture. Per node, 1,000
and 3,000 nodes cost about the same; 6,000 nodes cost 2.2x more per node:

| Nodes | Ir (`LEDGER_QUERY_ITERS=50`) | Ir per node |
|---:|---:|---:|
| 1,000 | 228,972,371 | 229k |
| 3,000 | 739,163,597 | 246k |
| 6,000 | 3,233,722,172 | 539k |
| 9,000 | 5,385,813,373 | 598k |

## Plan (unchanged by this work)

Every statement is a temporal label scan that resolves each candidate node,
then filters. At 6,000 nodes (`LEDGER_MODE=explain`, `--features cypher`):

```text
-- PROFILE FOR VALID_TIME AS OF '1578182400000000' MATCH (n:Person) WHERE n.name = 'N25' RETURN n.age
Filter [Eq { key: "name", value: String("N25") }] | actual rows: 1
  └─ TemporalNodeScan (vt=1578182400000000.0, tt=<now>) [label=Person] | actual rows: 5344
```

## Profile (callgrind, `--toggle-collect='*run_queries*'`, 6,000 nodes, trunk `24aeb3c`)

| Function (inclusive) | Ir | Share |
|---|---:|---:|
| `TemporalNodeScanIterator::next` | 2,943,569,124 | 91.0% |
| `reconstruct_node_at` | 2,837,897,424 | 87.8% |
| `HistoricalStorage::reconstruct_node_properties` | 2,021,021,250 | 62.5% |
| `PropertyDelta::apply_in_place` | 728,168,957 | 22.5% |
| `HistoricalStorage::find_node_version_at_time` | 702,401,574 | 21.7% |
| `Arc<PropertyMap>::drop_slow` (evictions) | 270,554,331 | 8.4% |

At 3,000 nodes `reconstruct_node_properties` is 17.5% of the run.

## Cache counters in `run_queries` (trunk)

| Nodes | primary hits | anchor hits | full reconstructions (misses) | miss rate |
|---:|---:|---:|---:|---:|
| 1,000 | 146,916 | 104 | 1,330 | 0.9% |
| 3,000 | 416,570 | 501 | 28,279 | 6.3% |
| 6,000 | 132,367 | 24,756 | 733,577 | 82.4% |
| 9,000 | 6,483 | 15,492 | 1,314,075 | 98.4% |

The default reconstruction cache holds 10,000 versions. Past day 8 the
fixture's visible version of almost every node is the same on every day, so
the scan's working set is about one version per node: it fits in the cache
at 6,000 and 9,000 nodes, yet almost every read misses.

## Mechanism

`quick_cache` (CLOCK-Pro style) admits a new key as **cold**; the cold
section is 3% of the capacity. A key becomes **hot** only when it is asked
for again while the cache still remembers it as a **ghost** (an evicted key's
hash). The default ghost allotment is 50% of the capacity, so 5,000 ghosts
for the 10,000-entry cache.

A temporal label scan reads one version per node, in node order, on every
statement. When the scan is longer than the ghost list, each key's ghost is
pushed out by the keys behind it before the next statement comes back to it:
the key is admitted cold again, evicted again, and never promoted. A cyclic
scan of more than 5,000 versions never hits, however much room the hot
section has. That is the cliff between 3,000 and 6,000 nodes.

## Reproduce

```text
cargo build --profile bench --features cypher --example ledger_asof_property_workload
for n in 1000 3000 6000 9000; do
  LEDGER_NODES=$n LEDGER_QUERY_ITERS=50 valgrind --tool=callgrind \
    --toggle-collect='*run_queries*' --callgrind-out-file=/tmp/ledger_$n.cg \
    target/release/examples/ledger_asof_property_workload
done
```

Result digests on this commit (`LEDGER_MODE=dump`): `23e301b19b8c9835` at
3,000 nodes, `9d31402d443542d6` at 6,000 nodes. `LEDGER_MODE=verify` at 6,000
nodes: 0 mismatched queries.

The unit test `storage::historical::tests::repeated_scan_that_fits_the_cache_hits_it`
fails on this commit: 3,000 versions through a 4,096-entry cache reach only
2,220 primary hits (74%) on the fourth pass.
