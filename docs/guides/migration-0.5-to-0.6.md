# Migrating from AletheiaDB 0.5.x to 0.6.0

This guide is for users upgrading to **0.6.0**. 0.5.0 was prepared but never
published, so most deployments come from **0.4.0**: read the
[0.4 → 0.5 guide](migration-0.4-to-0.5.md) first, then this one, and upgrade
from 0.4.0 to 0.6.0 in one step. If you run an edge build or a git checkout of
0.5.0, this guide is enough. The full list is in the
[0.6.0 section of the changelog](../../CHANGELOG.md#060---2026-12-23).

Upgrade soon if one of these applies to you:

- More than one process, or more than one handle, opens the same data
  directory (#4030: a committed write could be lost).
- You keep `.albk` backups of an encrypted database (they were plaintext).
- You run several tenants (a tenant's backup held other tenants' strings).
- You query with AQL patterns of more than one node (#3977, #4001).

---

## Before you upgrade (data safety)

**A 0.4.0 or 0.5.0 data directory opens in place.** 0.6.0 does not change the
WAL, index-persistence, cold-storage or replication formats. A directory that
0.6.0 wrote under the `default` crypto profile still opens in 0.4.0, so you can
go back.

Two things differ:

- The backup of an **encrypted** database is now `.albk` format 9. An older
  build refuses it as too new. A database without encryption still writes
  format 8.
- 0.6.0 creates a `writer.lock` file in the WAL directory and in the index
  persistence directory. An older build ignores it, so it does not protect
  against an older process that opens the same directory.

As with every upgrade, copy the data directory before the first 0.6.0 open.

---

## Upgrade checklist

1. Copy the data directory (and your latest `.albk` backup).
2. Bump the dependency: `aletheiadb = "0.6"`.
3. Find code that opens one data directory twice at the same time (see
   [One live handle](#one-live-handle-per-directory)).
4. Check AQL queries whose pattern has more than one node (see
   [Query semantics](#query-semantics)).
5. If you use encryption at rest, take new backups and destroy the old ones
   (see [Backups](#backups)).
6. If you build config structs with struct literals or match on error enums,
   read [Rust API changes](#rust-api-changes).
7. Python: `pip install --upgrade aletheiadatabase` (now 0.6.0).

---

## One live handle per directory

**Breaking:** every open takes an OS lock on the data directory. A second open,
from the same process or another, fails with `StorageError::DatabaseLocked`
(`FAILED_PRECONDITION`, not retriable). The message names the process that
holds it. The lock goes away when the handle is dropped or its process ends, so
a crash leaves nothing to clean up.

These setups used to open and now fail:

| Setup | Do this instead |
|---|---|
| A CLI command on the directory of a running server | Stop the server, or send the command to the daemon |
| Several `aletheia-mcp` processes on one directory | Run one [`aletheia-daemon`](daemon-mode.md) and connect to it |
| `db = AletheiaDB(...)` run twice in a notebook | `del db` first |
| A second handle that only reads | Read through the first handle, a replica, or a copy of the directory |
| A Rust test that reopens a directory while the first handle is alive | `drop(db)` before the second open |

A crash test that used `std::mem::forget(db)` keeps the lock. Call
`db.simulate_crash()` instead. A write transaction that outlives its handle
also keeps the lock until it is dropped.

See [ADR-0077](../adr/0077-single-writer-lock.md).

---

## An open that can now fail

If the persisted version history does not restore, the open fails. It used to
print a warning, open with part of the history, and write that part over the
file at the next persist (#4072). If you see this error, restore from a backup,
and keep the failing directory for diagnosis.

---

## Query semantics

**Breaking:** AQL reads the variable that you name. Before, it read the last
node of the pattern.

| AQL, on `MATCH (a:A)-[:E]->(b:B)` | Before | 0.6.0 |
|---|---|---|
| `WHERE a.x = 1` | tested `b.x` | tests `a.x` |
| `RETURN a` | returned `b` | returns `a` |
| `RETURN a, b` | returned `b` | returns a row with both |
| `ORDER BY a.x`, `COUNT(a.x)` | read `b.x` | read `a.x` |
| `RETURN COUNT(*)` | returned every matched node | returns one row with `count` |

If you relied on the old rows, name the last node.

These AQL queries returned wrong rows and are now errors:

- One condition that names two nodes, such as `a.x = 1 OR b.x = 2`, or a node
  of an earlier comma-separated pattern.
- `RETURN` or `ORDER BY` of an undeclared variable, or of a relationship in a
  multi-hop or variable-length pattern.
- `COUNT` of a literal, an undeclared variable or a relationship property.

**`AS OF` with one dimension** (`AS OF VALID_TIME` or `AS OF SYSTEM_TIME`
alone, `as_of_valid_time`, `as_of_transaction_time`) now applies to
relationships, lookups by node id and vector searches. They used to read the
current state. A vector search with it needs a temporal vector index.

---

## Server and tool results

- **HTTP `execute_query`, Python `execute_aql` and `execute_cypher`:** a
  computed row, such as `RETURN COUNT(*)`, has its values under `columns`, and
  a row with several variables has them under `bindings`. Such a row used to
  come back empty: `{"null": true}` over HTTP, `kind: "null"` in Python. In
  Python its `kind` is now `columns` or `bindings`, and `null` means only that
  an `OPTIONAL MATCH` found no match.
- **`aletheia-daemon` `/mcp`:** a failed tool call has `isError: true`. Tools
  list their real input schemas and take flat arguments. The old wrapped shape
  (`body`, `query`, `id`) still works.
- **`aletheia-daemon` reads apply the provenance filter** (`min_confidence`,
  `provenance_source` and others). They used to ignore it, so the same request
  can return fewer rows. An invalid filter is `INVALID_ARGUMENT`.
- **`lineage_upstream` / `lineage_downstream`** cap `limit` and `offset` at
  10,000.
- MCP node and edge bodies have a new `version_id` field.

---

## Backups

**Breaking:** the backup of an encrypted database is sealed with its key. The
keyless `AletheiaDB::restore` and `restore_to_data_dir` answer
`BackupError::EncryptedArtifact`. Use `restore_encrypted` or
`restore_to_data_dir_encrypted`, or give `aletheia restore` a `--key-file` or
`--env-var`. See [backup-restore.md](backup-restore.md).

Backups that an earlier version took are still plaintext. Replace them and
destroy the old copies. Also take a new backup of each tenant if you gave one
to anybody outside your operator team.

---

## Provenance chain

`verify_chain` and `aletheia verify` now check the end of each version's
validity. A chain that an earlier version sealed, and that holds a future-dated
retraction, reports that version as broken. Check that the retraction is real,
then rebuild the chain and export a new anchor. See
[provenance-hash-chain.md](provenance-hash-chain.md).

---

## Parquet import

**Breaking:** `nodes_from_parquet` and `edges_from_parquet` refuse a history
export. They used to load it as one entity for each row. Use
`Importer::history_from_parquet` or
`aletheia import --format parquet --mode history`. See
[parquet-import-export.md](parquet-import-export.md).

---

## Rust API changes

- `PersistenceConfig` has a new public field, `persist_on_shutdown` (default
  `true`). A struct literal must set it or end with `..Default::default()`.
- `BackupError` has the new variants `EncryptedArtifact` and
  `DecryptionFailed`, and `StorageError` has `DatabaseLocked`.
- `QueryOp`, `UnaryOp` and `PhysicalOp` have a new `Variables` variant. An
  exhaustive `match` on any of these enums needs a new arm.
- `MAX_DOWNSTREAM_PER_VERSION` is gone from `preview_retraction` and
  `confidence_tripwire` (experimental, `semantic-reasoning`).
- `QueryRow::path` stays empty unless the query uses `with_provenance()`, a
  temporal align, or an edge variable.

---

## Known issues

These are in 0.4.0 too:

- `aletheia verify` can report tampering on an untouched database when its
  creates were rebuilt from the WAL (#4143). This needs the provenance chain,
  and a point-in-time restore, no index persistence, or
  `persist_on_shutdown = false`.
- Wrong rows, with no error: SQL `MATCH` with a condition on any node but the
  last (#4146), a leading Cypher `OPTIONAL MATCH` with `AS OF` or `BETWEEN`
  (#4148), and relationship patterns under `BETWEEN` (#4149).
- The MCP `query` tool drops the node when `RETURN` also has a vector score
  alias (#4147). `RETURN d ORDER BY vector.cosine(...)` returns both.
- One transaction holds at most about 1,022 writes with the default WAL
  configuration (#4106). Raise `stripe_capacity` or split the batch.

---

## SDKs

- **Python:** `aletheiadatabase` 0.6.0 follows the crate version. See
  [Server and tool results](#server-and-tool-results) for the new row keys.
- **TypeScript:** the 0.2.x SDK works unchanged against a 0.6.0 server; see
  [COMPATIBILITY.md](../../clients/typescript/COMPATIBILITY.md).
