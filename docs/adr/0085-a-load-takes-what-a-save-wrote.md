# ADR-0085: A Load Takes What a Save Wrote

**Status:** Accepted
**Date:** 2026-12-26
**Deciders:** AletheiaDB Core Team
**Categories:** storage, durability
**Related:** ADR-0023 (index persistence layer), Issue #3724 (interner cap)

## Context

The loads of the files in a data directory had size limits, as protection
against a denial of service. The saves did not know these limits. So a store
that grew past one closed without an error and did not open again.

This happened to a store with 2 million records. Its string table was 271 MB,
and the limit was 256 MB. The load skipped the table, read the graph file
without it, and stopped with "Failed to resolve interned node label ... This
likely indicates data corruption". The files were intact.

The same mismatch was in every one of these limits:

| Limit on load | Value | Effect past it |
| --- | --- | --- |
| String table file | 256 MiB | The store does not open |
| String table count | 10,000,000, or the runtime cap | The store does not open |
| One string | 10 MiB | The store does not open |
| Version history file | 2 GiB | History is read from the WAL, if it still has it |
| Temporal adjacency file | 2 GiB | The index is built again |
| Graph file, compressed graph | 100 GiB, 16 GiB unpacked | As for the version history |
| Vector metadata and mappings | 1 GiB, 100,000,000 entries | The vector index is skipped |
| Manifest | 1 MiB | The manifest is ignored |
| WAL segment | 1 GiB | Replay fails, and the scan that seeds the LSN skips it |
| Subject keyring | 64 MiB | The store does not open |
| Constraint and vector sidecars | 64 MiB, 1 MiB | The constraints are set aside |
| Backup, unpacked | 5 GiB | The backup cannot be restored |

The runtime cap of 10,000,000 interned strings was a second trap. Property
values are interned when they are persisted, so a large store reached the cap
in its background save, and its index saves then stopped until a restart.

## Decision

1. A load has no limit on the size of a file that the database wrote, or on
   what the file holds. The magic bytes, the version, the CRC32 and the AEAD
   tag still guard it. Where a header gives a count, the count must match the
   size of the file.
2. `max_interned_strings` has no limit by default but the 32-bit ID space. It
   stays as an option for a deployment that wants a bound. It applies to new
   strings only, never to a load.
3. A limit on data belongs on the write that would add it, where the caller
   gets an error and the store stays usable. The WAL entry limit (64 MiB) and
   the vector dimension limit work that way and stay.

## Consequences

- A store that a limit locked out opens with this version. Nothing has to be
  repaired: the files are complete.
- Someone who can put a file in the data directory, or who gives an operator a
  crafted backup, can make a load use a lot of memory. The first could already
  delete the store. Restore only backups that you trust.
- A failed save of the string table is tried again before another index file is
  written, so no index file refers to strings that are not on disk.
