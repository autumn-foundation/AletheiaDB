# ADR-0090: The Log Keeps What No Snapshot Holds

**Status:** Accepted
**Date:** 2026-12-29
**Deciders:** AletheiaDB Core Team
**Categories:** storage, durability, wal
**Related:** ADR-0020 (WAL), ADR-0025 (LSN truncation), ADR-0083 (constraints of a replica), Issue #3574 (applied watermark)

## Context

When the WAL started a new segment, it deleted every segment older than the last
`segments_to_retain` (default 10, of 64 MB). It did not check whether an index
snapshot held the entries of those segments. So acknowledged commits were lost,
with no error at the next open:

- A database that wrote more than about 640 MB of log since its last completed
  save, and then crashed. A bulk load does this before the first save.
- A database with only a WAL (`with_wal_config`, or persistence off), also after
  a clean close. Its log is the only copy.

Two related losses have the same cause, which is a log entry that is deleted or
skipped while it is the only copy:

- Snapshots do not hold unique constraints. Recovery reads those from the log.
  A constraint disappeared when its segment was deleted. It also disappeared at
  each `enable_encryption`, `rotate_index_keys` and `disable_encryption`, which
  delete the segments of the old key.
- The background worker recorded the WAL frontier as the manifest LSN. A commit
  that was durable but not yet in memory was then below the manifest LSN and in
  no index file. `persist_indexes()` got the applied watermark in Issue #3574.
  The worker did not.

## Decision

1. **The manifest decides.** The log deletes a segment only when all of it is
   below the LSN of the manifest on disk. `segments_to_retain` is the fewest
   sealed segments to keep, no longer the most. The index persistence manager
   publishes the LSN after each manifest save (`SnapshotLsn`). Before a save, it
   publishes the lower of the two LSNs, because a failed save can leave either
   manifest on disk.
2. **No manifest, no deletion.** The LSN starts at 0. A database without index
   persistence keeps its whole log. A database in a temporary directory that
   nothing can open again keeps the old limit.
3. **The last record of each unique constraint keeps its segment.** The segments
   between it and the recent ones still go. The replication feed counts only the
   segments after the last gap.
4. **A key change copies those records** to the new segment before it deletes the
   old ones. A copy keeps its LSN, so a drop that comes later still wins.
5. **Startup writes the missing metadata files.** The last segment of a process
   has none, so nobody knew its LSN range. Without the file, the segment would
   stay for ever.
6. **Each save uses the applied watermark** (`InFlightLsns::applied_watermark`).

The on-disk format does not change.

## Alternatives rejected

- **A higher default for `segments_to_retain`.** It moves the limit. It does not
  remove the loss.
- **Stop writers until a save is done.** A save of a large database takes
  seconds. Disk space is cheaper than a stall.
- **Store the constraints in the snapshot.** The manifest format is positional
  (ADR-0083), and the set would have to match the LSN of the snapshot.

## Consequences

- The log can be larger than `segments_to_retain` segments between two saves, and
  the open after a crash then replays more. It gets smaller at the first new
  segment after a save.
- When saves fail, the log grows until they work again. Before, it lost data.
- A database without index persistence needs disk space for its whole log.
- A constraint record keeps at most one segment.
- Data that an earlier version already deleted does not come back.
