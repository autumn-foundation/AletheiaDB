# Ledger: a question about the past builds an HNSW for one answer

Harness: `examples/ledger_vector_history_workload.rs` with
`LEDGER_SET=search`. Fixture: `LEDGER_NODES` documents with a 128-dimension
embedding around 12 topic centers, every 9th without one; 600 write
transactions after the load (`LEDGER_COMMITS=600`), 1 to 4 changes each, nodes
picked as `n * u^3`, so a few documents have many vectors and most have one;
late first embeddings, embeddings set to `null`, new nodes and deletions. The
temporal vector index has the default config and the default tiers.

An incident review, `find_similar_as_of_in(question, 10, time)`:

| # | Step |
|---|---|
| q0 | 5 questions, each at its own past time |
| q1 | 20 questions about one past time |

`LEDGER_ONLY=2` runs q2, which is not in the mix: `LEDGER_REPEAT` questions
about one past time.

These are Rust API calls with no query plan, so there is no `explain()`. The
plan is the choice between a scan and an HNSW, and
`temporal_vector_tier_stats().hnsw_builds` counts the builds.

## Baseline (trunk `e6d5c32`)

### Instructions (callgrind, `--toggle-collect='*run_queries*'`)

| Documents | Live vectors | session | snapshot HNSWs built |
|---:|---:|---:|---:|
| 5,000 | ~4,500 | 10,030,238,939 | 11 |
| 8,000 | ~7,200 | 18,711,074,090 | 11 |
| 16,000 | ~14,400 | 48,934,178,997 | 11 |

At 2,000 documents a snapshot is under `exact_search_limit` (4,096 vectors),
so a search scans it and builds nothing.

### Profile

| Share of the session | 5,000 | 8,000 |
|---|---:|---:|
| Build of 6 anchor HNSWs | 97.0% | 99.7% |
| Build of 5 HNSWs of the changes since the anchor | 2.6% | 0.1% |
| Read of the snapshot from the spill file | 0.2% | 0.1% |
| All 25 HNSW searches | < 0.1% | < 0.1% |

### Mechanism

`TemporalVectorIndex::searcher_at` builds an HNSW for the first question about
a group of 10 snapshots, and the cache keeps 4 entries. One build costs
1.6 billion instructions at 5,000 documents. The scan that it saves costs about
9 million. So a build pays only after many questions about the same 10
snapshots, and a question about another time starts again.

### Quality reference

`LEDGER_MODE=recall`: 96 searches at 12 times, compared with a scan of the
harness's own write log. A wrong hit is a node with no vector at that time, or
the score of another vector.

| Documents | recall@10 | worst search | wrong hits |
|---:|---:|---:|---:|
| 2,000 | 1.0000 | 10/10 | 0 |
| 6,000 | 0.9969 | 9/10 | 0 |
| 8,000 | 0.9917 | 8/10 | 0 |

`LEDGER_MODE=dump`:

| Documents | rows | digest |
|---:|---:|---|
| 2,000 | 733,380 | `f08addfe434e9c13` |
| 6,000 | 2,174,605 | `504c7bac2f7afb79` |
| 8,000 | 3,006,107 | `59e58362ab3258dc` |

`a_large_snapshot_answers_like_a_scan` in
`src/index/vector/temporal/tiered_tests.rs` is a proptest: an index that always
scans and one with snapshots on both sides of the limit give the same hits for
as-of and range searches, with up to 200 repeats of one question, random
windows, retention limits, removals and group sizes. It passes on the baseline.
