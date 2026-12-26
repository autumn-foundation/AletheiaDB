# Ledger: the embedding history of one node loads every node's vectors

Harness: `examples/ledger_vector_history_workload.rs`. Fixture: `LEDGER_NODES`
documents with a 128-dimension embedding around 12 topic centers, every 9th
without one; 3,000 write transactions after the load, 1 to 4 changes each,
nodes picked as `n * u^3`, so a few documents have hundreds of vectors and most
have one; late first embeddings, embeddings set to `null`, new nodes and
deletions. The temporal vector index has the default config (a snapshot every
10 transactions, and one at each history anchor) and the default tiers (64
recent snapshots in memory, older ones in the spill file).

An audit session, 10 iterations inside `run_queries`:

| # | Step | Answer |
|---|---|---|
| s0 | `track_drift_in(document, question, all time)` | one score per snapshot |
| s1 | `semantic_evolution_in(document, last quarter)` | one vector per snapshot |
| s2 | `find_similar_as_of_in(question, 10, a past time)` | 10 documents |
| s3 | `find_drift_in(0.3, last tenth)` | the documents that moved |

These are Rust API calls with no query plan, so there is no `explain()`.

## Baseline (trunk `2690852`)

### Instructions (callgrind, `--toggle-collect='*run_queries*'`)

| Nodes (snapshots) | session | s0 | s1 | s2 | s3 |
|---:|---:|---:|---:|---:|---:|
| 500 (1,088) | 193,913,449 | 114,529,383 | 32,480,612 | 20,049,545 | 26,724,765 |
| 2,000 (873) | 328,963,328 | 139,258,906 | 62,560,260 | 73,271,634 | 53,770,047 |
| 8,000 (666) | 32,795,907,301 | 231,701,362 | 161,829,461 | 32,236,958,559 | 165,323,815 |

s0 and s1 are 75.8% of the session at 500 nodes and 61.3% at 2,000. At 8,000
nodes they are 1.2%: a snapshot is then over `exact_search_limit` (4,096), so
each as-of search (s2) builds an HNSW, which is 98% of the session. That is a
separate cost (see the end).

### Storage calls (`strace -c`, 10 calls of one step)

`read` system calls. The setup makes about 40.

| Nodes | s0 | s1 |
|---:|---:|---:|
| 500 | 88,587 | 23,687 |
| 2,000 | 99,748 | 40,818 |
| 8,000 | 149,750 | 92,480 |

One drift question about one document of 2,000 makes about 10,000 reads and as
many seeks.

### Mechanism

`track_semantic_drift` calls `semantic_evolution`, which used the walk that
`find_semantic_drift` and `find_similar_in_range` use (`for_each_in_range`):

1. load the full state at the first snapshot of the range: one seek, one read,
   and two allocations for each vector in the index;
2. at each later snapshot, read every changed vector from the spill file and
   put it in the state map;
3. look up one node in that map.

`read_payload` reads one vector from the spill file. At 2,000 nodes it runs
117,350 times in s0 and s1 (42,009 in s2 and s3), and all its calls are 45.5%
of the session.

### Equivalence reference

- `LEDGER_MODE=verify`: 0 mismatches against a replay of the harness's own
  write log, every node over 10 time ranges (500 nodes and the default commits,
  2,000 nodes and `LEDGER_COMMITS=1500`).
- `LEDGER_MODE=dump`, both per-node reads for every node and one unknown node
  over the 10 ranges, plus as-of searches and drift scans:

| Nodes | rows | digest |
|---:|---:|---|
| 500 | 1,833,537 | `49b0614ec8adefb0` |
| 2,000 | 5,303,199 | `cd2ed2cadbb7c6a0` |
| 8,000 | 14,793,901 | `983d8213ae1c0874` |

- `evolution_matches_a_model` in `src/index/vector/temporal/tiered_tests.rs`: a
  proptest against a full copy of the state at each snapshot, with random
  windows, retention limits, removals, ranges and a spill file compaction. It
  passes on the baseline with `PROPTEST_CASES=3000`.
