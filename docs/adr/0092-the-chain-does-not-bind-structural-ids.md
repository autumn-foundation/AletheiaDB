# ADR-0092: The Provenance Chain Does Not Bind the Ids of Structural Versions

**Status:** Accepted
**Date:** 2026-12-29
**Deciders:** AletheiaDB Core Team
**Categories:** storage, security, durability
**Related:** Issue #4292, Issue #4143, ADR-0057 (provenance chain), ADR-0061 (structural versions), ADR-0078 (create ids in the WAL)

## Context

An update keeps the earlier value in a *structural* version (ADR-0061), and the
new version links to it with `prev_version`. The leaf of the new version bound
that link as an id.

The WAL does not log structural ids. Replay makes them again from its own
counter, and the result is equal to the live id only in simple cases. A batch
takes the ids of all its operations first and the structural ids at the commit,
but replay takes each structural id directly after its operation. Concurrent
commits, and a history that replays over a loaded graph index, also change the
order. `aletheia verify` then reported tampering on a database that nobody had
touched.

## Decision

1. **The leaf binds the previous write.** When `prev_version` is a structural
   version, the leaf holds the id of the last write behind it and whether the
   link goes to a carry-forward version or to a re-asserted head. The WAL logs
   the ids of all writes, so replay cannot change the leaf. A link to a write is
   encoded as before, so most leaves do not change.
2. **Old leaves stay valid.** Verification also accepts a leaf of the old form.
   If the stored structural id does not match, it tries the 1024 ids that follow
   the write that made the version, which is where the live id was. The hash
   covers all other fields, so a match proves them as before.
3. **The chain format version is 3 (SHA-256) or 4 (SHA-384).** An old chain gets
   it with its first new record. Older builds refuse such a chain at open. They
   would report the new leaves as tampering.

The content of a structural version was never in a leaf. Verification derives it
from the sealed writes and compares (`src/db/chain/coverage.rs`). Thus the id
was the only thing that the leaf added. The kind of link is bound because
`coverage` accepts an update without a carry-forward version: builds before
ADR-0061 wrote those.

## Alternatives considered

- **Log the structural ids in the WAL.** This changes the WAL format, the
  replication protocol and the write path of every database, for a feature that
  is off by default. Databases with an existing log would keep the problem.
- **Make the structural id from the id of its write.** Replay of an existing log
  would then make other ids than the live path did, and chains that verify today
  would fail.
- **Leave old chains as they are**, and tell users to start a new one. That
  discards the evidence in the old chain and its exported anchors.

## Consequences

### Positive

- An untouched database verifies after a clean close, a crash and a restore.
- A chain rebuilt from the WAL has the same head digest as the live one, so
  exported anchors stay valid.
- Chains from 0.6.0 and older that failed for this reason verify again.

### Negative

- **No downgrade with the chain on** after this build has sealed a transaction.
  The older build refuses to open the database. Move the chain directory aside to
  open it.
- An old leaf whose live id was not in the range that verification tries still
  fails: for example an update in a transaction of more than about 1024
  operations.
- If a power loss removes chain records of an older build that an anchor covers,
  this build seals those transactions again with new leaves, and the anchor does
  not match.
