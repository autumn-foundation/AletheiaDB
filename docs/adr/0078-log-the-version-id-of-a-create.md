# ADR-0078: Log the Version Id of a Create in the WAL

**Status:** Accepted
**Date:** 2026-12-23
**Deciders:** AletheiaDB Core Team
**Categories:** wal, durability, distributed
**Related:** Issue #4143, Issue #3406, Issue #4072, ADR-0057, ADR-0059

## Context

A write response gives the client a `version_id`. Lineage (`derived_from`) and
the provenance chain refer to a fact by it. The WAL logged this id for updates,
and since Issue #3406 for deletes and retractions, but not for creates.

Replay therefore made an id for each create, from a counter. The result was
equal to the live id only if no id was skipped and transactions committed in the
order in which they took their ids. A refused write skips an id, and two writer
threads are enough to change the order. After a crash, a point-in-time restore
or on a replica, a create could then have another id. `aletheia verify` reported
tampering on an untouched database, and a saved `version_id` named no fact or
the wrong one.

## Decision

1. **`CreateNode` and `CreateEdge` log their version id**, as 8 bytes after the
   entity id. Replay uses it. If history already holds the id for another
   version, or the segment has none, replay makes a new id, as before.
2. **The segment version is 17 for plaintext and 18 for encrypted segments.**
   Version 15 is free, but a 0.4.0 build says "max supported: 16", so 17 gives
   a clear error there. Version 18 has the 9-byte header of version 16.
3. **Older segments stay readable.** The writer never appends to one: it starts
   a new segment.
4. **Replication protocol version 3 sends the id.** Both sides use the lower of
   their versions. A peer on version 2 gets, or sends, the old layout.

## Alternatives considered

- **Take version ids at commit, in commit order.** Then replay could count them
  again. It breaks as soon as a commit fails after it took its ids, and a
  transaction could not report an id before its commit.
- **Put the id in an existing field**, so that 0.4.0 could still read the
  segment. Every candidate (the provenance, a reserved property) shows up as
  user data in the older build.
- **Read the ids back from the provenance chain.** The chain is off by default,
  and it is derived from history, not the source of it.

## Consequences

### Positive

- A `version_id` is stable across a crash, a restore and a replica.
- The provenance chain verifies after replay.

### Negative

- **No downgrade.** A 0.4.0 or 0.5.0 build refuses the directory after this
  build has written to it. It refuses at open and changes nothing.
- Each create costs 8 more bytes in the WAL.
- Creates in segments of an older build have no id, so they can still get a new
  one each time they replay.

### Neutral

- Structural versions (ADR-0061) still have no logged id. The chain does not
  cover them, and node and edge bodies report the write that they restate.
