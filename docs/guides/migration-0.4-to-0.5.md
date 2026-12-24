# Migrating from AletheiaDB 0.4.x to 0.5.0

This guide is for users upgrading a working **0.4.0** deployment to **0.5.0**.
The changes that can affect you are listed below. The full list is in the
[0.5.0 section of the changelog](../../CHANGELOG.md#050---2026-12-23).

Upgrade soon if one of these applies to you:

- You use index persistence: on 0.4.0 a string property can come back as
  another string after a restart that follows a kill (#4021).
- More than one process, or more than one handle, opens the same data
  directory: a committed write could be lost (#4030).
- You keep `.albk` backups of an encrypted database: they were plaintext.
- You run several tenants: a tenant's backup held other tenants' strings.
- You query with AQL patterns of more than one node (#3977, #4001).

---

## Before you upgrade (data safety)

**A 0.4.0 data directory opens in place**, also after a crash. You do not need
to drain the WAL first.

**You cannot go back after the first write.** 0.5.0 writes WAL segments of
version 17 (18 when encrypted), which log the version id of each new node and
edge (#4143). 0.4.0 refuses such a directory at open
(`Unsupported WAL version: 17`) and changes nothing in it. A copy that you made
before the upgrade is the only way back.

**If you use the provenance chain with index persistence, close 0.4.0 cleanly
before the upgrade.** Creates that 0.4.0 left in the WAL have no logged version
id. Replay can give them another one, and `aletheia verify` then reports
tampering that did not happen. A clean close stores the ids. Without index
persistence the ids are not stored, so older creates stay affected. See
[provenance-hash-chain.md](provenance-hash-chain.md).

Primary and replicas can be upgraded in any order. Until both run 0.5.0, a
create can have another `version_id` on the replica.

Other changes on disk:

- The backup of an **encrypted** database is now `.albk` format 9, which 0.4.0
  refuses. A database without encryption still writes format 8.
- 0.5.0 creates a `writer.lock` file in the WAL directory and in the index
  persistence directory. 0.4.0 ignores it, so it does not protect against a
  0.4.0 process that opens the same directory.
- Each index directory keeps an append-only string table, and every index file
  stores positions in it.
- Under `cnsa2`, a **new** provenance hash chain uses SHA-384 (store format 2)
  and a **new** encrypted database uses HKDF-SHA384 (recorded in
  `{persistence.data_dir}/key_derivation.state`). Existing chains and databases
  keep their algorithms.

The index-persistence and cold-storage formats have the same versions as in
0.4.0.

As with every upgrade, copy the data directory before the first 0.5.0 open.

---

## Upgrade checklist

1. Close 0.4.0 cleanly, and copy the data directory (and your latest `.albk`
   backup).
2. Bump the dependency: `aletheiadb = "0.5"`.
3. Find code that opens one data directory twice at the same time (see
   [One live handle](#one-live-handle-per-directory)).
4. Check `WHERE` clauses that compare floats with `=`, `<>` or `IN`, and AQL
   queries whose pattern has more than one node (see
   [Query semantics](#query-semantics)).
5. If you use encryption at rest, take new backups and destroy the old ones
   (see [Backups](#backups)).
6. If you verify audit exports outside this crate, or pin
   `AuditPublicKey` hex strings, read [Audit exports](#audit-exports).
7. If you export history to Parquet or import it, read
   [History export](#history-export) and [Parquet import](#parquet-import).
8. If you build config structs with struct literals, match on error enums, or
   use the provenance chain or key derivation from Rust, read
   [Rust API changes](#rust-api-changes).
9. Python: `pip install --upgrade aletheiadatabase` (now 0.5.0).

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

**Breaking:** float `=`, `<>` and `IN` in AQL, single-pattern Cypher and SQL
`WHERE` now use IEEE 754 equality, as openCypher, multi-pattern Cypher and the
label + equality scan already did. 0.4.0 used an absolute `f64::EPSILON`
tolerance, so whether a row matched could depend on the query plan.

| Predicate | 0.4.0 | 0.5.0 |
|---|---|---|
| `1e-300 = 2e-300` | **true** | false |
| `x = Infinity` where `x` is `Infinity` | **false** | true |
| `NaN = NaN` | false | false |
| `-0.0 = 0.0` | true | true |

If you relied on the tolerance, compare a range:

```text
WHERE n.x >= 0.299999 AND n.x <= 0.300001
```

Other query changes that need no action:

- AQL `AS OF` and `BETWEEN` accept ISO 8601 and bare-date literals.
- Cypher reads float literals with an exponent (`1e-300`, `6.022E23`).
- `AS OF` / `BETWEEN` queries with a property-equality `WHERE` now match the
  properties each node had at that time, not its current properties. They
  scan node history, so they can be slower than in 0.4.0.
- `AS OF` traversals follow edges that were deleted after the `AS OF` time.
- Cypher inline relationship properties (`-[:R {w: 1}]->`) constrain the
  relationship, not the node the traversal reached.

### AQL variables and one-dimension `AS OF`

**Breaking:** AQL reads the variable that you name. Before, it read the last
node of the pattern.

| AQL, on `MATCH (a:A)-[:E]->(b:B)` | Before | 0.5.0 |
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

## Write and authorization changes

These calls succeeded in 0.4.0 and are refused in 0.5.0:

- **MCP writes with a JSON object property value** (`create_node`,
  `update_node`, `create_edge`, `update_edge`, `create_node_with_embedding`,
  `apply_batch`). 0.4.0 dropped the value and reported success. 0.5.0 refuses
  the call with `INVALID_ARGUMENT` and names the key in `details.key`. The
  message changes from `Invalid properties: …` to `Invalid property '<key>': …`.
- **HTTP `find_node` with an array or object property filter.** 0.4.0 skipped
  the filter and returned unfiltered rows. 0.5.0 returns `400
  INVALID_ARGUMENT`.
- **The read-only `query` tool with a Cypher write** for a `reader` key, such
  as `MATCH (n) WHERE n.flag DELETE n`.
- **`aletheia-daemon` write and admin routes on a replica**, such as
  `POST /constraints/unique` or `POST /admin/keys`. They answer
  `FAILED_PRECONDITION` with `details.reason: "read_only_replica"`.
  `POST /admin/promote` and `GET /admin/keys` stay open. In Rust,
  `unique_constraint(..).enable()` and `disable_unique_constraint` return
  `TransactionError::ReadOnlyReplica` on a replica.
- **Tenant MCP writes past a tenant quota.** Quotas are checked at commit.
- **A query past its deadline** now stops. A per-call `limits.timeout_ms`
  above the engine's `query_timeout` is refused like any over-ceiling
  override.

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
- **An MCP tool that takes no `as_of_valid_time` / `as_of_transaction_time`
  refuses them** with `INVALID_ARGUMENT` and names the tool to use. `get_node`,
  `list_nodes`, `find_similar`, `hybrid_query` and others used to ignore the key
  and answer with the current state. The daemon refuses them on every tool over
  `/mcp`, and on node, edge, vector, semantic and `query` reads over HTTP; its
  other HTTP routes still ignore the key (#4150). See
  [mcp-query-tool.md](mcp-query-tool.md).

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

## Audit exports

- **New artifacts are format 3.** Under `default` they are signed with
  `ed25519+ml-dsa-87` (both must verify); under `cnsa2` with `ml-dsa-87` alone
  and hashed with SHA-384. Format-2 (Ed25519) artifacts and attestations
  recorded before the upgrade still verify. A format-3 artifact needs a 0.5.0
  verifier (`aletheia audit-verify`, `AuditExport::verify_for_profile`).
- The audit seed file is unchanged: it keeps its Ed25519 key and derives the
  ML-DSA-87 key from it.
- `AuditPublicKey::to_hex` returns the Ed25519 key followed by the ML-DSA-87
  key (5248 hex characters). `from_hex` still accepts a 32-byte Ed25519 key.
  A trusted key anchors an artifact when every part it has is in the
  artifact's key.
- The default `audit-export` feature now builds aws-lc-rs (aws-lc-sys), so it
  needs a C compiler.

See [audit-export.md](audit-export.md).

---

## History export

`aletheia export --mode history` now writes the carry-forward slices that a
later `valid_time` update leaves (ADR-0061). The Parquet schema has a new
`structural` column, and `version` is null on those rows. The
`*_versions_exported` counts include them. To count each entity once for a
date, add `transaction_to IS NULL`, as the
[guide's query](parquet-import-export.md) now does.

---

## Parquet import

**Breaking:** `nodes_from_parquet` and `edges_from_parquet` refuse a history
export. They used to load it as one entity for each row. Use
`Importer::history_from_parquet` or
`aletheia import --format parquet --mode history`. See
[parquet-import-export.md](parquet-import-export.md).

---

## Rust API changes

- `EncryptionConfig` has a new public field, `key_derivation`. Code that
  builds it with a struct literal must set it; use
  `KeyDerivationAlgorithm::default()` or start from
  `EncryptionConfig::disabled()`.
- `KeyDerivation::new` takes the `KeyDerivationAlgorithm`.
- Provenance-chain digests are `ChainDigest` (32 or 48 bytes), not
  `[u8; 32]`. `version_leaf`, `tx_digest` and `genesis_digest` take a
  `ChainHashAlgorithm`, `from_hex` returns `Option<ChainDigest>`, and
  `ChainHead::genesis` and `ProvenanceChain::open` take the hash for a new
  chain. `ProvenanceChainStats` has `hash_algorithm`.
- `AuditVerification` has `signature_scheme` and `hash_digest`.
- `provenance_chain::from_hex_32` is gone; use `provenance_chain::from_hex`.
- `AuditError` (`SchemeNotPermitted`, `DigestNotPermitted`) and `CypherError`
  (`ResourceExhausted`) have new variants.
- `ErasureAttestation::signature` is a `Vec<u8>`, and the struct has a
  `scheme` field.
- `CacheMetrics` has a new public field, `partial_cache_hits`. Code that
  builds it with a struct literal must set it.
- `time::to_iso8601` returns RFC 3339 UTC with microseconds
  (`2021-01-01T00:00:00.123456Z`), not `SystemTime` debug text. This also
  changes the MCP `traverse` `as_of_*` fields and `list_changes` time ranges.
- `QueryBuilder` time-range methods no longer panic on an invalid range;
  `execute` returns `Error::Temporal`.
- `PersistenceConfig` has a new public field, `persist_on_shutdown` (default
  `true`). A struct literal must set it or end with `..Default::default()`.
- `BackupError` has the new variants `EncryptedArtifact` and
  `DecryptionFailed`, and `StorageError` has `DatabaseLocked`.
- `QueryOp`, `UnaryOp` and `PhysicalOp` have a new `Variables` variant. An
  exhaustive `match` on any of these enums needs a new arm.
- `QueryRow::path` stays empty unless the query uses `with_provenance()`, a
  temporal align, or an edge variable.
- `WalOperation::CreateNode` and `CreateEdge` have a new field,
  `version_id: Option<VersionId>`.

---

## New and opt-in

- `cnsa2` now allows encryption at rest and the provenance chain for **new**
  databases (HKDF-SHA384 and SHA-384). It still refuses an existing
  HKDF-SHA256 database or SHA-256 chain, ChaCha20-Poly1305, and the
  passphrase, KMS and Vault key providers. See
  [ADR-0073](../adr/0073-post-quantum-crypto-profile.md).
- Experimental lineage audits: `stale_premises`, `hidden_premises`
  (`semantic-temporal`), `attest_premises`, `preview_retraction`,
  `confidence_tripwire` (`semantic-reasoning`), and `explain_drift_alarm`
  (`semantic-temporal`).

---

## Known issues

These are in 0.4.0 too:

- Wrong rows, with no error: SQL `MATCH` with a condition on any node but the
  last (#4146), a leading Cypher `OPTIONAL MATCH` with `AS OF` or `BETWEEN`
  (#4148), and relationship patterns under `BETWEEN` (#4149).
- The MCP `query` tool drops the node when `RETURN` also has a vector score
  alias (#4147). `RETURN d ORDER BY vector.cosine(...)` returns both.
- One transaction holds at most about 1,022 writes with the default WAL
  configuration (#4106). Raise `stripe_capacity` or split the batch.
  Fixed after 0.5.0.

---

## SDKs

- **Python:** `aletheiadatabase` 0.5.0 follows the crate version. See
  [Server and tool results](#server-and-tool-results) for the new row
  keys. The `update_node` docstring now says it merges, as it always did.
- **TypeScript:** the package is `@aletheiadatabase/client` (0.2.1). The
  0.2.x SDK works unchanged against a 0.5.0 server; see
  [COMPATIBILITY.md](../../clients/typescript/COMPATIBILITY.md).
