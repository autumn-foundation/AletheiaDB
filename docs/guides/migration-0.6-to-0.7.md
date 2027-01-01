# Migrating from AletheiaDB 0.6.x to 0.7.0

This guide is for users upgrading a working **0.6.0** deployment to **0.7.0**.
The changes that can affect you are listed below. The full list is in the
[0.7.0 section of the changelog](../../CHANGELOG.md#070---2026-12-30).

Upgrade soon if one of these applies to you. The first one is in every earlier
release:

- **More than about 640 MB of log can come between two index saves**, or index
  persistence is off. The log deleted old segments without a check that a save
  holds their data. A crash then lost the oldest commits with no error. Without
  index persistence, a clean close lost them too.
- You use unique constraints and changed the encryption key, or the log got long.
  The next open lost the constraints.
- You ran `enable_encryption` and later rotated the key. The next open could not
  decrypt the data. [ENCRYPTION.md](../ENCRYPTION.md#keys-rotate--master-key-rotation)
  has the way to open such a database.
- An encrypted data directory moves between x86_64 and ARM, or can be opened with
  a wrong key. The open could return an empty database with no error.
- You use crypto-shred. A write could store the data of an erased subject in
  clear.

---

## Before you upgrade (data safety)

**A 0.6.0 data directory opens in place**, also after a crash.

**You cannot go back after the first open**, even if that open writes nothing.
0.6.0 then refuses the directory and changes nothing in it:

```text
Unsupported WAL version: 19 (max supported: 18)
```

The refusal is on purpose. The index files have a new format, and 0.6.0 ignores
files that it cannot read. It would open with a part of the data and save that
over the rest ([ADR-0095](../adr/0095-older-builds-refuse-newer-index-files.md)).

So copy the data directory while 0.6.0 is closed, before the first 0.7.0 open.
If `cold_storage_path` is outside it, copy that file too.
With the copy you can go back to the state from before the upgrade. To take newer
data along, make a backup with 0.7.0 (`aletheia backup`). 0.6.0 can restore it to
a new directory. A backup holds no property index definitions.

---

## Upgrade checklist

1. If you have replicas, or a job that copies the log, set `segments_to_retain`.
   See [Log retention](#log-retention).
2. If cold storage is on, decide on `auto_flush`. See
   [History on disk](#history-on-disk).
3. Check that the log has room to grow between saves. See
   [Log retention](#log-retention).
4. Close 0.6.0 cleanly, and copy the data directory.
5. Bump the dependency: `aletheiadb = "0.7"`.
6. Check MCP and HTTP clients for extra arguments. See
   [Server and tool results](#server-and-tool-results).
7. If you use `ShardedVectorIndex`, read [Vector search](#vector-search).
8. After the first open, compare `list_unique_constraints()` with what you
   expect, and declare again what an earlier version lost.
9. After the next restart, look for revoked keys in `GET /admin/keys` if a revoke
   ever answered `500`. Revoke them again.
10. If you build config, request or index structs by hand, read
    [Rust API changes](#rust-api-changes).
11. Python: `pip install --upgrade aletheiadatabase` (now 0.7.0).
12. TypeScript: `npm install @aletheiadatabase/client@0.3`. See [SDKs](#sdks).

---

## Log retention

**`segments_to_retain` is 2 by default.** It was 10. Each index save now deletes
the log segments that it covers, except the last `segments_to_retain`.

| You have | With the default |
|---|---|
| Replicas | A replica that misses more than about 128 MB of log needs a new bootstrap. |
| A job that copies the log for point-in-time restore | The job must run before the segments go. |
| Neither | Nothing to do. Recovery does not need these segments. |

Set the number on the primary to cover your longest outage or the time between
two copies. A segment has 64 MB by default:

```toml
[wal]
segments_to_retain = 10
```

**The log can also be larger than before.** It keeps every segment that no index
save holds yet. Without index persistence, it keeps everything. See
[WAL.md](../WAL.md).

---

## History on disk

**A database with cold storage on now moves old versions to disk.** The settings
`migration_age_threshold` and `max_hot_versions` had no effect in 0.6.0, and all
history stayed in memory. Queries give the same answers. A read of an old version
can need the disk.

- To keep history in memory, set `auto_flush = false` in `[historical]`.
- The old versions go to sorted files in the directory with `.sorted` added to
  `cold_storage_path`, such as `cold.redb.sorted/`
  ([ADR-0094](../adr/0094-old-history-in-sorted-files.md)). A short text replaces
  the file `cold.redb` at the first open. Keep both, and add the directory to a job
  that copies the file.
- 0.6.0 moved no history to `cold.redb`, so there is nothing to copy. If your code
  ran a `MigrationService`, or you used a trunk build, the first open copies the
  file one time. That took 11 s more for 1.6 million small versions, and it needs
  free disk space for the copy.
- `RedbConfig` has no effect on a database now. It is for code that builds a
  `RedbColdStorage` itself.
- Without cold storage nothing changes.
- An open with a bad cold storage setting (no path, or a zero batch size, interval
  or `max_hot_versions`) is now an error that names the setting.

See the [tiered-storage guide](tiered-storage-guide.md).

---

## Commit latency

**A group commit waits up to 1 ms for others.** The default was 10 ms, or 2 ms for
a config file with no durability setting. A commit is as durable as before. One
writer went from 97 to 823 commits per second in our test. The costs are more
fsyncs and more idle CPU with many open databases. A config that sets
`max_delay_ms` keeps its value. Set 10 to get the old wait. See
[WAL.md](../WAL.md#choosing-max_delay_ms).

---

## Server and tool results

**Breaking:** MCP and `aletheia-daemon` refuse an argument that a write does not
take. They ignored it and reported success. This applies to `create_node`,
`update_node`, `create_edge`, `update_edge`, the embedding writes, `retract_node`,
`retract_edge`, `delete_node`, `delete_edge`, `delete_node_cascade` and the
operations of `apply_batch`:

```text
INVALID_ARGUMENT, details.reason: "unknown_argument"
```

A client that used `valid_from` or `valid_to` in place of `valid_time` recorded
the wrong time in 0.6.0. Check the facts that it wrote.

**HTTP `execute_query` and `bulk_execute_query`** (#4262):

- A result that the row cap cut has `truncated: true`, or is a `413` under the
  `Reject` policy. It had no sign before.
- `max_result_rows` above 10,000 works, up to the ceiling of the operator.
- In `bulk_execute_query` the cap applies to the rows of each statement.

**Writes through the daemon record the API key** in `provenance.principal`.
Versions that 0.6.0 stored stay without it.

---

## Queries

These gave wrong answers or errors before. No query needs a change:

- A query that reaches a deleted node returns the live rows (#4263). It failed.
- SQL `FROM edges` applies `FOR SYSTEM_TIME` and `FOR VALID_TIME` (#4261). It
  returned the edges of now. A `SYSTEM_TIME BETWEEN` range on `edges` is refused.
- MCP `traverse` returns every node within `depth` hops (#4247). It could miss
  nodes at a depth of 3 or more.

---

## Vector search

- **`ShardedVectorIndex` files have new names**, `<path>.shard_N.usearch`. A saved
  index of one shard still loads. An index of more shards lost its mappings when
  0.6.0 saved it, and is refused in most cases. Build it again.
- A search near a past time on a store with more than 4,096 vectors scans the
  snapshot, with exact results, and builds an HNSW after 64 searches. The top 10
  can differ where the HNSW missed a hit. `exact_search_limit = 0` builds one at
  the first search.

---

## Provenance chain

`aletheia verify` and `verify_chain` no longer report tampering after a restart
that replayed a batch (#4292). Chains of older versions that failed for this
reason pass again.

---

## Replicas

The replication protocol is the same as in 0.6.0, so a primary and a replica can
have different versions while you upgrade. Upgrade the replicas first: once a
primary runs 0.7.0, it keeps less log for a replica that is down.

---

## Rust API changes

- `PersistenceConfig` has a new field, `incremental_saves`. Use
  `..Default::default()` in a literal.
- `RetractNodeRequest` and `RetractEdgeRequest` have a new field, `provenance`.
- `GraphIndexData`, `GraphIndexDelta` and `TemporalIndexData` have a new field,
  `texts`. To restore a property map from one of them, use
  `restore_property_map_from`.
- `VersionHashInput` of the provenance chain has a new field, `restated_prev`.
- `PhysicalOp` has new variants: `TemporalEdgeScan`, `PropertyValuesScan` and
  `PatternEndScan`.
- `FastHashMap` and `FastHashSet` in `core::version` use another hasher type,
  `DenseIdHasher`.
- `TieredStorage::cold_storage()` returns `&dyn ColdStore`. Import
  `aletheiadb::storage::cold_store::ColdStore` to call its methods.
- `HalfLifeOptions` (experimental) has a new field, `scope`, and `with_options` on
  the half-life query types is no longer a `const fn`.
- `IndexPersistenceManager` and `CheckpointManager` are no longer `UnwindSafe`.

---

## New and opt-in

- **Incremental index saves**: `incremental_saves = true` in `[persistence]`. A
  save writes only what changed. After 1,000 changes to 960,000 records it takes
  12 to 15 ms, not 4.8 s. The next open converts the files, both ways. See
  [CONFIGURATION.md](../CONFIGURATION.md#index-persistence-configuration).
- `flush_history()`, `flush_history_with()` and `history_flush_stats()`.
- `provenance` on retractions, over MCP, HTTP and the TypeScript client.
- Property indexes answer `IN` lists, `OR` of equalities, and patterns that filter
  on a later node. See [property-indexes.md](property-indexes.md).
- Experimental: `knock_ons`, `loose_ends` and `volatility_shift`.

---

## Known issues

- After a crash, or a close with `persist_on_shutdown = false`, `find_similar` can
  miss an embedding or use an old one (#4303). This needs a background save that
  wrote the graph but not yet the vector index. `rebuild_vector_index` repairs
  it. 0.6.0 has this too.
- `backup()` fails after an update that changed fewer than half of the elements of
  a vector ("VectorDelta::Sparse found"). 0.6.0 has this too. Copy the closed
  data directory instead.
- `.albk` backups do not have the property index definitions, and replication
  does not send them. Create the indexes again after a restore or on a replica.
- SQL `SELECT COUNT(*)` without `MATCH` returns the rows, not a count.
- In a debug build, a query with a very large maximum depth, such as
  `[:KNOWS*1..1000000]`, can panic in the planner. Release builds answer it.

---

## SDKs

- **Python:** `aletheiadatabase` 0.7.0 follows the crate version.
- **TypeScript:** `@aletheiadatabase/client` 0.3.0 corrects the response types of
  ten methods (#4288). **Breaking for typed code:** requests and values are the
  same, but code that used the old types no longer compiles. It read `undefined`
  before. 0.2.1 still works against a 0.7.0 server. See
  [COMPATIBILITY.md](../../clients/typescript/COMPATIBILITY.md).
