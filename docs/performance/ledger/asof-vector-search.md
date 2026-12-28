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

## Change

A search scans a snapshot over `exact_search_limit` too, until its group of
snapshots has had 64 scans (`SCANS_PER_BUILD`). The next search builds the
HNSW, as before, and the count starts again. So:

- a build comes after enough searches to pay for a good part of it;
- one caller builds. Searches that come during the build scan, where each of
  them built its own HNSW before;
- an HNSW that left the cache is paid for again before the next build;
- `find_similar_in_range` scans the state that it already holds;
- `exact_search_limit = 0`, another metric or a quantized index still builds at
  the first search.

The count is one small map entry for each group that was searched. It goes with
the snapshots that the retention removes. No file format, no lock order and no
default changes. The cache holds the same number of entries, and an entry was
already allowed to be a full state.

### Why 64

| Vectors × dimensions | one build | one scan | scans per build |
|---|---:|---:|---:|
| 4,500 × 128 | 1,622M | 8.6M | 189 |
| 7,200 × 128 | 3,110M | 15.3M | 203 |
| 14,400 × 128 | 8,156M | 30.5M | 267 |
| 4,500 × 768 | 6,194M | 43.7M | 142 |

The 768-dimension build includes its 20 searches. The build uses SIMD code and
the scan does not, so instructions could flatter the scan. Wall clock (not used
as evidence) puts 64 scans at 14% of a build for 4,500 × 128 and 30% for
4,500 × 1,536. 64 is below every one of these.

## After

### Instructions (callgrind, same harness and fixture)

| Documents | before | after | delta | HNSWs built |
|---:|---:|---:|---:|---:|
| 5,000 | 10,030,238,939 | 238,463,270 | -97.6% | 11 → 0 |
| 8,000 | 18,711,074,090 | 382,599,839 | -98.0% | 11 → 0 |
| 16,000 | 48,934,178,997 | 763,079,431 | -98.4% | 11 → 0 |

### Worst case

q2 with `LEDGER_REPEAT=65`: the search that builds is the last one, so the scans
bought nothing. 5,000 documents: 1,701,558,996 → 2,252,099,960 (+32.4%). It is a
one-time cost for each build. With fewer questions about one group of snapshots
the change is faster; with more, the later ones cost the same as before.

A search that uses the HNSW is cheaper than a scan, so questions 2 to 64 about
one group are each slower than before (about 9M against 0.3M instructions at
5,000 documents). The first one no longer waits for the build. Both grow with
the store: on a much larger one each of the 64 scans takes noticeable time, and
so did the build, by a factor of 140 or more.

### Equivalence

The hits change where the HNSW was wrong. The scan is exact:

| Documents | recall@10 before | after | worst search | wrong hits |
|---:|---:|---:|---:|---:|
| 2,000 | 1.0000 | 1.0000 | 10/10 | 0 |
| 6,000 | 0.9969 | 1.0000 | 9/10 → 10/10 | 0 |
| 8,000 | 0.9917 | 1.0000 | 8/10 → 10/10 | 0 |

- `dump`: the same digest at 2,000 documents (`f08addfe434e9c13`), where no
  search built an HNSW. At 6,000 and 8,000 the as-of hits are now exact, and
  the digests are `7a46d72aa0259033` and `5f01a9f6ffc756a6`.
- `a_large_snapshot_answers_like_a_scan` passes unchanged. Its repeats cross the
  switch from scans to an HNSW.
- Unit tests: the switch comes after 64 scans; one group counts together and
  many groups build nothing; one caller builds; removed snapshots leave no
  count; a range search counts its scans.

## What is left

- **`index_score` is scalar code**, and it is about 73% of the session at 8,000
  documents. A SIMD kernel must keep the scores equal to the HNSW scores.
- `top_k` sorts every hit to return `k`. The sort is 19% of the session.
- `find_drift_in` loads the full state at the first snapshot, but it needs only
  the nodes that change in the range.
