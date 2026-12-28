# ADR-0072: Snapshot Tiers for the Temporal Vector Index

**Status:** Accepted
**Date:** 2026-12-01
**Deciders:** AletheiaDB Core Team
**Categories:** vector, temporal, performance, memory
**Related:** Issue #3936, ADR-0017 (temporal vector strategy), ADR-0063 (rebuild from history)

## Context

Each snapshot of the temporal vector index was an in-memory HNSW. A commit
built the snapshot HNSW on the commit path. A reopen built one HNSW for each
group of `full_snapshot_interval` snapshots (ADR-0063). The index also kept a
second live HNSW, so each vector write inserted two times. Thus
`max_snapshots` set the memory, the commit time and the open time. It must
set only how far back an as-of search goes.

## Decision

1. **A snapshot is a change record.** A snapshot holds the vectors that
   changed since the snapshot before it (`None` for a removed vector). A
   commit and an open build no HNSW.
2. **Cache hierarchy.**
   - **L1, current.** The live HNSW. In a database it is the HNSW of the
     vector index of the same property (when the HNSW configs are equal).
     The vector index writes to it. A write and an open insert each vector
     one time.
   - **L2, recent.** The newest `recent_window` snapshots, in memory: a
     `base` state (the state at the oldest recent snapshot) and the change
     records.
   - **L3, old.** Older snapshots in an append-only spill file. The file
     holds each vector one time. Change lists and checkpoints (node → file
     offset) are on disk. The store writes a checkpoint when the change
     entries since the last one reach the live node count, or after 256
     records. Memory keeps one small directory entry for each snapshot and
     two offset maps.
3. **Removal rebases.** Retention removes only the oldest snapshot. The next
   snapshot becomes the base (`base += its changes`). A removed snapshot thus
   frees each vector that no newer snapshot needs.
4. **Lazy search.** An as-of search reads the state of its snapshot. The
   search scans a snapshot with at most `exact_search_limit` vectors exactly
   (Cosine, Euclidean, DotProduct with `F32`; the scores are the HNSW
   scores). A larger snapshot uses an HNSW of its anchor (the first of its
   group of `full_snapshot_interval`) and a small HNSW of the changes since
   the anchor. A bounded LRU cache (`cache_capacity` entries) keeps them.
   One build costs as much as 140 scans or more, so a search scans a larger
   snapshot too until its group has had 64 scans (`SCANS_PER_BUILD`). The next
   search builds the HNSW, and the count starts again. A limit of 0, another
   metric or another quantization builds at the first search.
   No build and no vector read from the spill file runs under a lock.
5. **The spill file is scratch data.** History is the source of truth. An
   open rebuilds the change records from history (ADR-0063) in memory and
   writes no file. A background job (`spill_backlog`) then moves the
   snapshots over the window to a new spill file, 16 at a time. A commit
   moves at most 4 snapshots, so it also drains a backlog. The rebuild checks
   and compares the vectors in parallel, and skips the check of a live vector
   with the bytes of its replayed vector. A database with persistence writes it in
   `{persistence.data_dir}/temporal_vector_spill`. At open, it deletes the
   spill files of other processes there. An ephemeral database uses a
   temporary directory.
6. **Encryption at rest.** The spill file holds plain vectors. A database
   with encryption at rest keeps all snapshots in memory. After a hot
   `enable_encryption`, reopen the database to stop the spill.
7. **Spill errors do not fail a commit.** The snapshots stay in memory, the
   index counts the error (`spill_errors`), and the next try comes after
   `recent_window` more snapshots.
8. **Commit time.** A commit records its snapshot at its commit time, the
   same time that a rebuild from history uses. The snapshots form a chain,
   so a snapshot time at or before the newest one gives no snapshot; its
   changes are in the newer snapshot. When two commits finish out of order,
   an as-of search between their commit times thus shows the state before
   the earlier commit. The old design had the opposite error: it put the
   later data at the earlier time.

   A commit that makes a history anchor always gets a snapshot. The anchor is
   stored in the middle of the commit, so its hook only asks for the snapshot
   (Issue #4227). The commit makes it after its last write, while it holds the
   `historical` lock, so the snapshot holds the whole commit and nothing
   later. A replica does the same after the last operation of each replicated
   commit.
9. **Config.** `SnapshotTierConfig` (`recent_window` 64, `cache_capacity` 4,
   `exact_search_limit` 4096, `spill_dir`). A database reads it from
   `VectorIndexConfig::temporal_tiers`. It is not a field of
   `TemporalVectorConfig`, so the sidecar and backup formats do not change.

## Consequences

- Commit and open costs do not depend on `max_snapshots`. Measured with
  `benches/temporal_vector_tiers.rs` (3,000 nodes, 1,536 dimensions, group
  commit): commit 11.09 ms (off), 11.25 ms (200), 11.09 ms (1,000); reopen
  62.6 ms (off), 66.8 ms (200), 68.2 ms (1,000). With async durability a
  commit costs about 35 µs more than with no temporal index, for any
  snapshot count.
- Resident memory: the change records of the recent window, the cache
  (`cache_capacity` entries; one entry can hold a full state or an HNSW),
  about 64 bytes for each snapshot on disk, and three maps with one entry for
  each live node (the recent `base` and two offset maps). The live vectors
  and the live HNSW are outside this count.
- The window counts records. One record can hold many vectors (for example, a
  bulk re-embed).
- Compaction runs in the commit that removes the oldest snapshot, when more
  than half of a file of 8 MiB or more is garbage. Its cost is O(live data),
  so the average cost for each commit is O(changes).
- An as-of search of a large snapshot scans it, with exact results, until 64
  searches have asked for its group. Then one search builds an HNSW, and later
  searches of the group use the cache and are approximate.
- A range search moves the state forward one change record at a time. It
  scans small snapshots and uses the HNSW path for large ones.
- `MAX_SNAPSHOT_RETRIES`, `MAX_DELTA_CHAIN_DEPTH` and `MIN_CAPACITY_ESTIMATE`
  are not used. They stay for compatibility.

## Alternatives

- **Background snapshot builds.** Keeps the HNSW per snapshot. Memory still
  grows with `max_snapshots`, and a thread must own the builds. Rejected.
- **Persist the snapshots across a reopen (redb).** Must stay in step with
  the WAL under async durability. A rebuild from history is cheap now.
  Rejected for this change.
- **A memory-mapped full copy for each snapshot.** Writes all vectors at each
  full snapshot. The change records write each vector one time. Rejected.
