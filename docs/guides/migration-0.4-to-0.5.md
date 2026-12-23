# Migrating from AletheiaDB 0.4.x to 0.5.0

> 0.5.0 was never published. Its changes ship in 0.6.0: read this guide, then
> the [0.5 → 0.6 guide](migration-0.5-to-0.6.md), and upgrade to 0.6.0.

This guide is for users upgrading a working **0.4.0** deployment to **0.5.0**.
Upgrade soon if you use index persistence: on 0.4.0 a string property can come
back as another string after a restart that follows a kill (#4021). The changes
that can affect you are listed below. The full list is in the
[0.5.0 section of the changelog](../../CHANGELOG.md#050---2026-12-14).

---

## Before you upgrade (data safety)

**A 0.4.0 data directory opens in place.** 0.5.0 does not change the WAL
segment version or op tags, the index-persistence manifest or file formats,
the cold-storage format, the `.albk` backup format (still v8), or the
replication protocol. You do not need to drain the WAL first, and replicas and
primary can be upgraded in either order.

Each index directory now keeps an append-only string table, and every index
file stores positions in it. The interner file keeps its format, so a 0.4.0
build can still read a directory that 0.5.0 saved.

Under the `default` crypto profile, 0.5.0 writes exactly what 0.4.0 wrote, so
you can go back to 0.4.0 if you need to. Under `cnsa2`, a **new** provenance
hash chain (SHA-384, store format 2) or a **new** encrypted database
(HKDF-SHA384, recorded in `{persistence.data_dir}/key_derivation.state`)
cannot be read by 0.4.0. Existing chains and databases keep their algorithms.

As with every upgrade, copy the data directory before the first 0.5.0 open.

---

## Upgrade checklist

1. Copy the data directory (and your latest `.albk` backup).
2. Bump the dependency: `aletheiadb = "0.5"`.
3. Check `WHERE` clauses that compare floats with `=`, `<>` or `IN` (see
   [Query semantics](#query-semantics)).
4. If you verify audit exports outside this crate, or pin
   `AuditPublicKey` hex strings, read [Audit exports](#audit-exports).
5. If you read `aletheia export --mode history` Parquet files, read
   [History export](#history-export).
6. If you use the provenance chain, encryption key derivation or
   `CacheMetrics` from Rust, read [Rust API changes](#rust-api-changes).
7. Python: `pip install --upgrade aletheiadatabase` (now 0.5.0).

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

## SDKs

- **Python:** `aletheiadatabase` 0.5.0 follows the crate version. No API
  change. The `update_node` docstring now says it merges, as it always did.
- **TypeScript:** the package is `@aletheiadatabase/client` (0.2.1). The
  0.2.x SDK works unchanged against a 0.5.0 server; see
  [COMPATIBILITY.md](../../clients/typescript/COMPATIBILITY.md).
