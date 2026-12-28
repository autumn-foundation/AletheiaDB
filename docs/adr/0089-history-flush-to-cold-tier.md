# ADR-0089: Old History Moves From Memory to the Cold Tier

**Status:** Accepted
**Date:** 2026-12-28
**Deciders:** AletheiaDB Core Team
**Categories:** storage, memory, durability, api
**Related:** ADR-0013 (tiered storage), ADR-0025 (Redb), ADR-0061 (structural versions), ADR-0072 (vector snapshot tiers)

## Context

The cold tier could store history versions and read them back. Nothing in a
running database moved a version there. The worker of `MigrationService` had an
empty loop, and `migration_age_threshold` and `max_hot_versions` were read
nowhere. A database with cold storage on kept all of its history in memory.

Two uses need the move. A code graph keeps the history of each file and symbol,
and almost no query reads the old commits. An agent memory runs for months.

Moving versions also showed what was wrong in the parts that no database had
used: the cold records lost data, and many readers looked in memory only.

## Decision

1. **A flush moves old versions. The current version of each node and edge
   stays.** Current-state reads and writes do not touch the disk. The entries of
   the temporal indexes stay too, so a query still finds its versions without a
   disk scan.
2. **The database runs the flush.** `HistoricalConfig` has the settings. The
   background flush is on when cold storage is on. It moves a version when it is
   older than `migration_age_threshold`, when its entity has more than
   `max_hot_versions` in memory, or when all versions in memory are over
   `max_hot_history_bytes`. `flush_history()` and `flush_history_with()` do the
   same work on demand. One code path (`HistoryFlusher::run` in
   `src/db/history_flush.rs`) serves both.
3. **The age is the transaction time.** Valid time is a claim about the world
   and can be any date. A flush by valid time would move a version that the
   database got one second ago. The cost: imported history counts as new. The
   manual flush has no age limit by default for this reason.
4. **Open slices move too.** After an update at a valid time, the old value
   stays on record as a slice that is still believed (ADR-0061). For a history
   in which each change starts at a new valid time, that is half of all
   versions. A later write that must close a slice on disk brings it back to
   memory first. The copy in memory wins over the copy on disk.
5. **The disk commit comes before the removal, and the WAL sync comes before
   both.** The order is: choose, sync the WAL, wait for the commits that were
   running, write one batch, remove that batch from memory. So the cold tier
   never holds a version that the WAL lost, and a crash leaves a version in one
   tier or in both, never in none. No write-path lock is held during a disk
   write.
6. **An open links the two tiers.** It walks from the versions in the snapshot
   to their older versions on disk. It does not load them: the open reads keys
   and times. A version on disk that is newer than the snapshot is not trusted;
   the WAL replay writes it again. If the snapshot does not know that a version
   on disk was closed later, the version comes back to memory, so that the
   replay can close it.
7. **All readers read all tiers.** Point-in-time reads, histories, `list_changes`,
   lineage, trust, backups, snapshots, schema and extents give the same answer
   before and after a flush.
8. **Cold records have a new format, V4.** The old formats lost the logical part
   of a timestamp, vector deltas, and some nested arrays. V4 has them. Old
   records stay readable. An older AletheiaDB cannot read V4 records.
9. **A key change stops the flush for its duration.** `pass_lock` in the flusher
   comes before every lock of the write path.
10. **A small table has the links of the versions on disk.** Each version has a
    second record with its ids, times and links, and no properties. The walk of
    decision 6 and the start of the changefeed read only this table. Before, they
    decoded every version on disk. A file from an older version gets the table
    at its first open.
11. **The cache of Redb is 64 MB.** Its default is 1 GB, which would put the
    history back in memory.
12. **Index files carry the text of their string properties.** Before, that text
    was in the string table of the directory. The table is in memory for as long
    as the process runs, and an open loaded all of it, so the text of a version
    on disk stayed in memory. Now the string table has labels and property keys
    only. `texts` in a graph or temporal index file has the text, each one once
    (`src/storage/index_persistence/texts.rs`). This is index format 5. Format 1
    to 4 files load, and their text leaves the string table in two steps: the
    next save writes format 5, and the open after that empties the positions
    that no index file uses. A backup keeps the old layout, so older builds can
    restore it.

## Consequences

- With cold storage on, memory is bounded by the number of nodes, edges and
  index entries, plus the versions that the settings keep. It is not bounded by
  the size of old values.
- A read of an old version costs a disk read the first time.
- The next open loads the versions that the last index snapshot has. After a
  flush, the close writes a new snapshot, so the next open does not load what
  moved. After a crash it can load them again, and the next flush removes them.
- `max_versions_per_entity` counts the versions in memory. A flush makes room
  under it, so with cold storage an entity can have more versions in total.
- Many distinct property values no longer fill the string table, so they no longer
  stop the background save at its capacity.
- An older AletheiaDB cannot read index files of format 5.
- A database that already had cold storage on starts to move history after the
  upgrade. Set `auto_flush = false` to keep the old behavior.

## Alternatives considered

- **Move by valid time.** See decision 3.
- **Move the head too.** Every read and write of an old entity would need the
  disk, and the budget of a current-state read is under a microsecond.
- **Keep open slices in memory.** Simple, but it leaves half of the history of
  the main use in memory.
- **Off by default.** Cold storage is opt-in already. A second switch that must
  be found before the first one does anything is how the old settings failed.

## Proof

`tests/integration/history_flush.rs` runs random writes, backfills, retractions,
flushes, restarts and crashes on two databases, one with the cold tier and one
without. Every answer must be equal. `src/storage/historical/cold_tier/tests.rs`
has the rules of decisions 1, 4 and 6 one by one.

Measured on 2,000 nodes with 200 versions each and about 1 KB of text in every
second version (400,000 versions, a release build on a shared 4-core machine):

| | Memory after a restart | Open |
|---|---|---|
| No cold storage, before decision 12 | 533 MB | 1.8 s |
| Cold storage, without decisions 10 to 12 | 445 MB | 9.2 s |
| Cold storage | 132 MB | 1.2 s |

The first flush moved 396,000 versions in 20 s.
