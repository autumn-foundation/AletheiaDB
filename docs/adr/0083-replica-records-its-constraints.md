# ADR-0083: A Replica Records Its Unique Constraints With the Index Snapshot

**Status:** Accepted
**Date:** 2026-12-25
**Deciders:** AletheiaDB Core Team
**Categories:** replication, persistence, durability
**Related:** Issue #4160, Issue #4059 (constraints after promotion), Issue #3355
(replication)

## Context

A database recovers its unique constraints from its own WAL. Index snapshots do
not hold them. The replica applier does not write the local WAL, so this does
not work for a replica. A restarted replica resumes the stream at its manifest
LSN, after the declaration, and never sees the declaration again. A constraint
that the primary dropped comes back, because the bootstrap declared it in the
replica's WAL. After a promotion, the node accepts duplicates or refuses valid
writes.

## Decision

The applier writes the full constraint set to
`indexes/replicated_constraints.idx` before each index persist.

- **Order.** The file is written before any recorded LSN moves. So the set on
  disk holds every declare and drop below the manifest LSN. It can also hold
  later ones. The stream sends those again, and a second apply changes nothing.
  If the write fails, the persist fails and the applier tries again.
- **`local_lsn`.** The file holds the next LSN of the local WAL. At startup the
  set replaces what older local records declare. Local records at or after
  `local_lsn` are DDL that the node ran later as a writable database, and apply
  on top. So the file can never undo later DDL.
- **Promotion** writes the set to the local WAL, as before, and then deletes the
  file.
- **A file that is not readable stops the open.** The node would else accept
  duplicates with no sign of it.
- The file is an index file: it is encrypted and re-keyed with the others.

A replica also stops recording its local WAL position. The bootstrap appends
the snapshot's constraints to the local WAL, so that position can be ahead of
the applied LSN. Between `start_replication` and promotion, only the applier
moves the recorded LSN.

## Alternatives rejected

- **Log each record in the local WAL at the primary's LSN.** The local WAL would
  have gaps for all other records, and the replication feed must never serve
  such an entry to another replica at a wrong place.
- **A field in the manifest.** The manifest format is positional and shares its
  version number with every other index file, so all of them would need a
  migration.
- **Write the set for each database, not only for a replica.** A primary already
  has the records in its WAL. The set would also have to be captured at one
  instant with the applied watermark.

## Consequences

- One more small file write, with an fsync, for each replica persist.
- An older version ignores the file.
- A replica that restarted before this change has already lost its streamed
  constraints. It must be bootstrapped again.
