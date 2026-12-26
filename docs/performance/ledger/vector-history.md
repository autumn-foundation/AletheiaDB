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

## Change

`TemporalVectorIndex::semantic_evolution` follows one node:

- at the first snapshot, `SnapshotTimeline::node_vector_at` finds the node's
  vector. In memory it goes back through the change records to the base state.
  On disk it goes back through the change lists to the last checkpoint. It
  reads at most one vector;
- at each later snapshot, `node_change_at` looks for the node in the change
  list and reads a vector only when the node changed.

The timeline lock is taken per snapshot, as before. The first snapshot no
longer clones the whole base state under it. No file format, no lock order and
no other read path changes. `find_semantic_drift`, `find_similar_in_range` and
the as-of search still read the full state, which they need.

One difference on a damaged spill file: a vector of another node that cannot
be read no longer fails the read of this node.

## After

### Instructions (callgrind, same harness and fixture)

| Nodes | | before | after | delta |
|---:|---|---:|---:|---:|
| 500 | session | 193,913,449 | 80,445,141 | -58.5% |
| 500 | s0 `track_drift_in` | 114,529,383 | 27,584,920 | -75.9% |
| 500 | s1 `semantic_evolution_in` | 32,480,612 | 6,060,756 | -81.3% |
| 2,000 | session | 328,963,328 | 160,394,987 | -51.2% |
| 2,000 | s0 `track_drift_in` | 139,258,906 | 25,893,814 | -81.4% |
| 2,000 | s1 `semantic_evolution_in` | 62,560,260 | 8,118,568 | -87.0% |
| 8,000 | session | 32,795,907,301 | 32,441,346,281 | -1.1% |
| 8,000 | s0 `track_drift_in` | 231,701,362 | 26,766,620 | -88.4% |
| 8,000 | s1 `semantic_evolution_in` | 161,829,461 | 11,396,021 | -93.0% |

s2 and s3 are within 1% at every size. The cost of s0 no longer grows with the
number of nodes. It follows the number of snapshots, which is lower at 8,000
nodes (666).

### Vectors and file reads

| Nodes | vectors read by s0 and s1 | `read` calls, s0 | `read` calls, s1 |
|---:|---:|---:|---:|
| 500 | 87,030 → 741 | 88,587 → 20,912 | 23,687 → 4,953 |
| 2,000 | 117,350 → 182 | 99,748 → 16,110 | 40,818 → 6,383 |
| 8,000 | 224,750 → 60 | 149,750 → 11,895 | 92,480 → 5,103 |

The reads that are left are the change lists: two for each snapshot on disk.

### Allocations (DHAT, 500 nodes, 10 sessions, minus a run with no session)

270,876 → 73,054 blocks (-73.0%). The guard
`an_embedding_history_does_not_load_the_other_nodes` in
`tests/lineage_closure_alloc.rs` reads a 100-vector history with 10 and with
500 documents: 222 and 1,213 allocations before, the same number (within 50)
after.

### Equivalence

- `dump`: the same digest at 500, 2,000 and 8,000 nodes.
- `verify`: 0 mismatches.
- `evolution_matches_a_model` passes with `PROPTEST_CASES=3000`.

## What is left

- **As-of search over `exact_search_limit`.** At 8,000 nodes, 10 searches at
  different times cost 32,237M instructions, 3,224M each, because each builds
  an HNSW of its anchor snapshot. An exact search at 2,000 nodes costs 7.3M
  with its file reads. A scan until a snapshot has had enough searches to pay
  for its index looks cheaper, but it needs its own measurement.
- `find_drift_in` loads the full state at the first snapshot, but it needs only
  the nodes that change in the range.
