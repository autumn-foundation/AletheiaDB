# ADR-0093: The Log Shrinks After Each Save

**Status:** Proposed
**Date:** 2026-12-29
**Deciders:** AletheiaDB Core Team
**Categories:** storage, durability, wal
**Related:** ADR-0090 (log retention), ADR-0091 (incremental saves)

## Context

ADR-0090 lets the log delete a segment when a saved index manifest covers it. The
deletion ran only when a new segment started, and 10 sealed segments of 64 MB
stayed whatever the save covered. So a save did not make the log smaller, and each
open read up to 700 MB of log that it did not need.

The manifest LSN also stood still. It is the lowest LSN of the four index parts,
and each part has its own policy. A database without vectors saved its empty
vector part only every 5 minutes, so the log of a bulk load stayed until then.

## Decision

1. **Each manifest save deletes the segments that it covers.** It does so after the
   manifest is on disk, and without the segment writer lock, so no commit waits
   for the deletion of a file. The deletion at the start of a segment stays.
2. **`segments_to_retain` is 2 by default**, not 10. Recovery needs none of these
   segments. Replicas that were disconnected need them, and so do jobs that copy
   the log for point-in-time restore. Those set a higher number.
3. **A part that costs nothing joins each background save.** The string table is
   already written by the save of the other parts, and the vector part is empty
   without vector indexes. So the manifest LSN moves with the graph and history.
4. **The active segment is synced before the deletion.** A segment can be free
   because a newer constraint record replaced the one in it, and that record can
   be in the active segment. The sync opens the file again, because the system
   reports a failed write one time to each open file, and the writer must see it.

The on-disk format does not change.

## Alternatives rejected

- **Seal the active segment at each save.** The log would get smaller still. But
  `segments_to_retain` counts segments, so many small ones would cut short what a
  replica can use.
- **Keep 10 when replication is configured.** The database cannot tell a default
  from a choice, and it does not know about jobs that copy the log.
- **Copy the constraint records to the active segment at each save**, as a key
  change does. This frees at most one more segment for each constraint, and costs
  writes at each save.

## Consequences

- With the defaults, about 190 MB of log or less is left after a save that covers
  every part. Each segment with the last record of a constraint comes on top.
- With full saves, the graph is saved every 5,000 commits or 10 minutes, and the
  log shrinks at that rate.
- A replica that misses more than about 128 MB of log needs a new bootstrap,
  unless the primary keeps more.
