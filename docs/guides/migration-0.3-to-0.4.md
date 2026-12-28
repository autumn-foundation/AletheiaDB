# Migrating from AletheiaDB 0.3.x to 0.4.0

This guide is for users upgrading a working **0.3.0** deployment to **0.4.0**.
0.4.0 is mostly bug fixes. Upgrade soon if you use AS OF (time-travel)
traversals: on 0.3.0 they return no edges for anything written before the last
restart. The changes that can affect you are listed below. The full list is in
the [0.4.0 section of the changelog](../../CHANGELOG.md#040---2026-12-06).

---

## Before you upgrade (data safety)

**A 0.3.0 data directory opens in place.** 0.4.0 does not change the WAL
segment version or op tags, the index-persistence manifest, the cold-storage
format, the `.albk` backup format (still v8), or the replication protocol
(still version 2). You do not need to drain the WAL first, and replicas and
primary can be upgraded in either order.

The temporal adjacency index (AS OF traversals) is rebuilt from the stored
edge versions at open, so edges written under 0.3.0 show up in AS OF results
again after the upgrade. Nothing has to be re-imported.

The temporal vector index now writes a spill file under
`{persistence.data_dir}/temporal_vector_spill`. It is scratch data: history
stays the source of truth, and the file is rebuilt when it is missing. See
[ADR-0072](../adr/0072-temporal-vector-snapshot-tiers.md).

As with every upgrade, copy the data directory before the first 0.4.0 open. A
test opens a directory that the published 0.3.0 wrote
(`tests/integration/release_compat.rs`).

---

## Upgrade checklist

1. Copy the data directory (and your latest `.albk` backup).
2. Bump the dependency: `aletheiadb = "0.4"`.
3. Check your `WHERE` clauses for `<>`, `NOT ... =` and `NOT ... IN` on
   properties that some nodes lack (see [Query semantics](#query-semantics)).
4. If you call `AletheiaDB::with_config`, read
   [Constructor changes](#constructor-changes).
5. Python: `pip install --upgrade aletheiadatabase` (now 0.4.0).

---

## Query semantics

**Breaking:** `WHERE` in AQL, single-pattern Cypher and SQL now uses openCypher
three-valued (Kleene) logic, as multi-pattern Cypher already did. A missing or
null property is null, every comparison on null is null, and a row is kept
only when the whole predicate is true.

| Predicate, on a node without `k` | 0.3.0 | 0.4.0 |
|---|---|---|
| `n.k = 1` | no match | no match |
| `n.k <> 1` | **match** | no match |
| `NOT n.k = 1` | **match** | no match |
| `NOT n.k IN [1, 2]` | **match** | no match |
| `n.k IS NULL` | match (AQL missed stored nulls; SQL missed absent keys) | match |

A range or string comparison between values with no order (a string against a
number) is now null rather than false, so `NOT` no longer turns it into a
match. Range comparisons between an integer and a float now compare
numerically, and between strings lexicographically, in every language.

To keep the old result, say so:

```text
WHERE n.k <> 1 OR n.k IS NULL
```

The full rules are in
[query-language-design.md](../query-language-design.md).

---

## Constructor changes

- **`AletheiaDB::with_config` is ephemeral**, like `AletheiaDB::new`. Its WAL
  lives in a temporary directory that is removed on drop. In 0.3.0 it wrote
  to the relative `./aletheiadb/wal`, shared by every caller in the same
  working directory. To keep data, use `AletheiaDB::open`,
  `with_full_config`, or `with_unified_config` with an explicit `wal_dir`.
  To read data that 0.3.0 left in `./aletheiadb/wal`, open it once with:

  ```rust
  use aletheiadb::{AletheiaDB, WalConfigBuilder};

  let wal = WalConfigBuilder::new().wal_dir("aletheiadb/wal").build();
  let db = AletheiaDB::with_wal_config(wal)?;
  ```

- **`AletheiaDB::with_wal_config` and `with_full_config` replay an existing
  WAL.** In 0.3.0 they started empty on a WAL directory that already held
  entries, reused its ids, and the next recovering open dropped those writes.
  If you relied on them starting empty, point them at an empty directory.

---

## Other behavior changes

- **Snapshot isolation is stricter.** A read-modify-write that raced another
  commit could lose an update; it now fails with a conflict, as
  first-committer-wins requires. The error is
  `TransactionError::SerializationFailure` (code `CONFLICT`, retriable), so
  retry loops that already handle it need no change.
- **`WriteTransaction::get_node` / `get_edge`** return the snapshot version of
  an entity another transaction updated since the snapshot, as
  `ReadTransaction` does. They used to return `NotFound`.
- **Cypher accepts negative number literals** (`WHERE n.k = -1`,
  `SET n.k = -1`).
- **`crypto_profile = "cnsa2"`** now also refuses `enable_encryption` and
  `rotate_index_keys` with a non-CNSA configuration, as open does.

---

## New and opt-in

- `crypto_profile` config (`"default"` or `"cnsa2"`). `default` changes
  nothing. See [ADR-0073](../adr/0073-post-quantum-crypto-profile.md).
- `pq-tls` feature: post-quantum TLS for the Vault client, the MCP daemon
  relay, the sharding RPC client, and replication with `[replication.tls]`.
- Temporal vector snapshot tiers: configure with
  `VectorIndexConfig::temporal_tiers`.

---

## SDKs

- **Python:** `aletheiadatabase` 0.4.0 follows the crate version. No API
  change.
- **TypeScript:** the package is `@aletheiadatabase/client` (0.2.1). The
  0.2.x SDK works unchanged against a 0.4.0 server.
