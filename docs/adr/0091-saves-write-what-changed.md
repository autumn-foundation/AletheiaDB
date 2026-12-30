# ADR-0091: Saves Write What Changed to Sorted Files

**Status:** Proposed
**Date:** 2026-12-29
**Deciders:** AletheiaDB Core Team
**Categories:** storage, durability, performance
**Related:** ADR-0089 (history flush), ADR-0090 (log retention), ADR-0020 (WAL)

## Context

An index save writes the whole current state and the whole history again. With
960,000 records, a save after 1,000 changes takes 4.8 s of CPU on our test
machine, the same as a save of everything. So saves are rare, and the log
between two saves is long.

## Decision

With `PersistenceConfig::incremental_saves`, a save writes only the records that
changed. The setting is off by default.

1. **Sorted, immutable files.** `indexes/sorted/` holds files of records in key
   order. A save adds one file. A manifest lists the live files, oldest first,
   and replacing it is the only commit. A newer file wins.
2. **They replace two files.** `graph/adjacency.idx` and `temporal/versions.idx`
   go away. The string table, the vector files and `manifest.idx` stay.
   `manifest.idx` still holds the LSN that recovery replays from, and is written
   after the sorted files. Files that are newer than this LSN are safe, because
   a replay is idempotent.
3. **The history says what changed.** Each write to a node or edge makes or
   closes a version. `HistoricalStorage` notes the ids of those versions. The
   save copies them, and their nodes and edges, under the lock, and converts the
   copy after it. A failed save keeps the list for the next one.
4. **A record needs no other file.** It carries the text of its string
   properties. Labels and property keys have a number and a record of their own.
5. **Merges run in the background.** They start at 8 small files, or when the
   small files reach a quarter of the first one. A merge drops only older copies
   of a record. It drops a deletion mark only when it includes the oldest file.
   `formal/verus/merge_rule.rs` proves that this changes no answer, and
   `cargo xtask verus` checks the proof.
6. **The setting switches at open.** After the load, the database writes the
   records in the other form, then removes the old form. A crash in between
   leaves both, and the sorted files win when they hold anything.
7. **A key change writes full files first.** Rotation, `enable_encryption` and
   `disable_encryption` know only those. The next open switches back.
8. **`manifest.idx` gets version 6** while sorted files are in use. A released
   version does not refuse such a directory: 0.6.0 prints a warning and opens
   with only what the log still has. When it then saves, the next open by a
   version that knows sorted files fails with an error, and mixes nothing.

A sorted file that is lost or damaged stops the open. The log no longer has what
the file holds, so an open without it would lose data without an error.

## Results

960,000 records (192,000 nodes, 768,000 edges), 4 cores, release build:

| | Full files | Sorted files |
|---|---|---|
| Save after 1,000 changes | 4.7 to 4.9 s | 12 to 15 ms |
| Save with nothing new | 4.7 to 5.1 s | about 1 ms |
| First save | 4.8 s | 4.0 s |
| Files on disk | 245 MB | 67 MB |
| Open | 6.3 to 6.8 s | 6.9 s |

## Alternatives rejected

- **redb for the current state.** One transaction for each 1,000 records was 17
  times slower to write, and 4 times larger, than sorted files.
- **A log of changes next to the full file.** Without merges it only grows, and
  each open reads all of it.
- **Names from the shared string table.** The sorted files and the table would
  then need one commit between them.

## Consequences

- A save can run often, so the log can be short. That is a later step.
- Backups, point-in-time restore and replica bootstrap keep their format.
- To go back to an older version of AletheiaDB, open the database once with the
  setting off.
- An open with `load_on_startup` off uses full files for that session.
