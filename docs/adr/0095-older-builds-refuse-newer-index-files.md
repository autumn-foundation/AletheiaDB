# ADR-0095: Older Builds Refuse Newer Index Files

**Status:** Proposed
**Date:** 2026-12-30
**Deciders:** AletheiaDB Core Team
**Categories:** storage, durability, wal
**Related:** ADR-0089 (index format 5), ADR-0090 and ADR-0093 (log retention),
ADR-0091 (sorted files)

## Context

0.7.0 writes index files that 0.6.0 cannot read. 0.6.0 does not refuse them. It
prints a warning, ignores them, and replays the log. Since ADR-0093 the log holds
only what the last save does not, plus at least 2 segments.

So 0.6.0 opened a 0.7.0 directory with a part of the data and no error. Its close
then saved that part over the index files, and the rest was gone. In a test with
small segments, 10,000 nodes became 3,250, also after a return to 0.7.0. Turning
`incremental_saves` off first did not help, because the full files have a new
format too.

The published 0.6.0 cannot change. It does refuse a log segment of a version
that it does not know, before it writes anything.

## Decision

1. **The log gets version 19, and 20 when encrypted.** The entries are the same
   as in 17 and 18. Only the byte in the segment header differs.
2. **An open starts such a segment before it changes an index file**, if the log
   has none. It is synced. A commit alone would also start one, but an open can
   replay an old log and save without a commit. The open does this after it read
   the log and the index files, so an open that fails on them changes nothing.
3. **A new directory gets no extra segment.** Its first commit starts one.
4. **A manifest of an unknown version stops the open.** So a later format change
   does not need this step again.

The wire format of replication does not change, because the entries do not.

## Alternatives rejected

- **A warning in the migration guide only.** The loss is silent, and a rollback
  after a bad deployment is the moment when nobody reads the guide.
- **Keep writing index format 4.** Then the text of old versions stays in memory,
  which ADR-0089 removed.

## Consequences

- The first open with 0.7.0 ends the way back to 0.6.0, also without a write.
  0.6.0 answers `Unsupported WAL version: 19 (max supported: 18)` and changes
  nothing.
- To go back, restore the copy from before the upgrade, or a `.albk` backup.
