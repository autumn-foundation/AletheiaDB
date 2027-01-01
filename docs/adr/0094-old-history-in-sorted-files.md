# ADR-0094: Old History Is Kept in Sorted Files

**Status:** Proposed
**Date:** 2026-12-29
**Deciders:** AletheiaDB Core Team
**Categories:** storage, durability, performance, api
**Related:** ADR-0025 (Redb, superseded for the database's cold tier), ADR-0089 (history flush), ADR-0091 (sorted files)

## Context

ADR-0089 moves old versions to a Redb file. A flush writes many versions one
time and never changes them. Redb is a B-tree: each batch writes to pages all
over the file. ADR-0091 brought sorted files, which fit a flush better: one batch
is one new file, and a merge in the background keeps the number of files small.

Measured with 1,584,000 small versions on 4 cores, two runs each. The Redb side
has the reuse of zstd contexts (PR 4291), which made it about four times as fast:

| | Redb | Sorted files |
|---|---|---|
| Flush everything | 24.5 s, 23.6 s | 20.9 s, 18.8 s |
| Flush 2,000 versions | 31 ms, 27 ms | 17 ms, 18 ms |
| Read a history of 100 versions, median | 2.9 ms, 4.6 ms | 2.3 ms, 2.4 ms |
| Open | 5.3 s, 5.4 s | 5.0 s, 5.3 s |
| Disk | 570 MB | 66 MB |

The records of this test compress well, so other data gains less disk space.

## Decision

1. **The cold tier of a database is a store of sorted files.** For the
   configured path `cold.redb` it is the directory `cold.redb.sorted`. The setting
   and its name stay.
2. **It is a store of its own**, not part of the index files. It works with
   `incremental_saves` on or off, and `cold_storage_path` can be on another disk
   than the index.
3. **A trait is between the tier and the store.** `ColdStore` is sealed.
   `RedbColdStorage` implements it too, for code that builds a tier itself.
4. **A batch is one file and one commit.** A version is two records: the version,
   and its link in the chain. The links are next to each other, so an open reads
   them without the content. A record with the totals is part of each batch.
5. **A Redb file is copied one time, at the open.** The copy goes to a directory
   with another name, its counts are compared with the Redb file, and then it is
   renamed. A crash before the rename starts the copy again at the next open.
   While a key change is unfinished, the open uses the Redb file as it is.
6. **The path `cold.redb` holds a short text**, also in a new database. An older
   AletheiaDB refuses it. Without it, that version would start with an empty
   history.
7. **Merges have their own rule here.** A version is written one time, so a merge
   frees no space. A file merges only when the newer ones hold 6 times as much.
   With the rule of the index files, a flush of 1,584 batches writes each version
   again 7 times; with this one it is 3 times. There are about 20 files, not 8.
8. **A key change rewrites all files as one commit.** Before, it was a series of
   batches with a cursor.

## Alternatives rejected

- **Copy in the background, and write to both stores until the copy ends.** The
  open would not wait. But no release moves history to Redb: 0.6.0 has the
  settings, and its worker does nothing. Only builds from trunk and code that
  drives `MigrationService` have such a file. This is not worth a second write
  path and its crash cases.
- **Put old versions in the files of the incremental save.** With both on, a
  version is written two times. One store would save that, but a database without
  incremental saves would still need the second one.
- **Remove Redb.** It is needed to read old files, and `RedbColdStorage` is public.

## Consequences

- The open after the upgrade takes longer one time when there is a Redb file: about
  11 s more for the test above. It also needs free disk space for the copy. The text
  replaces the Redb file only when the copy is complete.
- There is no way back to an older version after the copy. A backup (`.albk`) that
  the older version made still opens there.
- `TieredStorage::cold_storage()` returns `&dyn ColdStore`, so a caller needs the
  trait in scope.
- `RedbConfig` has no effect on a database. It is for code that builds a
  `RedbColdStorage`.
- The directory is part of the data. The index files do not have what it holds.
- A read opens a whole block of about 4 KB for one version. Versions that were
  written together are next to each other, so each store keeps the blocks that
  reads opened last, up to 1 MiB (`src/storage/sorted_files/cache.rs`). A key change
  drops them. Scans and merges do not use them.
