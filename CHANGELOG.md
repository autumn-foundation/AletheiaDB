# Changelog

All notable changes to AletheiaDB will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- A full index save runs about 12% fewer instructions on a database whose
  properties have much text. It hashed each text up to three times to store it
  once. The files do not change.
- **A similarity search in a small namespace, or for a rare label, no longer reads
  the whole vector index.** `find_similar` with a `namespace`, `hybrid_query` with
  a `filter_label`, and the `find_similar_*scoped` functions asked the index for
  more and more nodes until enough of them were in the scope. When the scope is
  small they now score its nodes one by one. The cost follows the size of the
  namespace, not of the store, and the hits are exact. Scores can differ in the
  last digits (under 1e-6). Quantized indexes, and metrics other than cosine,
  Euclidean and dot product, work as before.
- **Reads of old history from disk do less work.** The cold tier and the
  incremental index files keep the 4 KB blocks that reads opened last, up to 1 MiB
  for each store. A read of a version near the last one does not check, decrypt
  and decompress the same block again. A checkout of an old revision executes
  72% to 74% fewer instructions.
### Added

- Knock-ons suggest the new value (experimental, `semantic-temporal`). `KnockOn` has a
  `suggestion`: the new value of the node that changed, or the value that most of the
  other linked nodes took. Each rule is tested on the past changes first, and
  `KnockOnPair` reports how often it was right (`copied`, `agreed`).
- Surprising changes (experimental, `semantic-temporal`):
  `AletheiaDB::surprising_changes(&SurpriseQuery)` answers "what changed while I
  was away that I should not just believe?". It lists the values that were replaced
  much sooner than earlier values of the same property, with the chance of that and
  the two writes to look at. See the
  [guide](docs/guides/knowledge-half-life.md#surprising-changes-what-changed-that-i-should-not-just-believe).

### Fixed

- `knock_ons`, `loose_ends`, `nowcast` and `volatility_shift` report that they read
  history on disk (`coverage.cold_migrated_included`). They do so since 0.7.0, and still
  said that they did not.
- The Linux download of the `aletheia` CLI starts on Ubuntu 24.04 and on other
  systems with glibc 2.39 or newer. The downloads of 0.5.0, 0.6.0 and 0.7.0 need
  glibc 2.43. The Docker image, the crate and the Python wheels do not have this
  problem.

## [0.7.0] - 2026-12-30

This release fixes a loss of committed data that every earlier version has, makes
index saves short enough that they no longer stop commits, and moves old history
from memory to disk. It has breaking changes, below, so under 0.x SemVer it is a
minor bump. MSRV is unchanged: Rust 1.92 for the root crate, Rust 1.97 for
`http-server` and `aletheia-server`.

**Upgrading from 0.6.x?** Read the [0.6 → 0.7 migration guide](docs/guides/migration-0.6-to-0.7.md).
In short:

- **Upgrade soon.** The log of 0.6.0 and earlier deletes old segments without a
  check that an index save holds their data. A crash after more than about 640 MB
  of log since the last save loses the oldest commits.
- **There is no way back after the first open.** A 0.6.0 data directory opens in
  place, and 0.6.0 then refuses it. Copy the directory before you upgrade.
- **Set `segments_to_retain` if you have replicas or archive the log.** The
  default is 2 now, not 10.
- **With cold storage on, history moves to disk by itself.** Set
  `auto_flush = false` to keep it in memory.
- **A durable commit waits up to 1 ms for others, not 10 ms.** One writer is about
  8 times as fast, and there are more fsyncs.
- **MCP and the daemon refuse unknown arguments** on writes, retractions and
  deletes. They ignored them before.
- **HTTP row caps apply to `execute_query` and `bulk_execute_query` as
  configured**, and a cut result says `truncated: true`.
- **The TypeScript SDK is 0.3.0**, with corrected response types.
- Rust API: `PersistenceConfig`, `RetractNodeRequest`, `RetractEdgeRequest` and the
  index file structs have new fields, `PhysicalOp` has new variants, and
  `TieredStorage::cold_storage()` returns `&dyn ColdStore`.

Highlights:

- **Incremental index saves** (opt-in): a save after 1,000 changes to 960,000
  records takes 12 to 15 ms, not 4.8 s.
- **Saves no longer stop commits**, and an idle database writes nothing.
- **History on disk**: 400,000 versions took 533 MB of memory after a restart, and
  take 132 MB with cold storage on.
- **Property indexes answer `IN` lists**, `OR` of equalities, and patterns that
  filter on a later node.
- **Three experimental analyses**: knock-ons, loose ends and volatility shift.

Known issues:

- After a crash, or a close with `persist_on_shutdown = false`, `find_similar` can
  miss an embedding, or use an old one, if a background save wrote the graph but
  not yet the vector index (#4303). `rebuild_vector_index` repairs it. 0.6.0 has
  this too.
- `backup()` fails after an update that changed fewer than half of the elements of
  a vector ("VectorDelta::Sparse found"). 0.6.0 has this too.
- Property index definitions are not in `.albk` backups and are not replicated.
  Create the indexes again after a restore or on a replica.
- SQL `SELECT COUNT(*)` without `MATCH` returns the rows, not a count.
- In a debug build, a query with a very large maximum depth, such as
  `[:KNOWS*1..1000000]`, can panic in the planner. Release builds answer it.

### Added

- Half-life reads in a namespace scope (experimental, `semantic-temporal`):
  `HalfLifeOptions::with_scope(NamespaceScope)` keeps `knowledge_half_life`,
  `fact_freshness`, `staleness_inventory`, `recheck_schedule`, `nowcast`,
  `volatility_shift`, `loose_ends` and `knock_ons` to the namespaces an agent may
  see. Records out of scope are not listed, teach nothing, and do not use up the
  entity cap. The default is still every namespace. In code: a struct literal of
  `HalfLifeOptions` needs the new `scope` field, and `with_options` on the query
  types is no longer a `const fn`.
- Knock-ons (experimental, `semantic-temporal`):
  `AletheiaDB::knock_ons(&KnockOnQuery)` answers "this node changed, so which
  linked ones should have changed too?". It learns which properties follow each
  other across an edge type, and lists the nodes that were linked at the time,
  still are, and did not follow: the people whose office is still in Munich after
  their company moved to Berlin. Read-only.
- **`PersistenceConfig::incremental_saves`: a save writes only what changed**
  ([ADR-0091](docs/adr/0091-saves-write-what-changed.md)). After 1,000 changes
  in a database of 960,000 records, a save takes 12 to 15 ms and not 4.8 s. The
  records go to sorted files in `indexes/sorted/`, and the background worker
  merges these. The setting is off by default. The next open after a change of
  it converts the files, both ways.
- Loose ends (experimental, `semantic-temporal`):
  `AletheiaDB::loose_ends(&LooseEndsQuery)` answers "this fact changed, so which
  others should have changed with it?". It learns from the history of a label or
  edge type which properties change together, and lists the ones left behind: the
  work email still on record after the employer changed. Read-only.
- Volatility shift (experimental, `semantic-temporal`):
  `AletheiaDB::volatility_shift(&VolatilityShiftQuery)` answers "is this kind of
  fact changing faster than it used to?". It cuts valid time at a date you give,
  compares facts of equal age on the two sides (log-rank test), and says
  `Faster`, `Slower`, `NotShown` or `InsufficientData`, with the rate ratio and
  the half-life on each side. Read-only.
- **Old history can move from memory to disk.** With cold storage on, a
  background flush moves old versions of nodes and edges to the cold tier by
  age, by number of versions, or by memory use. `flush_history()` and
  `flush_history_with(&HistoryFlushOptions)` do it on demand, and
  `history_flush_stats()` reports it. New `HistoricalConfig` settings:
  `auto_flush`, `flush_interval`, `flush_batch_size`, `max_hot_history_bytes`,
  and `enable_cold_storage_in(data_dir)`. The current version of each node and
  edge stays in memory, and every query gives the same answer before and after a
  flush. See [ADR-0089](docs/adr/0089-history-flush-to-cold-tier.md) and the
  [tiered-storage guide](docs/guides/tiered-storage-guide.md).
- `retract_node` and `retract_edge` take an optional `provenance` over MCP, the
  daemon and the TypeScript client (Issue #4265). It records who said that the
  fact ended, on the retraction and on each co-retracted edge. In Rust,
  `RetractNodeRequest` and `RetractEdgeRequest` have a new field, `provenance`.

### Changed

- The `sharding-rpc` feature no longer needs the OpenSSL headers to build. It
  pulled in `native-tls`, which no code used: its TLS is rustls (ADR-0073).
- **Old history on disk is in sorted files, not in a Redb file**
  ([ADR-0094](docs/adr/0094-old-history-in-sorted-files.md)). They are in the
  directory with `.sorted` added to `cold_storage_path`. In our test with 1.6
  million small versions they took 66 MB, and Redb took 570 MB. A flush of
  2,000 versions took 18 ms, and 27 ms or more with Redb. **The first open
  replaces the Redb file.** 0.6.0 moved no history to it, so this is quick. A
  file with history, from a trunk build or from code that ran a
  `MigrationService`, is copied one time, which takes longer and needs disk space
  for the copy.
- Rust API: `TieredStorage::cold_storage()` returns `&dyn ColdStore`. Import
  `aletheiadb::storage::cold_store::ColdStore` to call its methods.
  `RedbColdStorage` is still there for code that builds a tier itself.
- An index save makes about a quarter fewer heap allocations on a database whose
  facts change. It built a property map for each changed version in memory, only
  to copy it to the file data. The files do not change. Backups and checkpoints
  use the same code.
- **An older version refuses a data directory that this version opened**
  ([ADR-0095](docs/adr/0095-older-builds-refuse-newer-index-files.md)). 0.6.0
  ignores index files that it cannot read. It would open with only what the log
  still has, and save that over the rest. The first open with this version now
  writes a log segment that 0.6.0 refuses with `Unsupported WAL version: 19`. In
  the same way, this version refuses index files of a later one.
- **`POST /query` answers with half the work.** Every node read and every query
  row was copied into a JSON tree on one thread, then printed and dropped on
  another. The response now prints straight from what the database returned. An
  application session of seven requests runs 52% fewer instructions and makes
  75% fewer allocations. The responses are unchanged.
- **The log gets smaller after each index save, and `segments_to_retain` is 2 by
  default** (it was 10). Old log segments went only when a new segment started,
  and at least 640 MB of them stayed. Now each save deletes what it covers, and
  the next open has less to read. **Set `segments_to_retain` before you upgrade if
  you have replicas or a job that copies the log** for point-in-time restore: with
  the new default, a replica that misses more than about 128 MB of log needs a new
  bootstrap, and the copy job must run before the segments go
  ([ADR-0093](docs/adr/0093-the-log-shrinks-after-each-save.md)).
- A property index now answers a list of values: `n.email IN ['a', 'b']`, and an
  `OR` of equalities on one property. Such a query read every node of the label
  before. `EXPLAIN` shows the scan as `PropertyValuesScan`. The rows and their
  order do not change. This applies to AQL, Cypher (also to the first node of a
  pattern with several variables), SQL and the query builder, with both kinds of
  index. See `docs/guides/property-indexes.md`.
- A pattern can now start from the index of a later node:
  `MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE c.name = 'X'` read every
  `Person` before. It now reads the index on `(Company, name)` and the incoming
  edges of that company. `EXPLAIN` shows the scan as `PatternEndScan`. The rows
  and their order do not change. This applies to AQL, Cypher (also to a pattern
  with several variables, which has no `EXPLAIN`) and the query builder. See
  `docs/guides/property-indexes.md`.
- **Writes stay fast as the database and its hubs grow** (Issue #4290). The
  delete of a node with its edges read the whole edge list of the node for each
  edge. Also, a write could compare its new version id with hundreds of stored
  ids: with 440,000 nodes and 120,000 edges, an update of a node took 2 to 3
  times as long as before the edges were there. Both costs are gone. In Rust,
  `FastHashMap` and `FastHashSet` in `core::version` have a new hasher type,
  `DenseIdHasher`.
- Moving history to the cold tier takes about a tenth of the CPU instructions,
  and a read of an old version from disk about two thirds. Each record set up a
  new zstd context, which cost much more than the compression.
- **MCP and daemon: a create or update refuses an argument it does not take.**
  `create_node`, `update_node`, `create_edge`, `update_edge`, the two embedding
  writes, and the create and update operations of `apply_batch` dropped such an
  argument and reported success. A `valid_from` in place of `valid_time` recorded
  the fact as true from now on. They now answer `INVALID_ARGUMENT` with
  `details.reason: "unknown_argument"` and the accepted names, and write nothing.
  A client that sends extra keys on these calls must drop them. The Rust API and
  reads are unchanged.
- **MCP and daemon: the retract and delete tools refuse an argument they do not
  take** (Issue #4265). `retract_node` with `valid_to` in place of `valid_time`
  ended the fact now, and a second call could not correct the date.
  `retract_node`, `retract_edge`, `delete_node`, `delete_edge`,
  `delete_node_cascade` and the delete operations of `apply_batch` now answer
  `INVALID_ARGUMENT` with `details.reason: "unknown_argument"`, and write
  nothing. A client that sends extra keys on these calls must drop them.
- **A question about the past no longer builds an index to answer once.** On a
  store with more than 4,096 vectors, the first as-of vector search near a past
  time built an HNSW of that time. The search now scans the snapshot, with exact
  results, and builds the HNSW after 64 searches of the same group of snapshots.
  On 8,000 documents, 25 past-time searches run 98% fewer instructions. The top
  10 can differ from before where the HNSW missed a hit.
  `exact_search_limit = 0` still builds at the first search.
- **A database with cold storage on now moves history to disk after the
  upgrade.** Before, `migration_age_threshold` and `max_hot_versions` had no
  effect, and all history stayed in memory. Set `auto_flush = false` to keep
  that.
- **Index files have a new format (5).** They carry the text of string properties.
  Before, that text went in the string table of the process and stayed in memory
  until the end, also for old versions on disk. In our test with 400,000
  versions, memory after a restart went from 533 MB without cold storage to
  132 MB with it. Older files load.
- **A durable commit waits up to 1 ms for others, not 10 ms** (Issue #4267). This
  is the default of `AletheiaDB::open`, `ALETHEIADB_DATA_DIR`, tenants and
  restore. A config file with no durability setting waited 2 ms, and now also
  waits 1 ms. A commit is as durable as before. In our test, one writer went from
  97 to 823 commits per second and 64 writers from 6,107 to 40,309. The costs: up
  to 8.5 times as many fsyncs under load, more idle CPU with many open databases
  (50 use 12.6% of a core, before 4.1%), and at 256 writers a p99 up to 1.4 times
  higher. A config that sets `max_delay_ms` keeps its value; set 10 to get the
  old wait. See [WAL.md](docs/WAL.md#choosing-max_delay_ms).
- `GraphIndexData`, `GraphIndexDelta` and `TemporalIndexData` have a new field
  `texts`. To restore a property map from one of them, use
  `restore_property_map_from`.
- Opening a database with a bad cold storage setting (no path, or a zero batch
  size, interval or `max_hot_versions`) is an error that names the setting.
- Half-life, counterfactual, belief revision, lineage and per-label extent reads
  include history in the cold tier. They left it out before.

### Fixed

- TypeScript SDK: the README's Quickstart runs as written. It named port 8080,
  and the server listens on 1963. It did not say how to start a server, or that
  the Docker image runs one without these routes. The point-in-time block read
  nodes before they existed, and four more blocks used undefined names. The
  examples now create the data that they read. `just onramp-typescript` runs the
  README and the examples against a real server, and CI does so too.
- **A revoke of an API key that failed to save can be sent again.** When the key
  file could not be written (a full disk), `POST /admin/keys/revoke` answered
  `500` and the key stopped working, as documented. But the repeated revoke
  answered `404` and wrote nothing, so the key came back at the next restart. It
  now writes the file. If a revoke answered `500` on an earlier version, look for
  the key in `GET /admin/keys` after the next restart, and revoke it again.
- **The daemon records which API key made a write.** `aletheia-daemon` checked
  the key and then stored the version without `provenance.principal`, on every
  write route and `/mcp` write tool, so history and a signed audit export could
  not say who made a change. Creates, updates, deletes and retracts now carry
  the key's name, as on the stdio MCP server. Versions already stored stay
  without one.
- `apply_batch` records the caller on the nodes and edges that it deletes. No
  MCP server did.
- **Vector index: a process that died during a save no longer blocks the
  index.** The save writes the usearch file, then the id mappings. A process
  that died between the two left vectors that no node owns. Then
  `rebuild_vector_index` failed on every open with "the vector operation is not
  valid", because usearch refused a key that it already held. The open now
  skips such an index with a warning, as it does for a corrupted file, and
  `rebuild_vector_index` builds it again from the nodes.
- **`ShardedVectorIndex`: a save keeps the mappings of each shard.** All shards
  wrote one mappings file, so a loaded index named the wrong nodes. The shard
  files are now `<path>.shard_N.usearch`. An index of one shard that an earlier
  version saved still loads. An index of more shards is refused in most cases,
  because its mappings are lost: build it again.
- CI: the nightly workflow runs its tests. The nightly-Rust job filled the
  runner disk while it compiled, and the Miri job stopped at its first test but
  reported success. Miri now checks the WAL ring buffer and the vector
  serialization, and fails when it finds a problem.
- **A database opens after `enable_encryption` and a later key rotation.** The
  rotation did not record the new key in `encryption.state`, so the next open
  used the old key and could not decrypt the data. The same was true for a
  database restored from an encrypted backup. To open a database that already has
  this problem, see
  [`keys rotate`](docs/ENCRYPTION.md#keys-rotate--master-key-rotation).
- After a key rotation, the running database uses the new key for a second
  rotation, for `disable_encryption`, and for a new crypto-shred subject. It used
  the old key until a reopen, so the data of such a subject was unreadable after
  the reopen.
- A key rotation that stopped after it re-encrypted the WAL or cold storage, and
  before its end, is finished by the next open. That open could not decrypt cold
  storage, or could give new writes LSNs that were already in use.
- **The write-ahead log no longer deletes commits that no index save holds.** It
  kept the last `segments_to_retain` segments (10 of 64 MB by default) and deleted
  older ones without that check. A crash after more than about 640 MB of log since
  the last save lost the oldest commits, with no error. A database without index
  persistence lost them also at a clean close. Every release since 0.1.0 has this
  problem. The log now keeps a segment until a save holds its data, so it can need
  more disk space between saves. Without index persistence it keeps everything
  ([ADR-0090](docs/adr/0090-the-log-keeps-what-no-snapshot-holds.md)).
- **Unique constraints stay after a key change and in a long log.**
  `enable_encryption`, `rotate_index_keys` and `disable_encryption` lost every
  unique constraint at the next open, and so did the deletion of old log segments.
  If you used one of these with an earlier version, compare
  `list_unique_constraints()` with what you expect.
- A background index save no longer passes a commit that is durable but not yet in
  memory. A crash at that moment lost the commit.
- **Background index saves no longer stop commits.** The history save held the
  history lock while it converted every version, for seconds on a large database.
  Background, shutdown and replica saves now copy the state first and convert the
  copy with no lock held, as `persist_indexes()` does.
- **A save with nothing new to write is skipped.** The background saves run on a
  timer too, and wrote every index file again on an idle database. So did each
  close, also after an open that wrote nothing or just after `persist_indexes()`.
- **`aletheia verify` no longer reports tampering on a database that nobody
  changed.** With the provenance chain on, a batch that updated a node and wrote
  something else made `verify_chain` fail after a restart. The chain bound an
  internal version id that the log does not hold. Chains of older versions that
  failed for this reason pass again. See
  [ADR-0092](docs/adr/0092-the-chain-does-not-bind-structural-ids.md).
- Two index saves at the same time no longer mix. A slow background save could put
  its older file over the file of a later `persist_indexes()`, and a crash then
  lost the commits between them.
- **An `AS OF` read no longer answers from an edited file while
  `aletheia verify` passes.** An open kept entries of
  `temporal_adjacency/adjacency.idx` that no edge version backs. So a person who
  could write to the data directory could add an edge to `AS OF` traversals, and
  the provenance chain did not report it. An open now builds that index from the
  versions. Verification also compares the links of the cold tier, from which an
  open fills the temporal indexes, with the versions they stand for.
- **Crypto-shred: a write no longer stores an erased subject's data in clear.**
  A new value for a designated property of an erased subject was refused only
  while some other subject was active. With none, the write stored the value in
  clear, and any reader got it. It is now always refused
  (`FAILED_PRECONDITION`).
- **Crypto-shred: an update no longer makes sealed properties unreadable.** An
  update of one property of a designated node or edge sealed the values of the
  others again, and a read then returned bytes, not the value. A sealed value
  now stays as it is. Values that an earlier version sealed several times are
  readable again.
- Crypto-shred: an update of a property outside the designation works after the
  erasure. It was refused while another subject was active.
- Crypto-shred: a retry of `erase_subject` after a failed save of the keyring
  returned a signed attestation while the key was still on disk. It now finishes
  the erasure first.
- MCP `traverse` returns every node within `depth` hops (Issue #4247). At a
  depth of 3 or more it could miss nodes, with `has_more: false`: a node that
  the walk first reached at the depth limit was not followed again from a
  shorter path. On a dense graph most reads lost nodes. This affected current,
  `as_of_*` and cursor reads. A read with a narrowing `namespace` was right.
- **An encrypted database no longer opens empty with the wrong key or cipher**
  (Issue #4272). With `algorithm = "auto"`, a data directory that moved between
  x86_64 and ARM was read with the wrong cipher, and open could return an empty
  database with no error. `auto` now uses the cipher that the files were written
  with. If the key or a named cipher cannot read the files, open fails with an
  encryption error and changes no index file.
- **A power loss no longer undoes a finished write by dropping its directory
  entry** (Issue #4055). A rewrite of the provenance chain log, the chain head
  checkpoint and a saved sparse vector index fsynced the file but not the
  directory after the rename. A new WAL segment, a new shard commit log and a
  new chain log had the same gap, so on some file systems a power loss could
  drop the whole file, with acknowledged commits in it.
- `find_similar` and `find_similar_in` accept any `k` (Issue #4260).
  `usize::MAX` panicked in a debug build. It now returns every match, up to the
  cap of 100,000. The same fault is fixed in as-of vector search,
  `traverse_and_rank`, `collect_node_id_page`, `GestaltMatcher::find_matches`
  and `Hindsight::find_similar`.
- **HTTP `execute_query` and `bulk_execute_query` say when they drop rows**
  (Issue #4262). Both stopped at 10,000 rows without `truncated: true`, and
  ignored a higher `max_result_rows`. A cut result now has the flag, or is a
  `413` under the `Reject` policy, and an override up to the operator ceiling
  works. In `bulk_execute_query` the cap now applies to the rows of each
  statement, and a cut statement has its own `truncated: true`; before, a low cap
  dropped whole statements. A cap above 20,000 also raises the total row budget
  of the request. With `QueryLimitsConfig::disabled()` both return every row.
- The cold tier stored some versions with a loss: the logical part of a
  timestamp, changes of vectors, nested arrays, and sparse vectors in arrays.
- `list_changes` over cold history could leave out a change at a page border when
  a carried-over slice was at the same place.
- After `disable_encryption`, versions in the cold tier could not be read until
  the next open.
- Many distinct string values no longer fill the string table and stop the
  background save of the indexes.
- **SQL `FROM edges` honours its time clause** (Issue #4261). `FOR SYSTEM_TIME`
  and `FOR VALID_TIME` had no effect on `edges`: the query returned the edges of
  now, without an error. It now returns the edges of that time, and `WHERE` and
  `ORDER BY` read the properties they had then. A `SYSTEM_TIME BETWEEN` range is
  refused, as on `nodes`. `PhysicalOp` has a new variant, `TemporalEdgeScan`.
- **TypeScript SDK: ten methods declare the response that the server sends**
  (Issue #4288). `getNodeAtTime` and the other five point-in-time reads,
  `getNodeHistory`, `getEdgeHistory`, `query` and `hybridQuery` declared a shape
  that no server sends, so strict-mode code compiled and then read `undefined`.
  Only the types change, not the requests or the values. This breaks code that
  used the old types: see
  [`COMPATIBILITY.md`](clients/typescript/COMPATIBILITY.md#response-types-corrected-after-021).
- An open with cold storage no longer decodes every version on disk, and the
  cache of the cold tier is 64 MB. It could grow to 1 GB.
- **Listing a rare label in a namespace no longer reads the whole namespace.**
  `list_nodes_scoped` with a label, and so MCP `list_nodes` without a
  `namespace`, tested every node of the namespace. It now reads the label index
  when that is cheaper. On 10,000 nodes, a page of a label that 1% of them have
  runs 81% fewer instructions. The results are the same.
- **A deleted node no longer fails every query that reaches it** (Issue #4263). A
  plain `delete_node` or `bulk_delete_nodes` keeps the edges of the node. A
  current-state hop over such an edge failed the whole query with "Node not
  found", and HTTP `find_neighbors` answered 500. Both now leave the deleted node
  out and return the live ones, as `AS OF` now did. A variable-length hop no
  longer goes through a deleted node, now or at a past time. `SemanticPathfinder`
  and the navigator, synapse, janus, telepathy and gestalt searches
  follow the same rule.

## [0.6.0] - 2026-12-27

This release fixes queries that returned wrong rows without an error, and makes
large queries, restarts and the MCP tools faster. The main fixes: a data
directory past an old size limit did not open again, SQL and vector searches
ignored the table, label or index that the query named, labels after the first
node of a pattern were ignored, and `ORDER BY` on an alias kept insertion order.
It has breaking changes, below, so under 0.x SemVer it is a minor bump. MSRV is
unchanged: Rust 1.92 for the root crate, Rust 1.97 for `http-server` and
`aletheia-server`.

**Upgrading from 0.5.x?** Read the [0.5 → 0.6 migration guide](docs/guides/migration-0.5-to-0.6.md).
In short:

- A 0.5.0 data directory opens in place, and 0.5.0 can open it again as long as
  the store is below the old size limits.
- **An integer and a float compare by value** in `WHERE`: `n.x = 30` matches a
  stored `30.0`.
- **A single hop gives one row per matching edge.** Use `DISTINCT` for one row
  per node.
- **Every label in a pattern counts**, and SQL labels keep their case:
  `FROM Person` no longer reads `person`.
- **`ORDER BY` sorts by what a `RETURN` alias names.** A name that is neither an
  alias nor a variable is an error.
- **Vector searches use the metric and the property of the index** that the
  query reads. A Haversine, Hamming, Tanimoto or custom index needs a metric in
  the query to rank rows.
- **`hybrid_query` applies every argument**, and refuses one that has no effect.
- **The CLI graph verbs need a database.** They exit 1 without
  `ALETHEIADB_DATA_DIR` or `ALETHEIADB_CONFIG`.
- **Replicas that restarted on 0.5.0 or earlier must be bootstrapped again** if
  the primary has unique constraints.
- Rust API: `ValueKey`, `Predicate`, `QueryOp` and the plan enums have new
  variants, vector metrics are `Option`, `QueryRow` and `PropertyIndexInfo` have
  new fields, and the `MAX_*` size constants are gone.

Highlights:

- **Ordered property indexes.** An index can answer ranges, `STARTS WITH` and
  `ORDER BY ... LIMIT`. Index definitions survive a restart, and MCP and HTTP
  can manage them ([guide](docs/guides/property-indexes.md)).
- **A large query uses all cores**, with the same rows in the same order.
- **Cursors for the MCP `query` tool**, cheap deep pages, and `parallel: N` to
  read one large scan in several pages at the same time.
- **No size limit on load.** A store that 0.5.0 could not open again opens.
- **No cap on the writes of one transaction** from the WAL ring (#4106).
- **Six experimental analyses**: nowcast, recheck schedule, source track record,
  verification priority, breaking sets and decision review.

Known issues:

- Property index definitions are not in `.albk` backups and are not replicated.
  Create the indexes again after a restore or on a replica.
- SQL `SELECT COUNT(*)` without `MATCH` returns the rows, not a count.
- In a debug build, a query with a very large maximum depth, such as
  `[:KNOWS*1..1000000]`, can panic in the planner. Release builds answer it.

### Security

- **Security (provenance hash chain):** `verify_chain` now fails when the files
  on disk were edited where no sealed leaf looks. Before, three kinds of edit
  changed what the database answers and still verified as `PASS`: a forged
  version dated before the chain head, a changed carry-forward version (what
  the database answers for a valid time before the latest update), and a
  changed current-state copy (what `get_node`, listings and traversals
  answer). Verification now derives that state from the sealed versions and
  compares. A chain created by an earlier release can name a genuine version
  as never sealed: check it, then start a new chain
  ([guide](docs/guides/provenance-hash-chain.md#v1-limitations)).
- **Stored text can no longer pass for the audit report.** `aletheia
  audit-render` and `audit-verify` printed labels, property keys, string values
  and provenance text raw. A `writer` could store a value with newlines that
  read as another version with another principal, or a terminal escape that hid
  lines. An artifact from a third party could do the same in the error of
  `audit-verify`. String values are now escaped, and other text is quoted
  unless it is a plain name (letters, digits and `_-.:/@+`). The artifact
  format is unchanged.
- **`audit-verify` rejects a field added inside a property value or a scope
  entry.** The guide promised it for all JSON fields.
- A read tool no longer adds its caller-supplied label to the process-global
  string interner. `list_nodes` with a label filter (MCP, the daemon's
  `GET /nodes` and `/mcp`) interned the label, and so did the vector search
  label filter (`find_similar_*_with_label`). The interner never evicts, so a
  reader holding only a read credential could grow it without bound — now that
  the interner is uncapped by default, that is unbounded process memory from
  read requests; with a configured `max_interned_strings` bound it instead
  fills the bound and blocks every writer's next new label. These read paths
  now resolve the label with `get_id` (a label no node carries matches
  nothing), like every other read, and never intern.
- An AQL `WINDOW` query is now bounded by the query limits. The temporal-window
  operator allocates one accumulator per (window × aggregate) before it reads
  any stored data; only the window count was capped (`MAX_WINDOWS`), so a short
  query naming many aggregates over a wide, fine-grained range asked for
  hundreds of megabytes over an empty database. The converter now caps the
  window × aggregate product at `MAX_WINDOWS` and refuses an over-cap query with
  `INVALID_ARGUMENT`, allocating nothing. The `WINDOW` and `ALIGN` drains also
  poll the query deadline while they hold the `historical` read lock, so a
  timed-out query stops and releases the lock instead of running its whole grid
  under a detached worker and starving writers. Reachable from the `query` MCP
  tool, the daemon `POST /query`, and the Rust query API by any key that may
  read (`tests/warden_window_limits.rs`).

### Added

- **Ordered property indexes.**
  `db.property_index("Person", "age").ordered().enable()` makes an index that
  answers `<`, `<=`, `>`, `>=`, `STARTS WITH` and `ORDER BY ... LIMIT`, and `=`.
  On 100,000 nodes, a range that keeps 100 of them goes from 13.8 ms to 25 µs,
  and a top 10 from 16.2 ms to 23 µs. AQL, SQL, Cypher and the query builder
  use it for reads of the current state (ADR-0088).
- **Property indexes survive a restart.** The database saves which indexes
  exist and builds them again at open.
- MCP tools `enable_property_index`, `drop_property_index` and
  `list_property_indexes`, and the daemon routes `/property/indexes` and
  `/property/indexes/drop`. Only the Rust API could create an index before.
- The MCP `query` tool takes `use_cursor` and `cursor` for unsorted AQL and
  Cypher results. All pages read one snapshot. `ORDER BY`, `DISTINCT`,
  aggregates and vector ranking return `unsupported_construct` (Issue #3360,
  ADR-0084).
- MCP cursor pages start at the last id of the page before, so a deep page
  costs about as much as an early one. `list_nodes` and `find_nodes_at_time`
  cursors also continue past the 50,000-candidate cap; a page that reaches it
  can be short and still carry a `cursor` (Issue #3360).
- `parallel: N` on the MCP and HTTP tools `query`, `list_nodes` and
  `find_nodes_at_time` splits one large scan into up to 64 cursors that clients
  read at the same time. They share one snapshot and together return every row
  exactly once. The TypeScript client has the option too (ADR-0086).
- AQL `RANK BY SIMILARITY TO <embedding> USING <metric>`, and
  `RankBySimilarityBuilder::metric`.
- `SimilarityQuery::property`, `AletheiaDB::find_similar_in_scoped`,
  `AletheiaDB::find_similar_by_embedding_in_scoped`, and
  `HighlanderDetector::find_duplicates_in` choose the vector index to search by
  property name. The Python `find_similar` and `find_similar_by_vector` take
  `property=`. (#4117)
- `QueryBuilder::distinct()` keeps one row per entity.
- Nowcast (experimental, `semantic-temporal`):
  `AletheiaDB::nowcast(&NowcastQuery)` answers "how many facts began last week,
  counting those nobody has recorded yet?". It learns how late a kind of fact is
  recorded from the gap between valid and transaction time, corrects a recent
  count for the facts still on their way, and tells when the window will have
  settled. An as-of time in the past gives the answer as it read then.
  Read-only.
- Recheck schedule (experimental, `semantic-temporal`):
  `AletheiaDB::recheck_schedule(&RecheckQuery)` answers "which facts should I
  check again, and when?". Each fact of a cohort is dated by when the
  probability that it is still true, given when it was last confirmed, falls to
  a floor. Writing a value again confirms it and moves its date. A future
  as-of time forecasts what will be overdue. Read-only.
- Source track record (experimental, `semantic-temporal`):
  `AletheiaDB::source_track_record(&TrackRecordQuery)` answers "how often has
  this source been right?". Every property value a write set is a claim that
  later writes leave standing (`holds`), overtake (`outdated`), correct
  (`mistaken`) or delete (`withdrawn`). Per source: the counts, the mistakes
  with the write that corrected each, stated confidence against outcome, and
  the confidence its record supports. Read-only.
- Verification priority (experimental, `semantic-reasoning`):
  `AletheiaDB::verification_priority(&VerificationQuery)` ranks the premises
  of one conclusion by how far re-checking each could move it: the
  conclusion's computed confidence if the premise is confirmed (confidence
  `1.0`) and if it is refuted (retracted), the spread between them, and
  whether the answer decides the side of an optional threshold. Read-only.
- Breaking sets (experimental, `semantic-reasoning`):
  `AletheiaDB::breaking_sets(&BreakingSetQuery)` answers "how many premises
  must be wrong before this conclusion falls below a line, and which ones?".
  It lists the minimal sets of premises that, discredited together (read at
  confidence `0.0`), put the conclusion's computed confidence below the
  threshold, smallest first, within a size and an evaluation budget.
  Read-only.
- Decision review (experimental, `semantic-temporal`):
  `AletheiaDB::review_decision(&DecisionReviewQuery)` answers "was I wrong, or
  did the world move on?" for a past conclusion. It walks the conclusion's
  derivation lineage and judges each cited premise at the moment the citing
  version is about: `holds`, `outdated` (true then, changed since), `mistaken`
  (corrected later), `overlooked` (the record already said otherwise when the
  decision was written), `withdrawn` or `unresolved`, with the write that says
  otherwise. Read-only.

### Changed

- **Breaking:** AQL, SQL and single-pattern Cypher `WHERE` compare an integer
  and a float by value for `=`, `<>` and `IN`, as openCypher, multi-pattern
  Cypher and `<=`/`>=` already did (#4068). A stored `30.0` did not match
  `n.x = 30` and did match `n.x <> 30`. The comparison is exact in every
  evaluator, ranges included: above 2^53 an integer no longer equals the float
  it would round to. A property index answers these predicates, and now also
  holds floats, so `ValueKey` has a new `Float` variant.
  `find_nodes_by_property` and `list_nodes` keep their type-strict match.
- **Breaking:** `QueryOp::VectorSearch.metric` and
  `QueryOp::RankBySimilarity.metric` (and their logical-plan forms) are now
  `Option`: `None` means the metric of the vector index. AQL `RankClause` has a
  new `metric` field.
- **Breaking (Rust API):** `query::ir::Predicate` has two new variants,
  `HasLabel` and `HasNodeId`. An exhaustive `match` on it must handle them.
- **Breaking:** `ORDER BY` on a `RETURN` alias sorts by what the alias names, in
  Cypher and AQL (Issue #4074). `RETURN n.age AS a ORDER BY a DESC LIMIT 1` kept
  insertion order, and `RETURN n.age AS name ORDER BY name` sorted by `n.name`.
  These keys gave wrong rows and are now errors:
  - a name that is neither an alias nor a variable, such as `ORDER BY age`
    (write `ORDER BY n.age`), or `ORDER BY zz.age` with no `zz`;
  - an alias that `RETURN` gives to two different expressions;
  - a whole node or relationship (`ORDER BY n`);
  - in Cypher, a key that an aggregating `RETURN` does not return, and a
    variable other than the last node after `OPTIONAL MATCH`.
- **The string interner has no cap by default.** `max_interned_strings` was
  10,000,000. A store that reached it stopped saving its indexes. The setting
  stays for a deployment that wants a bound.
- Removed the public constants `MAX_STRING_COUNT`, `MAX_STRING_LENGTH`,
  `MAX_GRAPH_INDEX_FILE_SIZE`, `MAX_GRAPH_DECOMPRESSED_SIZE`,
  `MAX_VECTOR_INDEX_FILE_SIZE`, `MAX_TEMPORAL_INDEX_FILE_SIZE`,
  `MAX_STRING_INTERNER_FILE_SIZE`, `MAX_MANIFEST_FILE_SIZE` and
  `MAX_MMAP_FILE_SIZE` from `storage::index_persistence`.
- `property_index(..).enable()` on a pair that has the index does nothing. It
  was a `FailedPrecondition` error. `PropertyIndexInfo` has a new field, `kind`.
- A query on `n.p = value` without an index returns nodes by ascending id. The
  order was arbitrary, and so was the choice among ties under a `LIMIT`.
- AQL refuses an inline `id` that is not a node id, such as `(n {id: 'x'})` or
  an unbound `$param`. Before, the `id` was ignored and every node matched.
- `rank_by_similarity`, `traverse_and_rank` and AQL `RANK BY SIMILARITY` score
  with the metric of the vector index. They used cosine on every index. On an
  index with a Haversine, Hamming, Tanimoto or custom metric they are refused
  unless the query names a metric.
- A transaction-time range (`FOR SYSTEM_TIME BETWEEN` in SQL,
  `transaction_time_between` in `QueryBuilder`) on a lookup by id or a
  traversal is now refused with `UnsupportedFeature`, as on a label scan. It
  was answered from the current state.
- `PhysicalOp::IndexedTraversal` and `OptionalPhysicalStep::Traverse` hold
  their `temporal_context` as `Option<ReadTime>`, not a pair of timestamps, and
  `PhysicalOp` has a new variant, `TemporalNodeRangeLookup`. This matters only
  to code that builds or matches physical plans by hand.
- `aletheiadb` no longer depends on `crossbeam-channel`. Nothing in the crate
  imported it, so the API is unchanged; a default build compiles one crate
  fewer, and the Python SDK and fuzz lockfiles each drop one package.
- The `aletheia` CLI's graph verbs (`node`, `edge`, `traverse`, `backup`,
  `verify`, `import`, `export`, `audit-export`) exit 1 when neither
  `ALETHEIADB_DATA_DIR` nor `ALETHEIADB_CONFIG` is set, and the error names
  both variables. They used to run on a throwaway database deleted at exit:
  `node create` printed an id nothing could read back, `backup` wrote an empty
  `.albk` with `"ok": true`, and reads said "not found". Scripts that relied
  on that throwaway database should set `ALETHEIADB_DATA_DIR` to a temporary
  directory; `aletheia demo` still needs no database.

### Performance

- **AQL `WINDOW` queries walk each history once, not once per window.** For
  every window, the query searched all versions of every matched entity and
  looked each property up by name again, under the history read lock. It now
  goes through the versions once and reads a property once per version. On the
  window workload (monthly, weekly and daily windows over 2,000 accounts), the
  queries run 38% fewer instructions. Results are unchanged.
- **The MCP `query` tool answers with less than half the work.** Each row of a
  Cypher or AQL result was copied through up to three JSON trees and printed
  twice, once only to measure it. The rows now print once, straight from the
  query result, and printing stops at the result-byte cap. An agent session of
  six statements runs 56% fewer instructions and makes 76% fewer allocations.
  The responses are unchanged.
- **The embedding history of one node reads only that node's vectors.**
  `track_drift_in` and `semantic_evolution_in` loaded the vectors of every node
  in the temporal vector index, and every vector that changed after that, to
  answer for one node. They now follow the one node. On an index of 2,000
  documents with 873 snapshots, a drift query runs 81% fewer instructions and
  makes 84% fewer file reads. Results are unchanged.
- **The MCP history tools answer with half the work.** `list_changes`,
  `await_changes`, `get_node_history`, `get_edge_history` and the
  `get_*_at_time` family built each response as a JSON tree, copied it into a
  second tree, printed it, and dropped both. They now print the rows straight
  from their types. An agent session that pages the changefeed and then looks
  into the changed nodes runs 49% fewer instructions and makes 83% fewer
  allocations. The responses are unchanged.
- **A reopened database takes less memory.** A property map of up to 64
  properties is a sorted list with one slot per property, not a hash table
  with a power-of-two number of buckets. The per-entity lists of the temporal
  indexes start with one slot. A start releases the data of each index file
  as it restores it.
- **Startup reads the WAL without holding all of it.** With an index snapshot
  on disk and no encryption, an entry below the snapshot LSN is decoded,
  checked and released segment by segment. All of them stayed in memory while
  the snapshot loaded before.
- `PropertyMapBuilder::build` keeps no unused capacity.
- **A large query uses all cores.** A scan with its filters and hops, and the
  count, aggregate, `DISTINCT`, `ORDER BY ... LIMIT` or vector ranking over it,
  splits across the cores. On 4 cores a count over two hops from 100,000 nodes
  takes 0.41 s, down from 1.33 s. The rows and their order do not change. Set
  `query_parallelism = "off"` in the configuration to turn it off.
  `QueryBuilder::parallel()`, which did nothing before, skips the cost check
  (ADR-0087).
- **Changefeed pages, snapshot reads and scoped finds do less work.** A
  changefeed page no longer resolves the namespace of a version it cannot
  hold (32% fewer instructions to drain a feed). An edge read at a past time
  or through a named snapshot removes duplicates with a cheaper hash (23%
  fewer on a snapshot read workload). `find_nodes_by_property_scoped` without
  an index probes the nodes of the scope when they are fewer than the nodes
  with the label (19% fewer with 32 agents). Results are unchanged.
- **AQL temporal joins read a shared entity's history once per query.** An
  `ALIGN` query rebuilt the history of every participant for every matched
  row, so a customer with 300 orders was read 300 times, under the history
  read lock. It is now read once. On the temporal join workload, the queries
  run 60% fewer instructions and rebuild 82% fewer versions. Results are
  unchanged.
- **A restart no longer holds properties and strings twice.** A write gives
  the current state and the newest version one property map, but a start
  built one for each from its own file. The string table of the directory
  also kept its own copy of every interned string. Both now share. On a
  store of 173,000 nodes and 592,000 edges, a restarted process holds 18%
  less memory (3,865 to 3,182 MiB).
- **Point-in-time finds make far fewer allocations.** Every as-of read of a
  node or edge put the version it found in a one-element heap list.
  `TemporalIndexes` now keeps up to two visible versions inline. On the
  point-in-time find workload (`find_nodes_at_time`,
  `find_nodes_by_property_at`, `schema_as_of`), the reads make 97% fewer
  allocations and run 16% fewer instructions.
- **`CurrentStorage::get_node_ids_by_label` reads the label index.** It walked
  every node in the store. Its cost now depends on the number of nodes with
  the label (Issue #4112).
- Timed MCP reads (the `query` tool and the resource-limited read tools) reuse
  worker threads instead of starting one per call. With four concurrent
  callers, a cheap `get_node_at_time` runs at about 5 times the throughput, and
  one caller waits about half as long. The timeout, the in-flight cap and every
  response are unchanged. See ADR-0081 (Issue #4104).
- `find_similar` (MCP) and `find_similar_scoped` /
  `find_similar_by_embedding_scoped` no longer collect every node of the scope
  before each search; they probe each candidate's namespace in O(1). With no
  `namespace` argument the MCP tool searches the `default` namespace, so every
  call paid for the whole namespace: on the 10K-node nightly fixture the p50
  drops from 1430.6 µs to 533.9 µs (-63%).
- MCP tools that return nodes or edges (`traverse`, `list_nodes`, `get_node`,
  `find_similar`, `hybrid_query`, the adjacency tools and others) print their
  rows straight from typed structs instead of building a JSON tree first. A
  `traverse` session runs 40% fewer instructions and 58% fewer allocations.
  The response text is the same.
- `ORDER BY` in AQL, single-variable Cypher and SQL reads each row's sort keys
  once instead of twice per comparison. Every comparison looked the key names
  up in a shared table, and moved whole rows. Rows and their order are
  unchanged, ties included. On the Ledger harness, four `ORDER BY` statements
  with no `LIMIT` run 68% fewer instructions at 1,000 nodes, 71% at 5,000 and
  75% at 20,000; with a `LIMIT`, 17%, 12% and 10%.
- An AQL `RETURN n.name, n.age` now looks up each returned property name once
  per query instead of twice per row. It turned each name into the database's
  internal key through a shared lookup table, once to read the value and once
  more to build the returned row. Rows are unchanged. On the Ledger
  `ORDER BY ... LIMIT` harness, instructions fall 26% at 1,000 nodes, 31% at
  5,000 and 32% at 20,000; `MATCH (n:Person) RETURN n.name, n.age, n.email
  ORDER BY ... LIMIT 10` falls 39%.
- A grouped aggregation (Cypher `RETURN n.city, count(*), avg(n.age)`) no
  longer builds a new key and copies its text for every row it reads: it looks
  each row up in its group with one reused key, and resolves the property names
  once per query. Rows and their order are unchanged. On the Ledger
  aggregation harness, instructions fall 45% at 1,000 nodes and 47% at 5,000
  and 20,000, and the queries allocate 76% fewer blocks.
- A Cypher `MATCH` that returns more than one variable now tests a `WHERE`
  condition on its first node while it scans, and copies only the nodes that
  pass. It used to copy every scanned node first, and to rebuild the literal
  (`'x'`, `36`, `$p`) for each one. Rows are unchanged. On
  `bolt_cypher_workload` (2,000 nodes), `WHERE n.name = '...'` runs 31% fewer
  instructions per query and the workload allocates 64% fewer blocks;
  `WHERE n.age = ...` runs 10% fewer instructions and allocates 56% fewer
  bytes.

### Fixed

- The `aletheia` CLI builds again with the `parquet` feature, and `aletheia
  import --mode history` with no database configured is refused like the other
  verbs.
- **A store with a looped version chain opens again.** A replay before 0.5.0
  could save a version that named itself as the version before it
  (Issue #4072). Each later open then counted that chain for good: it never
  returned, gave no error and used one core. The restore now breaks the loop
  and warns. Current state is complete, but an as-of read can miss a change of
  that chain.
- **A large store opens again.** The load of a data directory had size limits
  that the save did not know, so a store past one closed without an error and
  did not open again. The first one reached was the string table, at 256 MiB
  (about 2 million records). The loads now have no size limit: string table,
  graph, version history, vector files, manifest, WAL segments, sidecars, the
  subject keyring and backups. A store that was locked out opens with this
  version, without a repair (ADR-0085).
- A string table save that fails is tried again before another index file is
  written.
- A cursor scan frees its slot under the live-cursor cap when its last page is
  answered. It kept the slot until the cursor expired, five minutes later.
- Transactions committed with `WriteTransaction::commit`, and transactions a
  replica applied before its promotion, are now sealed into the provenance hash
  chain. Before, only `AletheiaDB::write` sealed a transaction at once; the
  others waited for the next open, or were never sealed.
- `verify_chain` no longer reports tampering after a backfill followed by an
  ordinary update of the same entity. A chain rebuilt after a crash no longer
  seals carry-forward versions, which the live chain never holds.
- A variable-length hop with a minimum of 0 includes the start node, in Cypher
  and AQL. `MATCH (c)-[:PARENT_OF*0..3]->(d)` left out `c` itself, and `*0`
  matched nothing (Issue #4202).
- The Cypher example with `FOR SYSTEM_TIME AS OF` in the MCP `query` guide
  parses. It had `WHERE` after the temporal clause, which the parser refuses.
- The `aletheia` CLI uses the same check as the servers to decide whether a
  live daemon owns a data directory. On Windows its own copy ran whichever
  `tasklist` came first in the search order, and read a failed run as "no
  daemon" (Issue #4061).
- `aletheia restore --wal-archive <dir> --latest` keeps a unique constraint
  that was declared or dropped after the last committed transaction. The
  restore exited 0 without it, so the restored database accepted duplicates.
  The window that `--dry-run` reports now ends at such a change (Issue #4192).
  A point-in-time restore also keeps a constraint that the base backup holds
  when the archive lacks the older segment that declared it.
- `Archetype::analyze` (experimental, `semantic-characterization`) no longer
  panics when a node's vector contains NaN or infinity. It returns
  `VectorError::InvalidVector`, which names the node and the property. It
  returns the same error when the sum of the vectors overflows `f32`, which
  gave wrong scores before (Issue #4111).
- MCP token budgets: re-issuing a request at the `min_viable_bytes` a too-small
  budget error reports now succeeds. Only the `min_viable_tokens` form was
  checked, so a `query` could be refused a second time with a minimum 4 bytes
  higher. (#4093)
- MCP token budgets: a cursor page with no room for one row is refused with the
  smallest budget that has room. It came back empty with the same cursor, so a
  client that followed it never reached the end.
- MCP token budgets: the fetch handle of a row that was read at a past time
  returns the version that the row showed. It was a plain `get_node` or
  `get_edge`, so after a later write it returned the current version, or
  `NOT_FOUND` after a delete. This affected `find_nodes_at_time`, `traverse`,
  `hybrid_query` and `query` at a past time, and cursor pages. (#4224)
- MCP token budgets: the fetch handle of an entity outside the `default`
  namespace returns the entity. It answered `NOT_FOUND`, because the handle did
  not say to read other namespaces. `query` rows, `get_node_history` and
  `get_edge_history` now show a `namespace` other than `default`, as the other
  reads do. A node or edge that an AQL `RETURN n.bio` reduces to some of its
  properties keeps its namespace; it said `default` before. (#4234)
- AQL and single-variable Cypher apply the label of every node in a `MATCH`
  pattern. `MATCH (a:Person)-[:KNOWS]->(b:Company) RETURN b` returned people
  too, because only the first node's label was used. This covers middle nodes,
  variable-length hops and `OPTIONAL MATCH`. AQL also applies the inline
  properties of later nodes, where `id` is the node id as on the first node
  (#4116).
- A label filter that runs after the scan matches. AQL
  `MATCH (n:Person {id: 0})`, the query builder's `.with_label()` and SQL
  `KNN('table', ...)` returned no rows (#4121).
- Knowledge half-life (experimental, `semantic-temporal`): writing a record's
  current values again no longer ends its lifespan in a label or edge-type
  cohort, so facts that are checked often no longer look volatile.
  `fact_freshness` and `staleness_inventory` measure age from when the fact
  began, not from the last time it was written (Issue #4204).
- A temporal vector snapshot shows whole commits. A commit that made a history
  anchor (every create, and every few versions of a node) took its
  snapshot before its own vectors were in the index. `find_similar_as_of_in`,
  `track_drift_in`, `semantic_evolution_in` and `find_drift_in` then gave old
  vectors for that time, or only a part of a transaction with several writes.
  Replicas are fixed too (Issue #4227).
- Counterfactual replay (experimental, `semantic-temporal`): a view that
  excludes nothing now equals the real database. An entity with a backdated
  update was missing from the view, and reads before a later update's valid time
  found nothing. Without the excluded writes, a backdated update or a retraction
  now covers the time it would have covered. A replay no longer fails when part
  of an entity's history is in cold storage (Issue #4215).
- Cypher `[:A|B]` follows edges of every listed type in single-variable
  queries (`RETURN y`, `count(*)`, `OPTIONAL MATCH`, `AS OF`,
  variable-length). It followed only the first type, so rows were missing and
  `A|B` and `B|A` gave different answers. `MATCH (n:A:B)` with two different
  labels now matches no node; it returned every `A`. For code that builds
  query plans by hand: `QueryOp` has a new `TraverseAnyOf` variant, and the
  `label: Option<String>` field of the plan-level traversal operators
  (`UnaryOp::Traverse`, `OptionalStep::Traverse`,
  `PhysicalOp::IndexedTraversal`, `OptionalPhysicalStep::Traverse`) is now
  `labels: Vec<String>`, where empty means every edge (Issue #4120).
- Cypher `SKIP` with `LIMIT` pages a vector `ORDER BY`. The ranking kept only
  `LIMIT` rows and `SKIP` then dropped them, so page 2 of a ranked search was
  always empty (#4186).
- Unique constraints bind after replica promotion (#4059). A promoted replica
  accepted a duplicate of a replicated value, and could refuse a value that
  replication had freed. Promotion now rebuilds the reservations from current
  state and writes the replicated constraint set to the local WAL, so that it
  also survives a restart. A debug build no longer panics when it promotes a
  replica that was bootstrapped from a snapshot with a unique constraint.
- A replica keeps its unique constraints when it restarts (#4160). It lost each
  constraint that it had received by streaming, and brought back each one that
  the primary had dropped, so a later promotion accepted duplicates or refused
  valid writes. The replica now records the constraint set with its index
  snapshot, in `indexes/replicated_constraints.idx`. A replica that restarted
  on an earlier version has already lost them: bootstrap it again.
- A restarted replica no longer skips writes of the primary (#4160). A replica
  bootstrapped from a snapshot with unique constraints could record its local
  WAL position as its resume point. That position can be ahead of what it had
  applied, and the restart skipped the writes between the two with no error.
- A commit that returns an error after its writes are visible is now treated
  as applied everywhere. This happens when a `GroupCommit` flush wait fails or
  a temporal vector snapshot fails. Changefeed subscribers never got such a
  commit, and their resume token moved past it. A unique constraint also
  accepted a duplicate of its values, and a tenant's quota did not count its
  nodes and edges (Issue #4183).
- The changefeed works on a read replica (#4184). A read on the replica moved
  the resume token of the next subscription past commits that had not arrived
  yet, so the catch-up loop lost them, and nothing was delivered live. The
  token now comes from the newest replicated commit, and the replica delivers
  each replicated batch to `subscribe_changes`, MCP `await_changes`, and HTTP
  `/changes/await` and `/changes/stream`.
- A Cypher `RETURN` with a vector score alias answers with every item. Through
  the MCP `query` tool, `RETURN d, vector.cosine(d.embedding, $q) AS score ORDER
  BY score DESC` gave the score without the node, and `d.n` beside a score was
  lost on every surface. An item that the row cannot hold (a literal, `id(d)`, a
  second vector function, a variable that is not the matched node, a repeated
  column name) is now an error. The public `QueryRow` has a new field,
  `entity_names` (Issue #4147).
- A Cypher `RETURN` gives its vector score without an `ORDER BY` on that score.
  `RETURN d, vector.cosine(d.embedding, $q) AS s` lost `s` with no error, as did
  the same query with `ORDER BY d.n`. Each matched node keeps its row, and a
  node with no vector has a null score. Two vector functions in one `RETURN`, or
  one that differs from the `ORDER BY` function, are now an error also without
  an alias. The public plan enums have a new step: `QueryOp::ScoreBySimilarity`,
  `UnaryOp::VectorScore` and `PhysicalOp::VectorScore` (Issue #4187).
- A Cypher query that starts with `OPTIONAL MATCH` honors `AS OF` and
  `BETWEEN` (#4148). Its first node was read from the current state, so a
  question about the past got today's nodes with no error. It now reads the
  nodes `MATCH` reads, and gives one null row when there are none. `EXPLAIN`
  shows the node scan under `OptionalApply`. In the Rust API, the physical plan
  step `OptionalPhysicalStep::Scan` no longer has a `label`: the scan is the
  `input` of `PhysicalOp::OptionalApply`.
- `aletheia restore --wal-archive <dir>`, with `--latest` or no target, restores
  the backup when nothing was committed after it (Issue #4193). It refused its
  own target and named a window that ended before it started. `--dry-run` now
  reports `latest` equal to `earliest` and a null `resolved_stop` there.
- A transaction with more than about 1,022 writes commits with the default WAL
  configuration (#4106). The commit failed with `CapacityExceeded` when the
  transaction had more WAL entries than one stripe has slots
  (`stripe_capacity`, default 1,024). The limit is now
  the 50,000 operations that a transaction accepts. Applies to
  the `Synchronous`, `GroupCommit` and `AsyncBatched` modes; `Async` was not
  affected.
- A vector search that names a metric the index does not have gives the rows of
  that metric (Issue #4119). AQL `SIMILAR TO ... USING`, SQL `<=>` / `<->` and
  `find_similar_with_metric` ignored it and returned the index's order. Such a
  search is now exact: it scans the nodes, and the plan shows
  `ExactVectorSearch`.
- A query on the default vector property reads `embedding`. With several vector
  indexes it read the property that is first in the alphabet.
- `RETURN DISTINCT` in multi-variable Cypher `MATCH`, in Cypher `UNWIND` and in
  AQL that returns properties of several variables no longer keeps equal
  numbers of different types apart (#4076). `2` and `2.0` are one value, and so
  are `0` and `-0.0`, as grouping and `count(DISTINCT ...)` already said. The
  first occurrence is the one returned. Lists inside a row or a grouping key
  compare the same way, element by element.
- The changefeed catch-up loop no longer skips changes that commit while a
  subscription is being created (#4063). `subscribe_changes` now waits for a
  commit in progress, so each commit is either visible to `list_changes` or
  delivered live. This covers the Rust API, MCP `await_changes`, and HTTP
  `/changes/await` and `/changes/stream`. `await_changes` also returns changes
  whose commit timestamp is ahead of the wallclock; before, it skipped them or
  refused its own `resume_token`.
- MCP token budgets: the resume call of a cut `list_nodes`, `traverse` or
  `find_nodes_at_time` page returned rows past the page the caller asked for,
  because it kept the original `limit`. It now stops where that page stopped
  (Issue #4094).
- MCP token budgets: a cut page resumes at the first dropped row in two more
  cases (Issue #4164). The resume call of a page with a provenance filter
  returned rows again that the page had kept. On a cursor page, the resume call
  started the page over, and the page's `cursor` skipped the dropped rows. Both
  now carry on from the cut, and a cut last page gets a `cursor` too.
- MCP cursors: a scan with a transaction time ahead of now no longer sees writes
  made after its first page (Issue #4225). `find_nodes_at_time`, `traverse` and
  `query` lower such a time to the moment of the first page and show it in
  `snapshot_transaction_time`.
- MCP and HTTP `hybrid_query` applies every argument to every combination
  (Issue #4118). It used to read only the arguments of one entry point and
  silently ignored the rest:
  - `top_k` bounds the result in every namespace scope. Without `top_k`, a
    vector query returns at most 10 rows, as `namespace: "all"` already did.
  - `query_embedding` ranks a start node or a traversal, and each row has its
    `similarity_score`.
  - `filter_label` filters vector searches and traversals.
  - `vector_property` names the index that is searched.
  - `valid_time` and `transaction_time`, alone or together, apply to every
    query. A traversal with both times returned the start node.
  - The provenance filter runs before `limit` on traversals and label scans.
  - An argument with no effect is an `INVALID_ARGUMENT`, for example `top_k`
    without `query_embedding`.
- MCP token budgets: a request with long arguments (a long label or filter
  value) could be refused as too small a budget although fewer rows would have
  fit. The cut now counts the resume call at its real size.
- AQL `ORDER BY` reads a property that `RETURN` does not name (Issue #4084).
  `MATCH (n:P) RETURN n.name ORDER BY n.age DESC LIMIT 10` ignored the sort and
  returned 10 arbitrary rows; it now returns the names of the 10 oldest, also
  with `DISTINCT`.
- `aletheia-daemon` refuses an `as_of_valid_time` / `as_of_transaction_time`
  that a tool does not take on every plain HTTP tool route, writes included.
  History, lineage, `/changes`, the `at_time` and `diff` routes and others
  dropped the key and answered as if it was not sent (#4150).
- `ORDER BY` on a property that holds several types, such as numbers and a
  string, now sorts. The comparators called values of different types equal,
  which is not a total order: under 21 rows the numbers came back out of order,
  and from 21 rows the sort could panic (`INTERNAL` over MCP and HTTP, a panic
  in the caller's thread in Rust). AQL, SQL and Cypher now use one openCypher
  order. Ascending: lists, vectors, byte arrays, strings, booleans, numbers,
  null. An integer and a float compare by exact value, `NaN` is above every
  other number, and a stored null sorts with a missing property. `min` and
  `max` use the same order, so on mixed values they no longer depend on input
  order. `UNWIND ... ORDER BY` accepts a mixed list instead of refusing it
  (Issue #4075).
- A single-hop pattern in AQL, Cypher, SQL `MATCH` and `QueryBuilder` gives one
  row per matching edge, as in openCypher (Issue #4100). Before, parallel edges
  to one node gave one row and a self-loop gave none, unless the query read an
  edge property, so `RETURN COUNT(r)` was too low and an always-true `WHERE`
  raised it. An undirected hop gives a self-loop once. The single hops of one
  pattern no longer cross the same edge twice, so `(a)-[:R]->(b)<-[:R]-(c)` does
  not bind `c` to `a` through one edge. Each SQL `MATCH` clause is separate, so
  it can cross an edge that an earlier one crossed. Use `RETURN DISTINCT` or
  `QueryBuilder::distinct()` for one row per node. `traverse_and_rank`,
  `traverse_and_rank_at_time` and the MCP `hybrid_query` tool still give each
  node once. Variable-length patterns do not change.
  `QueryRow` has a new private field: build a row with a constructor, then set
  its public fields.
- SQL `MATCH` queries read the node that each alias names (Issue #4146). In
  `FROM person AS a MATCH (a)-[:KNOWS]->(b)`, the `a` in `WHERE a.age = 30`,
  `ORDER BY a.age` and `SELECT a.*` was ignored and the last node was read, so
  the query returned wrong rows. A second `MATCH (a)-[...]->(c)` now starts
  from `a`, `ORDER BY a.embedding <=> ...` ranks by `a`, `<->` ranks by
  Euclidean distance, `OFFSET` counts ranked rows, and `SIMILAR_TO` works in
  a `MATCH` query, where it matched nothing. `*` and a column without an alias
  still read the last node. **Behavior change:** an unknown alias, a condition
  on two nodes joined with `OR` or `NOT`, a pattern that ends at a bound node,
  a label inside a pattern node, `MATCH` over `FROM edges`, and a `SELECT` item
  that is not a column (such as `COUNT(*)`) are now errors in a `MATCH` query
  instead of wrong rows.
- SQL queries without `MATCH`: `SIMILAR_TO` and `SELECT column AS alias` return
  the right rows (Issue #4158). `WHERE SIMILAR_TO(vec, ..., 0.5)` matched
  nothing. It now tests every row, not the nearest 100, and can be joined with
  `AND` on either side. `SELECT name AS n` dropped the value. The returned node
  now keeps the property, under its stored name `name`, and `ORDER BY` can read
  the alias or a column that `SELECT` does not name. **Behavior change:**
  `SIMILAR_TO` under `OR` or `NOT`, or over `FROM edges`, is now always an
  error.
- SQL reads labels that have an uppercase letter (Issue #4176).
  `SELECT * FROM Person`, `FROM "Person"` and `KNN('Person', ...)` lowercased
  the name and scanned `person`, so they found nothing. The name now keeps its
  case, and a quoted name can be any label, such as `FROM "Order Line"`.
  `nodes` and `edges` still match in any case. **Behavior change:** `FROM
  Person` no longer returns nodes with the label `person`.
- SQL `ORDER BY vec <=> ...` and `<->` without `MATCH` rank the rows of the
  query (Issue #4168). The table was ignored, and `LIMIT` applied before
  `WHERE`, so `FROM thing ORDER BY vec <=> $v` returned other labels and a
  selective `WHERE` could return nothing. `FROM KNN('table', ...)` now finds the
  `k` nearest rows of the table, not those of the table among the `k` nearest
  nodes. Without a `WHERE` the vector index still answers the search. With one,
  every row that passes is scored, and a `<->` score is `1 / (1 + distance)`, as
  in a `MATCH` query. In the query plan, a `VectorSearch` right after a
  `ScanNodes` searches the label of the scan. **Behavior change:** both forms
  over `FROM edges` are now an error; they returned nodes.
- Vector searches use the index of the property the caller names. The MCP tools
  `find_similar`, `semantic_search`, and `find_duplicate_candidates` searched
  the alphabetically first vector index whatever `property_name` said, so a
  database with more than one index got a confident ranking from the wrong
  embeddings, or a dimension mismatch. (#4117)
- `similar_to` on a named property works when another vector index sorts before
  it. It was refused. (#4117)
- `belief_revisions` and the `get_belief_revisions` MCP tool report a backdated
  update as a `correction` when a later value already exists (#4195). They
  reported a `retraction` that removed every property. A revision after such an
  update is now compared with the entity's current state, not with the backdated
  value. `contradiction_genealogy` gives the same claim origin.
  `knowledge_half_life`, `fact_freshness` and `staleness_inventory` no longer
  end a lifespan at a backdated update, or date the current fact from it.
- A relationship pattern under `BETWEEN` now follows the edges that were valid
  in the range, in Cypher, AQL and SQL (#4149). It followed the current edges,
  so it missed edges that had ended and returned edges that began later. A
  path matches if all its nodes and edges are valid together at one instant of
  the range or more. The same holds for `OPTIONAL MATCH` hops and
  variable-length patterns. A single hop gives one row for each state of each
  edge and target node in the range.
- A namespace-scoped `traverse` with `as_of_*` now follows an edge that
  existed at the requested time and was deleted later (#4235). It looked for
  past edges among the current ones, so it missed the edge and reported no
  error. This also fixes `traverse_scoped_as_of` and
  `traverse_scoped_as_of_directed`.
- A lookup by node id under `BETWEEN` now reads the range (#4149). It returned
  the current node, whatever the range.
- `BETWEEN` with an explicit transaction time (`QueryBuilder`) kept only the
  transaction time and read the range as "now".
- Drift monitors (experimental, `semantic-temporal`): a corrupt, unreadable or
  newer-version `drift_monitors.json` now logs a warning when it is moved
  aside to `drift_monitors.json.corrupt`, as the snapshot, namespace, tenant
  and trust-policy registries already did. Before, the monitors vanished with
  no message.
- The Python README's Quickstart runs as written. Its time-travel line asked for
  a date before the node existed and raised `NodeNotFound`. `just onramp-python`
  and `python/tests/test_first_use_docs.py` now run every Python block of that
  README and each script in `python/examples/`.
- Stale premises as of a time, and since a checkpoint (experimental,
  `semantic-temporal`): an entity now counts as live when it was in current
  state then, as in the audit now. Before, a premise valid from a later time
  was reported `retracted`, a premise retracted from a later time was reported
  `revised`, and `stale_premises_since` reported changes that no write caused
  (#4088).

## [0.5.0] - 2026-12-23

This release fixes silent data corruption and closes several security gaps. The
main fixes: a string property could come back as another string after a restart
(#4021), two live handles on one directory could lose a committed write (#4030),
history could lose a version when a version id was used twice (#4072), AQL
answered with the wrong node of a pattern (#3977, #4001), and backups of an
encrypted database were plaintext. It has breaking changes, below, so under 0.x
SemVer it is a minor bump. MSRV is unchanged: Rust 1.92 for the root crate, Rust
1.97 for `http-server` and `aletheia-server`.

**Upgrading from 0.4.x?** Read the [0.4 → 0.5 migration guide](docs/guides/migration-0.4-to-0.5.md).
In short:

- A 0.4.0 data directory opens in place, but **0.4.0 cannot open it again after
  0.5.0 has written to it**: new WAL segments have version 17. Copy the
  directory first. Primary and replicas can be upgraded in any order.
- **A data directory has one live handle.** A second open, from the same
  process or another, fails with `StorageError::DatabaseLocked`.
- **A version history that does not restore fails the open.** It used to open
  with part of the history.
- **AQL reads the variable you name** in `WHERE`, `RETURN`, `ORDER BY` and
  `COUNT`. Some queries return other rows than before, and some that returned
  wrong rows are now errors.
- **Float `=`, `<>` and `IN` in `WHERE` are exact** (IEEE 754). Compare a
  range where you relied on the old `f64::EPSILON` tolerance.
- **A one-dimension `AS OF` reads edges, node lookups and vectors at that
  time**, no longer their current state. MCP tools that take no `as_of_*`
  argument refuse one.
- **Backups of an encrypted database are encrypted** (`.albk` format 9) and
  need the key to restore. Other backups stay format 8.
- **Audit exports are format 3** (hybrid Ed25519 + ML-DSA-87 signatures).
  Format-2 artifacts still verify; a format-3 artifact needs a 0.5.0 verifier.
- `aletheia export --mode history` has a new `structural` column and a
  nullable `version`. `nodes_from_parquet` and `edges_from_parquet` refuse a
  history export.
- Rust API: `EncryptionConfig` has `key_derivation`, `PersistenceConfig` has
  `persist_on_shutdown`, `CacheMetrics` has `partial_cache_hits`,
  `KeyDerivation::new` takes the KDF, provenance-chain digests are
  `ChainDigest`, and `ErasureAttestation::signature` is a `Vec<u8>`.

Highlights:

- **Strings survive a restart.** Each index directory keeps an append-only
  string table, so index files never resolve to the wrong string.
- **Post-quantum signatures and CNSA 2.0 hashing.** Audit exports and erasure
  attestations are signed with ML-DSA-87, and `cnsa2` uses SHA-384 and
  HKDF-SHA384 for new chains, exports and encrypted databases
  ([ADR-0073](docs/adr/0073-post-quantum-crypto-profile.md) Phases 2 and 3).
- **Authorization fixes.** Replicas refuse daemon writes, `reader` keys cannot
  run Cypher writes, tenant quotas hold at commit, and the query deadline
  stops the query.
- **`aletheia-daemon` `/mcp` matches the stdio server**: real tool schemas, flat
  arguments, `isError` on failures, and the provenance filter.
- **Faster queries.** `AS OF` lookups, `BETWEEN` scans and temporal label scans
  run up to 56% fewer instructions. Indexed equality filters and
  `ORDER BY ... LIMIT` no longer read or sort every matching row.
- **Lineage audits** (experimental): stale premises, hidden premises, premise
  attestation, retraction and source re-rating previews, trust reach, the
  corroboration audit, drift lineage and the confidence tripwire.

Known issues, all present in 0.4.0 as well:

- Wrong rows in SQL `MATCH` with a condition on any node but the last (#4146),
  in a leading Cypher `OPTIONAL MATCH` with `AS OF` or `BETWEEN` (#4148), and
  in relationship patterns under `BETWEEN` (#4149). The MCP `query` tool drops
  the node when `RETURN` also has a vector score alias (#4147).
- One transaction holds at most about 1,022 writes with the default WAL
  configuration (#4106). Raise the WAL `stripe_capacity` or split the batch.

### Security

- Backups of an encrypted database are encrypted. Before, `AletheiaDB::backup`
  and `aletheia backup` wrote the `.albk` artifact as plain zstd whatever the
  database's encryption at rest, so anyone holding a copy of the file could
  read every node, edge, property value and version with
  `AletheiaDB::restore` and no key. The artifact is now sealed with the
  database's index key (format version `9`; a database without encryption
  still writes version `8`). Restore one with the new
  `AletheiaDB::restore_encrypted` / `restore_to_data_dir_encrypted`, or
  `aletheia restore --key-file` / `--env-var` / `ALETHEIADB_CONFIG`; the
  restored database is encrypted under the same key. The keyless restores
  answer the new `BackupError::EncryptedArtifact`, and a wrong key
  `BackupError::DecryptionFailed` (both `FAILED_PRECONDITION`). Backups taken
  before this release stay plaintext: replace them and destroy the old copies.
  An older build refuses a version-9 artifact as too new.

- Provenance hash chain: `verify_chain` and `aletheia verify` now detect an
  at-rest edit to a version's interval end. Before, someone who could write
  the data directory could rewrite the persisted temporal index to erase a
  future-dated retraction, end a live fact, or open a gap in an entity's
  transaction time, and verification still passed. Every version's `valid_to`
  is now bound into its leaf, and a superseded version's `transaction_to` must
  equal the next version's `transaction_from`. A chain sealed by 0.4.0 or
  earlier that holds a future-dated retraction reports that version as broken:
  check the retraction is genuine, then rebuild the chain and export a new
  anchor (see the provenance hash chain guide).

- A tenant's `.albk` backup (`TenantHandle::backup`) now holds only the
  strings its own data references. The string interner is process-global, and
  the backup wrote the whole table, so each tenant's backup carried every other
  tenant's labels and property keys, and the string property values of any
  tenant that had saved its indexes or been backed up. The artifact format is
  unchanged; the positions a backup does not use hold empty strings. Re-take
  any tenant backup you hand outside the operator team.

- Revoking an API key now also stops the changefeed requests it already has
  open, as `security-quickstart.md` promises ("revocation is immediate").
  `GET /changes/stream` on `aletheia-daemon` checked the key only when the
  stream opened, so a revoked reader key kept receiving every committed change
  (entity id, label, namespace, times) for as long as its connection stayed
  up, and a pending `await_changes` long-poll (HTTP, `/mcp` or stdio, up to
  60s) returned changes committed after the revocation. The stream now ends
  before it sends anything more, and the long-poll answers the uniform
  `401 UNAUTHENTICATED` (`UNAUTHENTICATED` on MCP). Handlers get the check from
  `Authorized::liveness()`; the store's side is `AuthStore::is_active`.
- The Python SDK's lockfile (`python/Cargo.lock`, which the PyPI wheels
  build from) is refreshed past six RustSec advisories it still carried
  while the root lockfile was already patched: `zstd` 0.13.6, `zstd-safe`
  7.4.2 and `zstd-sys` 2.2.0 (RUSTSEC-2026-0391, -0398, -0403, -0410, plus
  ten unsoundness notices), `crossbeam-epoch` 0.9.21 (RUSTSEC-2026-0204) and
  `ctutils` 0.4.9 (RUSTSEC-2026-0385). RUSTSEC-2026-0403 was reachable from
  the wheel: a failed streaming decode of a legacy zstd frame, as in a
  crafted cold-storage or `.albk` file, could expose uninitialized memory.
  CI's security job now scans every committed `Cargo.lock` (root, `python/`,
  `fuzz/`) through `cargo xtask ci audit`, not just the root one.
- Erasing a crypto-shred subject now also drops the unique-constraint
  reservations of the values it sealed. The constraint check reserves a
  designated value in plaintext before the seal, and `erase_subject` left that
  reservation in place, so until a restart any `writer` key could confirm a
  guessed erased value (an email under a unique `User.email`, say) and learn
  which node held it from the `CONSTRAINT_VIOLATION` its `create_node` or
  `update_node` got back (`details.existing_node_id`). A value still stored in
  clear (written before its designation) stays unique.
- `aletheia-daemon` running as a replica now refuses every write and admin
  REST route with `FAILED_PRECONDITION` (`details.reason:
  "read_only_replica"`), as `replication-guide.md` promises. Graph writes
  were already refused, but `POST /constraints/unique`, `POST /vector/indexes`,
  `POST /namespaces`, `POST /admin/keys`, `POST /admin/keys/revoke`,
  `POST /subjects/designate` and `POST /subjects/erase` ran on a replica: a
  writer key could put a unique-constraint record into the replica's own WAL
  (kept across restarts, never on the primary; in debug builds the next
  `promote_to_primary` panicked), and an admin key could mint keys there. The
  check is in the daemon's `Authorized<C>` extractor, so it covers every
  write-class and admin-class route; `POST /admin/promote` and
  `GET /admin/keys` stay open on a replica. In the Rust API,
  `unique_constraint(..).enable()` and `disable_unique_constraint` now return
  `TransactionError::ReadOnlyReplica` on a replica.
- The read-only `query` tool (MCP `query`, `POST /query` on `aletheia-server`
  and the daemon) no longer runs a Cypher write for a `reader` key. A write
  clause placed right after a property or label token, as in
  `MATCH (n) WHERE n.flag DELETE n`, passed the text guard and ran as a
  mutation. The tool now also checks the parsed plan and refuses any write
  plan with `read_only_violation`.
- A query's wall-clock limit now stops the query, not only the caller's wait.
  The engine polled its deadline only when a row left the plan, so a `WHERE`
  that kept no row, or an `ORDER BY`, aggregate or `DISTINCT` still reading
  its input, ran to its end on the detached worker and held one of the
  `max_in_flight_queries` slots; a few such calls from any key made every
  later timed query answer `UNAVAILABLE`. The deadline is now polled between
  plan operators. Cypher `PROFILE` and the Cypher multi-variable `MATCH`
  evaluator, which took no limits at all, now run under the same limits, and
  the evaluator checks its `max_schema_as_of_entities` binding cap as each
  binding is added (a 6-hop pattern over a 9-node clique used to reach 1.7 GB
  before the cap error). `CypherError` gains a `ResourceExhausted` variant.
- A tenant's quota now binds on every write surface, not only on
  `TenantHandle`'s `create_*` methods. The tenant-scoped MCP server
  (`TenantHandle::mcp_server()`) and writes through `TenantHandle::db()` were
  not checked or counted, so an agent on a tenant's MCP server could create
  nodes and edges past the tenant's `max_nodes` / `max_edges` /
  byte quotas without limit. The quota is now checked when a transaction
  commits (a new commit-time `WriteAdmission` hook that each tenant database
  carries); an over-quota commit is refused whole with `RESOURCE_EXHAUSTED`,
  and `usage()` counts every committed write. Databases outside a
  `TenantManager` are unchanged.
- `aletheia-server` and `aletheia-daemon`: a few slow reads no longer freeze
  the whole server. `query`, `traverse`, `list_nodes`, `get_schema`,
  `find_similar` and `hybrid_query` ran synchronously on the async runtime's
  worker threads, so as many slow calls as the host has cores (from any
  `reader` key) left every other route, `/status` included, without an answer,
  and the server's `query_timeout` never fired. These tools now run on the
  blocking pool under the `query_timeout` deadline, holding their in-flight
  slot until they finish. The shared MCP engine also takes `query_timeout` as
  its default deadline and as the ceiling for a per-call `limits.timeout_ms`,
  which could stretch a query to 300 s; a larger override is now refused like
  any over-ceiling override.

### Added

- `PersistenceConfig::persist_on_shutdown` (default `true`). Set it to `false`
  and closing the database no longer rewrites the index files, which a handle
  that only reads a throwaway copy of a store pays for on every close. Commits
  are not at risk: the next open replays them from the WAL. Code that builds
  `PersistenceConfig` without `..Default::default()` must add the field.

- Source re-rating preview (experimental, `semantic-reasoning`):
  `AletheiaDB::preview_source_rating(&SourceRatingQuery)` answers "what if
  every claim from this source had confidence `c`?" before anything is
  rewritten: the source's facts the trust evaluator reads, and every live
  conclusion whose computed confidence would move, with its value now and
  after and its threshold crossing (falling or rising). Read-only.

- Stale premises since a checkpoint (experimental, `semantic-temporal`):
  `StalePremiseQuery::as_of(t)` runs the stale-premises audit as of a past
  transaction time, and `AletheiaDB::stale_premises_since(&StalenessSinceQuery)`
  answers "what went stale while I was away?": each conclusion that is
  `newly_stale` since the checkpoint, each one that was stale then and is
  `resolved` now with its fate (`superseded`, `withdrawn` or `refreshed`), and
  `until`, the checkpoint for the next call. Read-only, cursor-paged.

- Import of a Parquet history export: `Importer::history_from_parquet` and
  `aletheia import --format parquet --mode history` rebuild the valid-time
  history of each node and edge, retracted ones included, so `AS OF VALID_TIME`
  answers match the source at every valid time (#3990). `aletheia import` also
  takes `--edge-label-column`, so one edge file can hold several types.
- Edge builds: a rolling GitHub prerelease tagged `edge`, rebuilt daily from
  trunk, with the `aletheia` CLI archives and the Python wheels. Never
  published to crates.io or PyPI (ADR-0075).
- Trust reach (experimental, `semantic-reasoning`):
  `AletheiaDB::trust_dependents(&TrustReachQuery)` answers "whose computed
  confidence reads this fact?". It walks the graph the trust evaluator walks
  (each reference resolved to its visible head, the head's lineage followed),
  so it finds a conclusion that cites an old version of a fact later corrected
  with the root as its justification, which no version-pinned
  `downstream_lineage` walk reaches. Each dependent comes with its hop depth,
  a shortest-path predecessor and its visible head; `with_as_of` evaluates at
  a past transaction time. See ADR-0076.
- Corroboration audit (experimental, `semantic-reasoning`):
  `AletheiaDB::corroboration(fact)` and
  `AletheiaDB::corroboration_audit(&CorroborationQuery)` answer "is the
  agreement behind this conclusion independent?". Premises whose upstream
  evidence overlaps form one evidence group; the adjusted confidence counts
  each group once, so noisy-OR stops reading three summaries of one source as
  three confirmations (the guide's `0.84` diamond adjusts to `0.6`). Each
  group names the shared leaf facts. The audit lists every echo, largest
  inflation first, with `limit` and `min_inflation` bounds.

- A point-in-time MCP read (`get_node_at_time`, `get_node_at_valid_time`,
  `get_node_at_transaction_time` and the edge twins) that finds no version of
  an entity that exists at other times now says so. The error stays
  `NOT_FOUND`, but the message names the entity's earliest valid and
  transaction time and the history tool, and `details` carries
  `reason: "no_version_at_time"`, `earliest_valid_from`,
  `earliest_transaction_from` and `history_tool`. Before, the text was
  `Node not found: Node(7)`, the same as for an id that never existed, and
  agents spent a `get_node_history` call to find out why.

- Premise attestation (experimental, `semantic-reasoning`):
  `AletheiaDB::attest_premises(&PremiseAttestationQuery)` answers "is the
  evidence behind this conclusion untampered?". It walks the conclusion's
  upstream derivation lineage and, for the conclusion and every premise
  version, reports whether the provenance hash chain sealed that exact version
  and whether the entity's sealed history still recomputes. One verdict
  (`intact`, `incomplete` or `tampered`), the forged facts by name, and the
  chain head the answer is relative to, ready to anchor. Read-only; needs the
  provenance hash chain enabled. See `docs/guides/provenance-hash-chain.md`
  and `docs/plans/2026-12-12-premise-attestation.md`.
- Retraction preview (experimental, `semantic-reasoning`):
  `AletheiaDB::preview_retraction(&RetractionPreviewQuery)` answers "what loses
  trust if I retract this?" before the write. For every live conclusion
  downstream (through derivation lineage) of the target facts it reports the
  computed confidence now and the value it would have once the targets are
  retracted, its lineage hop depth, whether it loses all trust, and whether it
  falls below an optional threshold, largest drop first. The "after" value is
  the trust evaluator's own answer, so it matches `computed_confidence` once
  the retraction lands. Read-only. See `docs/guides/trust-propagation.md` and
  `docs/plans/2026-12-11-retraction-preview.md`.
- Hidden premises (experimental, `semantic-temporal`):
  `AletheiaDB::hidden_premises(&HiddenPremiseQuery)` audits a namespace scope:
  it lists every conclusion still in force that the scope can see whose
  upstream derivation lineage reaches facts outside the scope, such as a
  `shared` conclusion derived from a note in an agent's private scratch. Each
  hidden premise carries its namespace and hop depth. Cursor-paged, read-only.
  See `docs/guides/derivation-lineage.md` and
  `docs/plans/2026-12-13-hidden-premises.md`.
- Stale premises (experimental, `semantic-temporal`):
  `AletheiaDB::stale_premises(&StalePremiseQuery)` lists every conclusion that
  is still in force but was derived (through derivation lineage) from a fact
  that has since been revised or retracted, or from another stale conclusion.
  Each entry names the stale premises, how and when they went stale, and how
  many premises are still fresh. Upstream conclusions come first, so the report
  is a re-derivation queue. Cursor-paged, read-only. See
  `docs/plans/2026-12-10-stale-premises.md`.
- Drift lineage (experimental, `semantic-temporal`):
  `AletheiaDB::explain_drift_alarm(alarm_id, LineageQueryOptions)` explains a
  per-entity drift alarm by its derivation lineage. It diffs the upstream
  closures of the two compared versions and names each upstream fact that was
  revised, added or dropped between them, with its hop depth and current
  status, nearest first. Read-only. See
  `docs/plans/2026-12-09-drift-lineage.md`.
- Confidence tripwire (experimental, `semantic-reasoning`):
  `AletheiaDB::confidence_tripwire(&TripwireQuery)` scans a changefeed window
  and reports every fact whose computed confidence crossed a threshold, with
  its value before and after and the upstream changes (and lineage hop depth)
  that moved it. Cursor-resumable, read-only. See
  `docs/guides/trust-propagation.md` and
  `docs/plans/2026-12-08-confidence-tripwire.md`.
- Post-quantum signatures for audit exports and erasure attestations (ADR-0073
  Phase 2). New artifacts are signed with `ed25519+ml-dsa-87` (both must
  verify) under the `default` crypto profile, or `ml-dsa-87` (FIPS 204) alone
  under `cnsa2`. The audit seed keeps its Ed25519 key and derives an ML-DSA-87
  key, so existing key files keep working. New:
  `ExportOptions::signature_scheme`, `AuditExport::verify_for_profile`,
  `verify_json_bytes_for_profile`, `AuditPublicKey::anchors`,
  `AletheiaDB::crypto_profile`, `aletheia audit-verify --crypto-profile`, and a
  `signature_scheme` field in the `audit_export` and `erase_subject` results.
- CNSA 2.0 hashing and key derivation under the `cnsa2` crypto profile
  (ADR-0073 Phase 3). Each new artifact records its own algorithm and existing
  ones keep theirs, so the `default` profile writes exactly what it did before.
  - Audit exports hash with SHA-384 (`chain.algorithm = "sha384-linked-v1"`,
    96-hex-character roots). `verify_for_profile(.., Cnsa2)` refuses a SHA-256
    chain with `AuditError::DigestNotPermitted`. The `audit_export` result and
    `aletheia audit-export` report `hash_algorithm`.
  - An `ml-dsa-87` erasure attestation signs a SHA-384 root.
  - A new provenance hash chain uses SHA-384 (store format version 2).
    `database_stats` reports the chain's `hash_algorithm`.
  - A new encrypted database derives its keys with HKDF-SHA384 and records it
    in `{persistence.data_dir}/key_derivation.state`. `enable_encryption`
    records the profile's KDF before its ledger, so a resumed enable derives
    the same keys. Rotation, disable, resume and crypto-shred use the recorded
    KDF.
  - `encryption.algorithm = "auto"` runs as AES-256-GCM.
  - New: `KeyDerivationAlgorithm`, `EncryptionConfig::key_derivation` (set by
    open, not read from TOML), `CryptoProfile::preferred_digest`,
    `CryptoProfile::resolve_encryption_algorithm`, `DigestAlgorithm::digest`,
    `audit::HASH_ALGORITHM_SHA384`, `audit::hash_algorithm_id`,
    `audit::hash_algorithm_digest`, `provenance_chain::ChainDigest` and
    `ChainHashAlgorithm`.

### Changed

- Every query is cheaper to plan, and every AQL statement is cheaper to parse:
  planner rules no longer copy a plan they do not change, and the AQL lexer
  matches keywords without a heap allocation. An AQL point lookup runs 21.7%
  fewer instructions end to end. Plans and results are the same (Issue #4046).
- Graph traversals (`db.query().start(..).traverse(..)`, AQL `MATCH` hops,
  the MCP `hybrid_query` hop) no longer build a path for each row when nothing
  reads it: a query without `with_provenance()` drops the path at the top of
  the plan, so the traversal now leaves `QueryRow::path` empty from the start.
  Queries with `with_provenance()`, a temporal align, or an edge variable
  still get the path. A 2-hop traversal workload makes 52% fewer allocations
  and runs 12.5% fewer instructions. `TraversalIterator` gains an
  `emit_paths` builder (on by default).
- `ORDER BY ... LIMIT k` (and `SKIP s LIMIT k`) in AQL and single-variable
  Cypher keeps only the first `k` (or `s + k`) sorted rows instead of sorting
  every matched row: most rows are compared once, against the largest row
  kept. The rows and their order are unchanged, ties included. A top-10 over
  4,157 nodes runs 77% fewer instructions. `ResultIterator` gains a
  `limit_hint` method with a no-op default; `LimitIterator` sends it to its
  input.
- Lineage closure queries (`downstream_lineage`, `upstream_lineage`, and the
  MCP `lineage_downstream` / `lineage_upstream` tools) no longer allocate for
  each fact they visit: the walk reuses its neighbour buffers. A blast-radius
  query over a 10,000-fact derivation graph makes 92.6% fewer allocations and
  runs 28% fewer instructions.
- History reads of an updated node or edge (`get_node_history`, the MCP
  `get_node_history` tool, and other reads that go through versions in order)
  now start from the cached previous write instead of walking the delta chain
  back to the anchor. Each update also stores a structural carry-forward
  version, which hid the cached write from the lookup. A history scan of 500
  nodes with 50 writes each runs 75% fewer instructions.
- A current-state `WHERE` that combines an equality with other conditions
  (`MATCH (n:Person) WHERE n.email = 'x' AND n.verified = true`) now uses the
  property scan, and the equality index when one covers the property, instead
  of building a row for every node of the label and filtering it. The planner
  already did this for a lone equality; an `AND` now fuses its first equality
  and keeps the other conditions as a filter. Rows are unchanged (openCypher
  three-valued `AND`), and `AS OF` / `BETWEEN` plans are not affected. On the
  Ledger conjunctive-filter harness, instructions fall 64% at 1,000 nodes, 68%
  at 5,000 and 70% at 20,000; `email = X AND verified = true` drops from 2.96M
  to 63K instructions per call and reads 1 node instead of 4,157.
- A Cypher `MATCH` that returns more than one variable now reads its first
  node from the equality index when the node has a string or bool equality on
  an indexed `(label, property)`, inline (`(a:Person {email: 'x'})`) or in
  `WHERE` (`a.email = 'x'`, `a.email = $e`). It used to visit every node in
  the database for that variable, so a one-row lookup cost grew with the
  graph. Rows are unchanged. A number does not use the index, because `=`
  also matches the other numeric type (`1` = `1.0`) and the index holds no
  floats. On the Ledger multi-variable harness, `MATCH (a:Person {email: 'x'})
  -[:KNOWS]->(b:Person) RETURN a.name, b.name` runs 69K instructions per call
  at 1,000 nodes and 75K at 20,000 (was 755K and 13.5M); the whole workload
  falls 60% to 62% at 1,000, 5,000 and 20,000 nodes.
- A `WHERE` with more than one equality now answers the one with an equality
  index from the index, whatever order the conditions are written in. The
  planner used to take the first equality: `WHERE n.status = 'pending' AND
  n.email = 'x'` with only `email` indexed walked every `Person` to match
  `status`. It now picks the indexed equality whose index holds the fewest
  nodes for its value and filters the rest. Rows are unchanged. On the Ledger
  harness with the indexed equality written second, instructions fall 72% at
  1,000 nodes, 84% at 5,000 and 86% at 20,000.
- A Cypher `MATCH` that returns more than one variable no longer copies its
  bound nodes for every edge it walks. It copied them for each edge, also for
  the edges that `WHERE` then dropped; it now copies them only into a row it
  keeps. Rows are unchanged. On the Ledger multi-variable harness, the
  friend-of-a-friend read `MATCH (a:Person)-[:KNOWS]->(b)-[:KNOWS]->(c) WHERE
  a.city = 'c' AND c.age > 40 ... LIMIT 20` runs 23% fewer instructions at
  1,000, 5,000 and 20,000 nodes, and the queries allocate 43% fewer blocks.
- A Cypher `MATCH` that returns more than one variable with `ORDER BY ...
  LIMIT k` (or `SKIP s LIMIT k`) now keeps only the `s + k` best rows while it
  orders them, instead of sorting every matched row and then cutting the list.
  Rows and their order are unchanged, ties included. On the Ledger
  multi-variable harness the friend-of-a-friend read (about 2,000 matched rows
  for `LIMIT 20` at 5,000 nodes) runs 10% fewer instructions at 1,000 nodes,
  15% at 5,000 and 19% at 20,000; the whole workload falls 8%, 12% and 15%.

- A multi-variable Cypher `MATCH` with `ORDER BY`, `SKIP` or `LIMIT` now
  builds result rows only for the rows it returns. It sorted, skipped and
  limited rows that were already projected, so `LIMIT 10` over 150 matches
  built 150 rows and dropped 140. Rows, their order and errors are
  unchanged: a `RETURN` that can fail, and `DISTINCT`, still project every
  row first. On `bolt_cypher_workload`, `execute_cypher` runs 22.3% fewer
  instructions and allocates 15.6% fewer heap blocks (17.7% fewer bytes).
- The temporal index allocates half as many heap blocks per node or edge. Each
  entity's valid-time and transaction-time timelines kept a hash map from
  version to position, and the entity kept a second hash map from `VersionId`
  to its slot, even for an entity with one version. Versions that arrive in
  time order (the write path and the startup rebuild) now need no position
  map, and the `VersionId` map is built only past 16 versions. Query results
  are unchanged. On `bolt_recovery_workload`, `AletheiaDB::open()` runs 6.7%
  fewer instructions and 15.9% fewer allocations, and holds 27.8% fewer heap
  blocks (10.3% fewer bytes) once open.
- A `BETWEEN` (valid-time range) query with a `WHERE` now tests each version
  inside the range scan instead of building a row for every version that
  overlaps the range and dropping most of them in a separate filter. The rows
  and their order are unchanged. On the Ledger `BETWEEN` harness, instructions
  fall 31% at 1,000 nodes and 16 to 18% at 3,000 and 6,000 nodes; the range
  scan stores 6,977 rows instead of 316,920.
- A temporal label scan (`AS OF ... MATCH (n:Label)`) over more than about
  5,000 nodes now stays in the historical reconstruction cache. The cache
  remembered evicted keys for only half its capacity, so a scan that came back
  to the same versions every statement lost each key before it returned and
  rebuilt almost every node's properties from its delta chain, although the
  versions fit in the cache. It now remembers them for its full capacity. On
  the Ledger `AS OF` harness, instructions fall 54% at 6,000 nodes and 56% at
  9,000; smaller fixtures are unchanged.
- Point-in-time reads (`AS OF`, `get_node_at_time`, `get_edge_at_time`) no
  longer collect every open transaction-time interval of an entity. Under
  valid-time supersession each update leaves one open interval, so the lookup
  cost grew with the entity's version count. The index now tests each
  valid-time hit's transaction-time entry directly. On the Ledger `AS OF`
  workload the lookup costs 46% fewer instructions and the whole query 24%
  fewer at 3,000 nodes; results are unchanged.

- **Property reconstruction starts from a cached ancestor** (Issue #3960). On
  a cache miss, the walk looks in the caches for a predecessor that is a
  delta. It also looks for each ancestor that is not in the hot tier. It
  stops at the first hit. A scan in version order applies one delta per read,
  not up to `anchor_interval - 1` (-13% in `reconstruction_scan/sequential`).
  If an ancestor older than the cached one is gone, the read now succeeds,
  where before it gave `MissingAnchor`. `CacheMetrics` has a new public field,
  `partial_cache_hits` (a subset of `full_reconstructions`). Code that makes a
  `CacheMetrics` with a struct literal must set it.
- Cypher `MATCH` patterns with a `WHERE` on the first node are faster. The
  evaluator now sorts the first-node candidates by id after the `WHERE` removes
  the nodes that fail it, not before. Results and row order do not change. On
  the `bolt_cypher_workload` example, instructions decrease by 12%.
- AQL `WHERE` filters are faster. A filter now looks up each property key in
  the global string interner once per query, not once per row. Results do not
  change. On the `bolt_aql_workload` example, instructions decrease by 13%.
- **`cnsa2` lifts its encryption-at-rest and provenance-chain refusals for new
  databases** (ADR-0073 Phase 3). It still refuses an existing HKDF-SHA256
  database (open it under `default`, disable encryption, and enable it again
  under `cnsa2`), an existing SHA-256 chain (move it aside to start a SHA-384
  one), ChaCha20-Poly1305, and the passphrase, KMS and Vault key providers. A
  database without index persistence has nowhere to record its KDF, so `cnsa2`
  refuses encryption on it. Releases before this one can't read a `cnsa2`
  database's chain or keys.
- Breaking (Rust API): `KeyDerivation::new` takes the KDF. Provenance-chain
  digests are `ChainDigest` (32 or 48 bytes) instead of `[u8; 32]`:
  `version_leaf`, `tx_digest` and `genesis_digest` take a `ChainHashAlgorithm`,
  `from_hex` returns `Option<ChainDigest>`, `ChainHead::genesis` and
  `ProvenanceChain::open` take the hash for a new chain, and
  `ProvenanceChainStats` has `hash_algorithm`. `AuditVerification` has
  `hash_digest`.

- **Float `=` is exact in `WHERE`.** AQL, single-pattern Cypher and SQL
  compared floats with an absolute `f64::EPSILON` tolerance, so values near
  zero that differ (`1e-300` and `2e-300`) matched each other, and `= Infinity`
  matched nothing. `=`, `<>` and `IN` now use IEEE 754 equality, like
  openCypher, multi-pattern Cypher and the label + equality scan: `NaN` equals
  nothing and `-0.0 = 0.0`. Whether a row matches no longer depends on the
  query plan. If you relied on the tolerance, compare a range instead
  (`n.x >= a AND n.x <= b`).
- The audit-export artifact is format 3. Format-2 (Ed25519) artifacts and
  attestations recorded before this change still verify. A format-3 artifact
  needs a verifier from this release.
- `AuditPublicKey::to_hex` returns the Ed25519 key then the ML-DSA-87 key
  (5248 hex characters); `from_hex` also takes a 32-byte Ed25519 or a
  2592-byte ML-DSA-87 key. A trusted key anchors an artifact when every part
  it has is in the artifact's key (an ML-DSA-87-only artifact may omit the
  Ed25519 part).
- `ErasureAttestation::signature` is a `Vec<u8>` and the struct has a `scheme`
  field.
- The default `audit-export` feature now builds aws-lc-rs (aws-lc-sys, a C
  library) for ML-DSA-87.

- The Cypher multi-variable `MATCH` evaluator resolves the property keys its
  `WHERE`, `RETURN` and `ORDER BY` read to interned ids once per statement,
  instead of hashing each key through the global interner on every property
  read (`bolt_cypher_workload`: query-phase instructions -17.1%).
- A query-engine traversal (AQL `MATCH (a)-[...]->(b)`, `QueryBuilder`) lists each hop's
  neighbors into one buffer that it reuses for the whole query, instead of a
  new, growing `Vec` per expanded node (`bolt_aql_workload`: instructions
  -8.0%, heap allocations -21.3%).

### Fixed

- Two live handles on one data directory no longer lose a committed write.
  Both used to open, hand out the same ids and acknowledge their commits, and
  the next open kept only one of them. Every open now takes a file lock, and a
  second one, from the same process or another, is refused with
  `StorageError::DatabaseLocked` (`FAILED_PRECONDITION`). A setup that opened a
  directory twice, such as a CLI command against the directory of a running
  server, must close the other handle or use the daemon. See ADR-0077
  (Issue #4030).
- The `delete_node` and `delete_edge` tool descriptions, the `apply_batch`
  schema and the guides no longer say that a delete's `valid_time` records when
  a fact stopped being true. A delete withdraws the fact at every valid time,
  and its `valid_time` only dates the deletion record. The descriptions now
  send callers to `retract_node` / `retract_edge` to end a fact. No behavior
  changed (Issue #4002).
- A query with a one-dimension `AS OF` follows the edges at that time (Issue
  #4003). Cypher `AS OF VALID_TIME` or `AS OF SYSTEM_TIME` alone, and the Rust
  `as_of_valid_time` / `as_of_transaction_time` builders, walked the current
  edges: `MATCH (x)-[:E]->(y) AS OF VALID_TIME '2003-01-01'` returned an edge
  that began in 2010 and missed one that ended in 2005. Lookups by node id and
  vector searches ignored a one-dimension `AS OF` in the same way. The
  dimension that is not given is now, as documented. A vector search under a
  one-dimension `AS OF` therefore needs a temporal vector index, as it already
  did with both dimensions.
- `aletheia-daemon` `/mcp` describes its tools and accepts the documented
  arguments (Issue #4009). 68 of 74 tools were listed with an empty argument
  schema, and flat arguments were refused, or ignored on reads:
  `count_nodes {"label": "A"}` counted every label. `/mcp` now lists the stdio
  server's input schemas and takes the same flat arguments. The old wrapped
  shape (`body`, `query`, `id`) still works. Also fixed there: a number or
  boolean `property_value` on `list_nodes` matched nothing, and six reads
  (`get_belief_revisions`, `list_drift_monitors`, `query_drift_alarms`,
  `contradiction_genealogy`, `find_contradictions`, `trust_breakdown`) ignored
  the token budget. `GET /nodes` gains `property_value_json` for a value that
  is not a string.
- Point-in-time restore no longer panics in debug and test builds when the WAL
  window writes one node or edge more than once, for example two updates, or an
  update and then a delete (Issue #4024). The temporal index is now detached
  during the replay and brought up to date after it. On a replica, an update
  of an older fact now also closes the previous version in the temporal index;
  reads were correct before, because they check storage.
- A point-in-time restore that fails, by an error or a panic, removes the
  `indexes/` and `wal/` directories it created, so the same restore can be
  tried again.
- AQL `RETURN COUNT(*)` answers one row with a `count` column, as the query
  language design documents. The converter dropped the call, so the query
  returned every matched node instead of the number (4,157 whole nodes for
  "how many people are there" on a 5,000-node graph). `COUNT(n)` counts the
  matched rows too, and `COUNT(n.key)` counts the rows whose node stores a
  non-null `key`. `COUNT` of a literal, of an undeclared variable or of a
  relationship property is now an error instead of a list of rows.
- An MCP tool that takes no `as_of_valid_time` / `as_of_transaction_time`
  refuses them with `INVALID_ARGUMENT` and names the tool to use (#4045).
  Before, `get_node`, `list_nodes`, `get_outgoing_edges`,
  `get_incoming_edges`, `find_similar`, `hybrid_query` and others dropped the
  key and answered with the current state, and six descriptions said that the
  keys work. `aletheia-daemon` refuses them too: on every tool over `/mcp`,
  and on the node, edge, vector, semantic and `query` reads over HTTP. `null`
  still counts as absent.
- `diff_node_versions` / `diff_edge_versions` (MCP) with a `version_number` in
  place of a `version_id` say so and list the ids the entity has, under
  `details.versions` (#4045). An id that belongs to another entity is now
  `NOT_FOUND`, not `INTERNAL`.
- The Parquet guide said that a current-state round trip keeps
  `AS OF VALID_TIME` answers. It does so only at or after each entity's current
  `valid_time`; the guide now says that and points to the history round trip
  (#3990). `nodes_from_parquet` and `edges_from_parquet` now refuse a history
  export, which they used to load as one entity per row.
- `aletheia-daemon` applies the provenance filter (`provenance_source`,
  `provenance_sources`, `min_confidence`, `include_unattributed`) on
  `get_node`, `list_nodes`, `get_outgoing_edges`, `get_incoming_edges`,
  `traverse`, `find_similar` and `hybrid_query`, over REST and `/mcp`. It
  dropped the parameters and returned unfiltered facts, so a client that asked
  for `min_confidence=0.9` got low-confidence facts with no sign that the
  filter was ignored. An invalid filter is now `INVALID_ARGUMENT` (Issue #4008).
- AQL `WHERE` tests the node each condition names. A condition on any node
  but the last of a `MATCH` pattern tested the last node instead:
  `MATCH (n:Person)-[:KNOWS]->(f:Person) WHERE n.age = 10` returned the
  friends who are 10. The same applied to `source(n)`, `confidence(n)`,
  `reason(n)` and `provenance(n)`. **This changes results**: a query that
  relied on the old behavior must name the last node (`f.age = 10`). One
  condition that names two nodes (`n.age = 10 OR f.age = 20`), or a variable of an
  earlier comma-separated pattern, is now an `UnsupportedFeature` error
  instead of a wrong answer. Conditions on the first node also run before the
  traversal, so nodes that fail them are not expanded (Issue #3977).
- AQL `RETURN` answers with the variable it names (Issue #4001).
  `MATCH (a:A)-[:E]->(b:B) RETURN a` returned `b`, the last node of the
  pattern, and so did `RETURN a.name` and `RETURN a, b`. Now `RETURN a` returns
  `a`, `RETURN a, b` returns a row with both, and `RETURN r` returns the
  relationship. `ORDER BY a.x` and `COUNT(a.x)` read `a` too, and
  `RANK BY SIMILARITY` ranks the returned node. **Behavior change:** a `RETURN`
  or `ORDER BY` that names an undeclared variable, or a relationship of a
  multi-hop or variable-length pattern, is now an error instead of a wrong row.
- The HTTP `execute_query` operation returns the values of a computed row.
  `RETURN COUNT(*)` answered `{"null": true}`; it now answers
  `{"columns": {"count": 3}}`. A row with several variables has `bindings`.
  Python `execute_aql` and `execute_cypher` rows have the same `columns` and
  `bindings` keys (Issue #4029).
- `aletheia-daemon` sets `isError: true` on a failed MCP tool call, as the stdio
  server does. Failures such as `NOT_FOUND` or a refused `delete_node` came back
  from `/mcp` (and the `ALETHEIADB_DAEMON_URL` relay) as `isError: false`. The
  result text and the REST responses do not change (Issue #4010).
- A retracted node no longer keeps its unique-constraint value reserved.
  Creating a new node with that value failed with `CONSTRAINT_VIOLATION`
  naming the retracted node until the process restarted (Issue #4081).
- **Security (multi-tenancy):** deleting a durable tenant now deletes its data.
  `TenantManager::delete_tenant` used to remove the tenant directory while the
  tenant's database was still open, and the database's final index persist
  wrote the deleted tenant's indexes back. A tenant created later under the
  same id read the deleted tenant's nodes. The directory is now removed when
  the database closes. Until then `create_tenant` / `restore_tenant` with that
  id answer `AlreadyExists`, and a directory left at an unregistered id's path
  is moved to `tenants/.orphaned-{id}-{micros}` instead of being opened.
- `lineage_upstream` / `lineage_downstream` (MCP and `aletheia-daemon`
  `POST /lineage/*`) now cap `limit` and `offset` at 10,000 each, like every
  other paginated read tool. Before, any value walked and serialized a fact's
  whole derivation closure in one call.
- MCP node and edge bodies (`create_*`, `update_*`, `get_*`, `get_*_at_time`,
  `list_nodes` and every other tool that returns a node or edge) now carry
  `version_id`, the fact version the body shows, so a client can pass it
  straight to `derived_from` as the derivation-lineage guide describes
  (#4043). Before, only `get_*_history` and `batch_write` returned it. A
  structural version (ADR-0061) reports the write it restates; Rust callers
  get the same mapping from `AletheiaDB::node_fact_version` /
  `edge_fact_version`.
- The first `AletheiaDB::open` of a new path no longer prints
  `Warning: Failed to load manifest: Missing required index file: manifest.idx`
  to stderr. A directory with no index files yet is a first run, not a fault;
  `IndexPersistenceError::is_not_found()` now covers `MissingIndex`. The
  README's first program printed it on every first run.
- `preview_retraction` and `confidence_tripwire` (experimental,
  `semantic-reasoning`) no longer miss a conclusion that cites an older version
  of an intermediate fact whose newer version derives from the retracted or
  changed fact (#4042). Both now take their candidates from trust reach. The
  preview also stops counting, as `unchanged`, facts the evaluator never reads
  the target for, and `MAX_DOWNSTREAM_PER_VERSION` is gone from both modules.
- History no longer loses a version when a version id is used two times
  (Issue #4072). Storage replaced the old version, with no error, and counted
  it again, so `stats()` drifted (and panicked in a debug build). Storage now
  refuses the id with `InconsistentState` and changes nothing. A commit that
  meets it fails before its WAL append, and later commits go on.
- WAL replay no longer reuses a version id (Issue #4072). A create does not log
  its id, and replay could give it the id that a later update or delete logs,
  when transactions took their ids in one order and committed in another. That
  update was then missing from history after a crash, a point-in-time restore,
  or on a replica. Replay now skips the logged ids, and records an operation
  whose id is in use under a new one.
- Opening a database fails if its version-history file does not restore. It
  used to print a warning and open with part of the history, which the next
  persist then wrote over the file (Issue #4072).
- `aletheia verify` no longer reports tampering on a database that nobody
  changed (Issue #4143). The WAL did not log the version id of a new node or
  edge, so a crash recovery, a point-in-time restore or a replica could give it
  another id than the one the provenance chain sealed and the client was told.
  A `derived_from` that cited the old id then answered `NOT_FOUND`, or could
  name another fact. The WAL now logs the id and replay uses it.
  **WAL format change:** new segments have version 17 (18 when encrypted). This
  build reads all older segments. A 0.4.0 build refuses a directory
  after this build has written to it (`Unsupported WAL version: 17`), so copy
  the directory before the upgrade if you may need to go back. Creates that an
  older build wrote have no logged id and can still get a new one at replay.
  Primary and replicas can be upgraded in any order (replication protocol
  version 3). Rust: `WalOperation::CreateNode` and `CreateEdge` have a new field
  `version_id: Option<VersionId>`. See ADR-0078.

- Links in `docs/FEATURES.md` open their guides again. They were written from
  the repository root, so 54 of them pointed at `docs/docs/...` and 404'd on
  GitHub. Three anchors into `CLAUDE.md` and the changelog's missing
  `CONTRIBUTING.md` link are fixed too. `tests/documentation_validation.rs`
  now fails on a dead relative link or heading anchor in a living doc.

- `DurabilityMode::Async` writes no longer stall behind the flush timer. When
  a writer's WAL stripe filled, the append slept until the background
  flusher's next tick while it held the commit lock, so one writer committed
  at most one stripe (1,024 entries) per `flush_interval_ms`: about 340
  write transactions per second at a 1 s interval, about 3,400 with the
  `bulk_import()` preset. A full stripe now wakes the flusher. A 12k-write
  single-threaded build at a 1 s interval went from 34 s to under 0.1 s
  (`backpressure_naps` 30,258 to 37). `ConcurrentWalSystem::backpressure_naps()`
  counts the waits.

- `aletheia export --mode history` now writes the carry-forward slices that
  a later `valid_time` update leaves (ADR-0061). Before, the believed slice
  over the superseded interval was missing, so the guide's DuckDB query counted
  the entity twice for a current date. The new `structural` column marks these
  rows, and their `version` is null. This is a schema change: a new column,
  and a nullable `version`. The `*_versions_exported` counts now include
  these rows. The guide's query now adds `transaction_to IS NULL`. (Issue #3989)
- MCP writes no longer drop a property value that is a JSON object
  (Issue #3978). `create_node`, `update_node`, `create_edge`, `update_edge`,
  `create_node_with_embedding` and `apply_batch` dropped an object value, and
  each object element of an array, and reported success. They now refuse the
  call with `INVALID_ARGUMENT`, name the key in the message and in
  `details.key`, and store nothing. The MCP and HTTP surfaces now use one
  converter (`src/core/property/json.rs`), so MCP also gets the HTTP depth,
  array-size and vector-dimension limits. The `property_value` lookup refuses
  the same values. The MCP message changes from `Invalid properties: …` to
  `Invalid property '<key>': …`. The HTTP error for a bad property value now
  also has `details: {field, key}`. A refused write no longer uses interner
  capacity. A scalar inside exactly 100 nested arrays was stored through MCP;
  it is now refused.
- HTTP `find_node` no longer skips a property filter that it cannot use (an
  array or an object) and returns unfiltered rows. It now returns
  `400 INVALID_ARGUMENT` with `details.key` (Issue #3978).
- A string property no longer comes back as another string after a restart
  (#4021). The background worker saved the string interner in the live order
  of the current process, while graph and temporal index files from an
  earlier process stayed on disk. After a kill, the next open resolved their
  interner ids to other strings, with no error. Each index directory now keeps
  an append-only string table: a save keeps every string at its file position,
  and index files store those positions. File formats do not change.
- The MCP `update_node` and `update_edge` schemas said "replaces all existing
  properties". The update merges. The text now says so, and says that `null`
  is stored and does not remove a key (#3980).
- AQL `AS OF` and `BETWEEN` now accept ISO 8601 and bare-date literals.
  They accepted only microseconds before (Issue #3979).

- AQL and Cypher `AS OF` / `BETWEEN` queries with a property-equality `WHERE`
  (`WHERE n.name = 'x'` or `MATCH (n:Label {name: 'x'})`) now match the
  properties each node had at that time. The planner had fused the filter
  into a current-state `PropertyScan`, which dropped the temporal clause and
  answered from present-day data. These queries now plan as
  `Filter` over `TemporalNodeScan` and cost a scan of the node history; see
  `docs/performance/ledger/asof-property-scan.md`.

- A reopen no longer reuses a version id (Issue #3967). At startup, index
  persistence and checkpoint recovery seeded the version id generator from
  the maximum raw id. A structural id has bit 62 set, so it was the maximum.
  The seed removed the tag and went below a later ordinary id. The next write
  overwrote that version, for example an edge retraction. A debug build
  panicked with "Edge counter invariant violated". The seed now strips the tag
  from each id before it takes the maximum. WAL replay was already correct.
  Also, `IdGenerator` moves a seed in the tag range up, never down to a low
  id. An exhausted `IdGenerator` stays exhausted. Before, after 1000 failed
  calls it wrapped to 0.
- The WAL segment decoder does not call `unwrap` or `expect` on segment bytes
  (Issue #3963). Checked readers read each field and return `CorruptedData`
  for a short buffer. Non-test builds deny `unwrap` and `expect` in the
  decoder. Before, a corrupt encrypted frame length could overflow the offset
  on 32-bit targets and cause a panic during recovery.
- `MigrationService::start` and `stop` do not panic when another thread
  panicked while it held a lock (Issue #3962). The locks are now `parking_lot`
  locks, which do not poison. If the OS cannot start the worker thread, `start`
  leaves the service stopped. `Drop` does not join a worker that did not stop
  in `DROP_TIMEOUT` (5 s). Before, `Drop` could block forever.
- Getting Started guide: section 8 (vector search) no longer re-creates `db`,
  so a reader who runs the guide top to bottom no longer fails at section 10
  with `EdgeNotFound` when deleting the edge from section 3. The first-use
  Rust snippets of `README.md`, `quickstart.md` and `getting-started.md` are now
  built and run in a clean-room project by the Quickstart workflow
  (`just onramp-snippets`).
- Cypher reads float literals with an exponent (`1e-300`, `6.022E23`). Before,
  the lexer stopped at the `e` and the query failed to parse.
- Cypher inline relationship properties (`MATCH (a)-[:R {w: 1}]->(b) RETURN b`)
  now constrain the relationship. Before, a single-variable query tested them
  against the node the traversal reached, so it returned the wrong nodes. Such
  patterns now run through the multi-variable pattern evaluator.
- `time::to_iso8601` returns RFC 3339 UTC with microseconds
  (`2021-01-01T00:00:00.123456Z`). It returned Rust's `SystemTime` debug text
  (`SystemTime { tv_sec: …, tv_nsec: … }`), which reached the MCP `traverse`
  `as_of_*` fields, `list_changes` time ranges, namespace `created_at` and
  the experimental temporal narratives.
- `QueryBuilder::valid_time_between`, `transaction_time_between` and `between`
  do not panic on an invalid range (start after end, or a timestamp above
  `MAX_VALID_TIMESTAMP`). `execute` and `AletheiaDB::execute_query` return
  `Error::Temporal` (`INVALID_ARGUMENT`). Before, the builder called
  `unwrap()` and the process panicked.
- An AQL `AS OF` traversal now follows an edge that was deleted after the
  `AS OF` time. Before, it read candidates from the current adjacency only, so
  it did not find the edge. It now reads them from the temporal adjacency index, as
  the MCP `traverse` tool does (#3964). Cypher `AS OF` traversals, Cypher
  `OPTIONAL MATCH`, and `ALIGN` under an outer `AS OF` get the same fix.

## [0.4.0] - 2026-12-06

This is a correctness release. Its main fix: AS OF (time-travel) traversals
returned no edges after a restart, because startup replaced the temporal
adjacency index with an empty one. It also fixes lost updates under snapshot
isolation, acknowledged writes that a WAL reopen could drop, a `flush()` that
could return before the data was on disk, and an open that could fail after a
crash. It has one breaking change (`WHERE` null semantics, below), so under
0.x SemVer it is a minor bump. MSRV is unchanged: Rust 1.92 for the root
crate, Rust 1.97 for `http-server` and `aletheia-server`.

**Upgrading from 0.3.x?** Read the [0.3 → 0.4 migration guide](docs/guides/migration-0.3-to-0.4.md).
In short:

- A 0.3.0 data directory opens in place. The WAL, index-persistence,
  cold-storage, `.albk` backup and replication formats are unchanged.
- **`WHERE` follows openCypher null rules** in AQL, single-pattern Cypher and
  SQL. `n.k <> 1`, `NOT n.k = 1` and `NOT n.k IN [...]` no longer match a node
  without `k`. Add `OR n.k IS NULL` where you relied on the old result.
- `AletheiaDB::with_config` no longer writes a WAL to `./aletheiadb/wal`. Use
  a persistent constructor if you relied on that directory.

Highlights:

- **AS OF traversals survive a restart.** Restarts no longer empty the
  temporal adjacency index, and AS OF scans no longer stop early after an
  edge update.
- **No lost updates.** The first-committer-wins check runs again under the
  commit clock.
- **No dropped acknowledged writes.** `with_wal_config` and `with_full_config`
  replay an existing WAL, and every WAL drainer drains under the writer lock.
- **Post-quantum groundwork.** `crypto_profile = "cnsa2"` and the `pq-tls`
  feature ([ADR-0073](docs/adr/0073-post-quantum-crypto-profile.md)).
- **Temporal vector snapshots on disk.** No HNSW build at commit or open
  ([ADR-0072](docs/adr/0072-temporal-vector-snapshot-tiers.md)).

### Added

- `crypto_profile` config (`"default"` or `"cnsa2"`), the first step of the
  post-quantum migration. `cnsa2` permits only the NSA CNSA 2.0 suite, and
  opening a database refuses a configuration that uses anything else, with a
  `FailedPrecondition` that lists each component. `default` changes nothing.
  New: `aletheiadb::crypto_profile`, `AletheiaDBConfigBuilder::crypto_profile`.
  See [ADR-0073](docs/adr/0073-post-quantum-crypto-profile.md).
- Post-quantum TLS (`pq-tls` feature, ADR-0073 Phase 1). The Vault client, the
  MCP daemon relay and the sharding RPC client now use rustls on `aws-lc-rs`
  and offer `X25519MLKEM768` first (they used `ring`, with classical groups
  only). The replication feed gets TLS with `[replication.tls]`
  (`ReplicationTlsConfig`), with the groups of the database's
  `crypto_profile`. Under `cnsa2`, connections offer only `MLKEM1024` over
  TLS 1.3, the sharding client refuses `http://`, and replication is
  permitted with TLS. New: `aletheiadb::crypto_profile::tls`,
  `RpcConfig::crypto_profile`, `ReplicationServer::start_with_tls`,
  `TcpSource::with_tls`, `CryptoProfile::check_encryption`,
  `CryptoProfile::check_key_provider`.

### Changed

- Temporal vector index: a snapshot is now a change record, not an HNSW. A
  commit and an open build no snapshot HNSW. The newest `recent_window`
  snapshots stay in memory. Older snapshots go to a spill file on disk. An
  as-of search scans a small snapshot or builds an HNSW on first use, through
  a bounded cache. An open keeps the rebuilt snapshots in memory, and a
  background job moves the old ones to disk (`spill_backlog`). With encryption at rest, all snapshots stay in memory. In a
  database, the temporal index uses the live HNSW of the vector index when the
  HNSW configs are equal, so each write inserts one time. Configure with
  `VectorIndexConfig::temporal_tiers` (`SnapshotTierConfig`). New:
  `AletheiaDB::temporal_vector_tier_stats`, `TemporalVectorIndex::with_tiers`,
  `TemporalVectorIndex::tier_stats`. See
  [ADR-0072](docs/adr/0072-temporal-vector-snapshot-tiers.md).
- `MemoryStats::changes_accumulated_size` now counts the changes since the
  last snapshot, and `snapshots_since_full` counts the snapshots in memory.
- **Breaking:** `WHERE` in AQL, single-pattern Cypher and SQL now uses
  openCypher three-valued logic, as multi-pattern Cypher already did. A
  missing or null property is null, so `n.k <> 1`, `NOT n.k = 1` and
  `NOT n.k IN [...]` no longer match a node without `k`, and a range or
  string comparison between incompatible types is null rather than false
  (so `NOT` no longer turns it into a match). Use `IS NULL` to select missing
  properties. See `docs/query-language-design.md`.

### Fixed

- An open could fail with `Temporal(InvalidTimeRange)` after a crash or a
  hard stop. Background persistence reads the manifest LSN before it saves
  the history, so the saved history can hold a create and a later delete or
  retraction while WAL replay starts before the create. Replay then closed
  the later head at an earlier transaction time. Replay now skips the
  history side of an operation whose entity head was recorded after it, and
  an edge update whose edge a later delete removed from current storage
  takes its endpoints from history.
- Snapshot isolation lost updates under concurrent read-modify-write. The
  first-committer-wins check ran only before the commit lock, so a
  transaction that committed in between was not seen; it now runs again under
  the commit clock. It also treated a version committed at the reader's
  snapshot stamp as visible, though reads treat it as invisible; such a
  version is now a conflict. The delete-orphan write-skew check had the same
  off-by-one and could orphan an edge.
- `WriteTransaction::get_node` / `get_edge` returned `NotFound` for an
  entity another transaction had updated since the snapshot. They now return
  the snapshot version, as `ReadTransaction` does.
- SQL `IS NULL` missed absent properties and `IS NOT NULL` matched them. AQL
  `IS NULL` missed properties stored as null.
- AS OF traversals (`get_outgoing_edges_at_time`,
  `get_incoming_edges_at_time` and the queries built on them) returned
  nothing for edges written before a restart. Startup replaced the temporal
  adjacency index with an empty one after it had loaded and replayed it. It
  is now rebuilt from the edge versions, keeping loaded entries for versions
  in the cold tier.
- AS OF traversals missed an edge when another edge of the same node had a
  closed valid time (any edge update leaves one). The scan stopped at the
  first entry that ended before the query time, but entries are sorted by
  `valid_from` only.
- `AletheiaDB::with_wal_config` / `with_full_config` started empty on a WAL
  directory that already held entries, handed out ids the WAL had used, and
  the next recovering open dropped those acknowledged writes. They now replay
  the WAL. `AletheiaDB::with_config` is ephemeral like `AletheiaDB::new`; it
  used to write to `./aletheiadb/wal`, shared by every caller in the working
  directory.
- `delete_node_cascade` could fail with a non-retriable
  `ValidTimeBeforeEntityCreation` when a concurrent transaction committed an
  edge to the node after the cascade's snapshot. It now reports the Issue
  #3416 write-skew (`ValidationFailed`), the same error the commit-time check
  gives, so the caller can retry with a fresh snapshot (#3949).
- `delete_node_cascade` failed with `EdgeNotFound` when the same transaction
  had already deleted one of the node's committed edges (for example by
  cascading the other endpoint).
- Dropping a database opened with index persistence blocked for up to a
  second while the persistence worker finished its poll sleep.
- Cypher rejected negative number literals (`WHERE n.k = -1`,
  `CREATE (n {k: -1})`, `SET n.k = -1`, a negative similarity threshold) with
  a parse error.
- AQL, SQL and single-pattern Cypher range comparisons (`<`, `<=`, `>`, `>=`)
  were always false between an integer and a float, and between strings.
  They now compare numerically and lexicographically, as multi-pattern
  Cypher already did.
- `crypto_profile = "cnsa2"`: `enable_encryption` and `rotate_index_keys` did
  not run the profile check, so a database could turn on at runtime what
  open refuses. Both now return the same `FailedPrecondition`.
- WAL: `ConcurrentWalSystem::flush()` could return `Ok` before an earlier
  append was on disk. The background flusher drained the ring outside the
  segment writer lock, so a `flush()` that ran between that drain and the
  write found the ring empty and returned. Every drainer now drains under the
  writer lock and holds it until the drained entries are written. The
  `FlushThread` loop and the Synchronous-mode flush after a backpressure
  timeout drained the same way and are fixed too.
- TypeScript SDK: the package name in the repo is now `@aletheiadatabase/client`,
  the name it is published under on npm. The README, `package.json` and doc
  comments said `@aletheiadb/client`, which does not exist on npm, so
  `npm install @aletheiadb/client` failed. The SDK is bumped to 0.2.1 so the
  npm page shows the corrected README. No code change.

## [0.3.0] - 2026-12-01

This release ships the 71 trunk commits since 0.2.0. It has breaking public-API
and wire changes (see Breaking changes below), so under 0.x SemVer it is a
minor bump. MSRV: Rust 1.92 for the root crate (unchanged), edition 2024. The
`http-server` feature and the `aletheia-server` daemon crate need Rust 1.97
(autumn-web 0.11). License: MIT OR Apache-2.0.

**Upgrading from 0.2.x?** Read the [0.2 → 0.3 migration guide](docs/guides/migration-0.2-to-0.3.md).
In short:

- A 0.2.0 data directory opens in place. No WAL drain is needed.
- **Upgrade replicas before the primary.** The replication protocol is now
  version 2.
- **Do not downgrade** after 0.3.0 has written to a data directory. An older
  binary cannot read the new `AbortTx` WAL record, and a 0.2.0 binary cannot
  read a 0.3.0 `.albk` backup.

Highlights:

- **Append-only valid-time supersession** (ADR-0061). An update with
  `valid_from = t` no longer hides the earlier version's valid-time prefix.
  As-of reads between two versions now return the earlier version.
- **Background adjacency maintenance** (ADR-0060). Adjacency reads now reach
  the frozen-CSR fast path.
- **Lock-free snapshot reads.** Readers no longer take the commit-clock mutex.
- **WAL hardening.** Abort records for post-append failures, bounded foreground
  waits, no false durability acknowledgements on
  a failed flush, and replicas that skip recorded LSN holes.
- **HTTP servers on autumn-web 0.11.** Framework errors use the #3234
  envelope, and both servers have native per-principal rate limiting.
- **Progressive MCP catalog.** The daemon's `/mcp` lists 13 core tools plus
  `search_tools` and `call_tool` by default.
- **Vector indexes survive backup and reopen.** `.albk` records the vector and
  temporal vector index configs, and the temporal vector index rebuilds from
  history.
- **`cargo audit` is clean** with no ignores.

### ⚠️ Breaking changes

- HTTP errors that the framework answers before a handler runs now use the
  #3234 envelope on both HTTP servers (Issue #3915). Status codes are
  unchanged; the bodies were `application/problem+json`, `text/plain`, or
  empty. Affected:
  - 404 unknown route;
  - 405 wrong method;
  - 413 body cap;
  - 400 / 415 / 422 body rejections;
  - bad `Host`;
  - 503 request deadline or load shedding.

  A client that parsed problem+json fields (`type`, `title`, `detail`) should
  read `error.code` / `error.message`. See the table in
  `docs/guides/mcp-query-tool.md`.
- `aletheiadb::http::RateLimitConfig::default()` is now **disabled**, and
  `RateLimitConfig::new` enables it. Before, nothing enforced the config. An
  explicit `ServerConfig::builder().rate_limit(RateLimitConfig::new(..))` now
  turns rate limiting on.
- `aletheia-server` (daemon crate): the `tower-governor` limiter is gone.
  Removed: `security::rate_limit::{governor_layer, RateLimit, RateLimitGc,
  spawn_gc_task, RATE_LIMIT_GC_INTERVAL, SpikeGovernorLayer}` and the
  `tower_governor` / `governor` dependencies. `SecurableApp::with_body_limit`
  is now `with_framework_config(&SecurityConfig)`. A `RateLimitSettings` with
  a zero rate or burst is refused by `validate_startup`; it used to silently
  mean "no limit".
- `FetchOutcome::Entries` has a new field, `skipped: Vec<LsnRange>`
  (Issue #3897). Code that builds this variant must set it (`Vec::new()` for a
  dense batch). Code that destructures it without `..` must change too. New
  public type: `LsnRange`. The TCP replication `PROTOCOL_VERSION` is now 2.
- The root crate's `http-server` feature now uses autumn-web 0.11.0 (was 0.4).
  The whole workspace now links one autumn-web. Affects you only if you use
  `aletheiadb::http` from tests: `autumn_web::test::TestApp::from_router` now
  takes the router's autumn `AppState` as a second argument. Use the new
  `aletheiadb::http::build_test_client` / `build_test_client_with_auth`, which
  build the `TestClient` with the state the router was built with.
  `build_test_router*` are unchanged. The `maud` autumn feature is no longer
  enabled, since the autumn 0.2 bug it worked around is gone. The legacy server
  needs Rust 1.97 (autumn-web 0.11's MSRV).
- The `aletheia-server` daemon no longer allows a wildcard (`*`) CORS origin,
  including the one autumn's `dev` profile sets. List browser origins
  explicitly with `AUTUMN_CORS__ALLOWED_ORIGINS`.
- `StorageError` is now `#[non_exhaustive]` and has a new variant,
  `WalBackpressureTimeout(WalBackpressureTimeout)` (Issue #3800). An exhaustive
  `match` on `StorageError` outside this crate needs a `_` arm. The
  ring-buffer-full append timeout no longer returns `StorageError::WalError`:
  code that matched its text must match the new variant. A batch that can
  never fit now returns `StorageError::CapacityExceeded`. New public types:
  `core::error::WalBackpressureTimeout` and `core::error::WalDrainer` (both
  `#[non_exhaustive]`).
- WAL config structs gained fields (Issue #3798), so exhaustive struct-literal
  construction that names every field no longer compiles — add
  `..Default::default()`, or use the builders. Affected:
  `ConcurrentWalSystemConfig` (`max_append_block_ms`, `acquire_timeout_ms`),
  `ConcurrentWalConfig` (`max_append_block_ms`), and `GroupCommitConfig`
  (`acquire_timeout_ms`). `crate::config::WalConfig` gained the same two
  fields, but it is `#[non_exhaustive]`, so it was never built that way.
  Every new field defaults to the pre-#3798 behavior for a healthy system, so
  this is a compile-time break only — see Added/Changed below for what the
  fields do.

- **BEHAVIORAL:** valid-time updates are append-only supersessions (PR
  #3852, ADR-0061). Results change for these reads:
  - An as-of read at a valid time between two versions returns the earlier
    version. It returned `NodeNotFound` / `EdgeNotFound` before.
  - Cypher `BETWEEN` returns each distinct state an entity is currently
    believed to have across the range. An update A → B inside the range now
    gives `["A", "B"]`; it gave `["B"]` before.
  - Raw storage counts (`stats()`, `historical_stats()`,
    `get_node_versions()`) include the new structural versions. An ordinary
    update stores 2 versions and a backfill stores 3. Anchors land about every
    5 writes, not every 10.
  - `get_*_history`, `get_*_at_version` and `list_changes` skip structural
    versions, so they still list only writes.
  - `VersionId` bit 62 is reserved (`STRUCTURAL_VERSION_TAG`). Code that builds
    `VersionId`s with that bit set gets a structural id.
- `TransactionSnapshot::active_transactions` is now
  `Option<Arc<HashSet<TxId>>>` (was `Arc<HashSet<TxId>>`). `None` means no
  write transaction was in flight when the snapshot was taken.
- `ConcurrentWal::shutdown_graceful` now returns `ShutdownOutcome`
  (`Completed` or `TimedOut`); it returned `()` (Issue #3801).
- `FlushCoordinatorConfig` gained `writer_acquire_timeout_ms` (Issue #3804).
  Struct-literal construction must set it or use `..Default::default()`.
- Dependency major versions that reach the public surface:
  - `mcp-server`: rmcp 1.7 → 3.12. Code that uses rmcp types together with
    `AletheiaMcpServer` must use rmcp 3.
  - `otel`: opentelemetry / opentelemetry_sdk / opentelemetry-otlp 0.30 → 0.33
    and tracing-opentelemetry 0.34. Match these versions when you pass your
    own tracer or context.
  - `sql`: sqlparser 0.40 → 0.63. A PostgreSQL `ORDER BY ... USING <op>` is
    refused with a structured `UnsupportedFeature` error.
  - `rand` 0.8 → 0.9 (`aletheia-server`), pyo3 0.24 → 0.29 (Python SDK).

### On-disk and wire format

- WAL: new op tag 14 (`AbortTx`, Issue #3799). No WAL version bump. A 0.2.0
  binary reads a final `AbortTx` record as a torn tail and replays the aborted
  band, so do not downgrade after a WAL holds one.
- Backup `.albk` format **v8** (Issue #3890): adds the vector and temporal
  vector index configs. 0.3.0 reads v1–v8; a v1–v7 archive restores with no
  vector index, as before. A v8 archive is not readable by 0.2.0.
- New sidecars: `{wal_dir}/lsn_holes.json` (Issue #3897) and
  `{data_dir}/indexes/temporal_vector_indexes.dat` (Issue #3888). Both are
  created on demand, and a corrupt file is moved aside, not fatal.
- Structural versions (ADR-0061) use `VersionId` bit 62. They persist through
  the WAL, index persistence, the cold tier and backups with **no format
  change**.
- Replication TCP `PROTOCOL_VERSION` is now **2** (Issue #3897). A version-1
  replica still works against a version-2 primary, but stops at an LSN hole.

### Added

- The daemon lists a short MCP tool catalog by default: core tools plus
  `search_tools` and `call_tool`. The `/mcp` gate checks RBAC against the inner
  tool of `call_tool`. Set `ALETHEIADB_MCP_CATALOG=full` for the full list
  (#3916).

- Native per-principal rate limiting on both HTTP servers (Issue #3915).
  - **Turning it on**: `ALETHEIADB_RATE_LIMIT_RPS` (and
    `ALETHEIADB_RATE_LIMIT_BURST`, default twice the rate), or
    `RateLimitConfig::new` / `SecurityConfig::with_rate_limit` in code.
  - **Keying**: autumn-web's own `RateLimitLayer`, keyed per authenticated
    principal (a valid API key) and per peer address otherwise, so made-up
    tokens cannot mint buckets. State is a bounded LRU.
  - **Over the limit**: `429` with `Retry-After` and `X-RateLimit-*`, and
    `RESOURCE_EXHAUSTED`, `retriable: true`, `details.retry_after_secs`.
  - **Coverage**: HTTP routes and MCP `tools/call`. The tool call is charged
    once, to the principal, and is returned as an MCP tool error. MCP non-tool
    methods are limited at the `/mcp` gate (Issue #3919).
  - **New public API**: `aletheiadb::http::{NativeRateLimitLayer,
    RateLimitPrincipalLayer, rate_limit_from_env, RATE_LIMIT_RPS_ENV,
    RATE_LIMIT_BURST_ENV}`, `RateLimitConfig::{disabled, is_enabled}`,
    `aletheia_server::daemon::DaemonConfig::with_rate_limit`.
- Rate limiting at the `/mcp` gate (Issue #3919, ADR-0070). The gate charges
  the shared limiter for `initialize`, `tools/list`, `ping`, and other
  non-tool methods. It also charges refused requests (`403`, `400`, `413`).
  It charges a failed login to the peer address. It does not charge a passing
  `tools/call`, because the replay charges it. New API:
  `NativeRateLimitLayer::check`, `McpSecurityLayer::with_rate_limit`.
- `aletheiadb::http::{FrameworkErrorLayer, EnvelopeExceptionFilter,
  classify_status}`: the shared framework-error rendering and its status
  table, and `extract_credential_headers`, the one credential parser both
  servers use.
- Buffer-reuse adjacency reads (Issue #3808, ADR-0068):
  `get_outgoing_edges_into`, `get_incoming_edges_into`,
  `get_outgoing_edges_with_label_into` and `get_incoming_edges_with_label_into`
  on `AletheiaDB` and `CurrentStorage`. Each appends to a caller buffer and
  returns the count appended. With a warm buffer the call does not allocate.
  The `Vec` reads allocate one `Vec` on each call, also on the frozen path.
  On `examples/bolt_workload.rs` (`BOLT_REUSE_BUFFER=1`), adjacency
  allocations go from 292,000 to 3 (whole run -16.1%), and `main` uses 2.4%
  fewer instructions. Unlike `_iter`, the call keeps no shard guard. On a
  replica, it runs in the apply gate. The new `ApplyGate::read_append`
  truncates the buffer before each retry, so a retried read does not add edges
  two times. `count_connected_edges` and the delete write-skew check now use
  one buffer for both directions.
- `aletheiadb::http::harden_autumn_config` and `MIN_SHUTDOWN_TIMEOUT_SECS`:
  one list of autumn-web framework settings pinned for both HTTP servers.
  `aletheiadb::mcp::SERVER_INSTRUCTIONS`: the daemon's `/mcp` endpoint now
  returns the same `initialize` instructions as the stdio MCP server, through
  autumn-web 0.11's `mcp_instructions`.
- `POST /changes/await` is exempt from autumn's global request deadline
  (`timeout = "off"`, a 0.11 route attribute). A `prod`-profile daemon no
  longer cuts a long-poll short at 30s.

- Add `core::error_code::ErrorCode`, `Error::classify`, `Error::code` and
  `Error::is_retriable` (Issue #3899). They hold the #3234 code table. The MCP
  server, the HTTP query path, and the Python SDK use it.
- `PropertyDelta::apply_in_place` applies a delta to a `PropertyMap` in place
  (Issue #3883). The result is the same as `apply`. A shared map is copied one
  time. Cache-miss property reconstruction now borrows hot versions and does not
  deep-clone them. It applies the delta chain to one map. `cache_miss_reconstruction`
  bench: 5.19µs -> 0.60µs (10 properties) and 35.1µs -> 1.34µs (100 properties).
  `PropertyDelta::apply` uses the same code and is up to 55% faster.
  The `property_delta`, `adjacency_index`, `sql_timestamp_parsing`, and
  `wal_batch_append` benches now have `[[bench]]` entries and run.
- Background adjacency maintenance (Issue #3810, ADR-0060). A single
  **process-wide** worker thread compacts every database's adjacency indexes
  once writes go quiet, so adjacency reads finally reach the ADR-0026
  frozen-CSR fast path: before this, `CurrentStorage::new()` started no
  compactor at all and **100%** of `get_outgoing_edges`/`get_incoming_edges`
  calls permanently took the merged (delta) path. The same call is **32% faster**
  once compacted (92.5ns -> 62.5ns for `get_outgoing_edges` on a 2,000-node,
  degree-8 graph); on the issue's own callgrind harness the adjacency read costs
  **14% fewer instructions** (57.4M -> 49.2M inclusive) while the whole-workload
  instruction total is flat (+0.5%) -- see ADR-0060 for why the two metrics
  disagree.
  - New public API: `AletheiaDB::adjacency_stats()` (per-layer occupancy;
    `is_fully_compacted()` means "reads are on the fast path") and
    `AletheiaDB::compact_adjacency()` (force it now).
  - New config section `[adjacency]` / `AletheiaDBConfig::adjacency`
    (`AdjacencyMaintenanceConfig`): enabled by default, tick/quiet-tick,
    minimum interval, duty-cycle budget, and a quiescence amortization floor.
    `AdjacencyMaintenanceConfig::disabled()` restores the previous behavior
    (correct reads via the merged path; compaction only when asked).
  - No-op on `wasm32` and under Miri.
- WAL stall diagnosability (Issue #3798). Two additive config fields:
  `ConcurrentWalSystemConfig::max_append_block_ms` /
  `ConcurrentWalConfig::max_append_block_ms` (default 30_000; `0` = unbounded)
  bounding how long a writer blocks on a full ring buffer, and
  `GroupCommitConfig::acquire_timeout_ms` (default 120_000; `0` = unbounded)
  bounding acquisition of the group-commit state mutex (see Breaking changes
  above). Setters `with_max_append_block_ms` (both WAL config types) and
  `with_acquire_timeout_ms` (`ConcurrentWalSystemConfig`) are provided.
- Both bounds are reachable end-to-end from the user-facing configuration
  (Issue #3798): `crate::config::WalConfig::max_append_block_ms` /
  `acquire_timeout_ms`, the matching `WalConfigBuilder` setters, and the
  `[wal]` TOML keys of the same names (`#[serde(default)]`, so existing config
  files load unchanged). `acquire_timeout_ms` reaches the coordinator via
  `GroupCommitCoordinator::with_config`, so the documented
  `0` = legacy-unbounded escape hatch now works from `AletheiaDB::open` /
  `with_unified_config`, not only from the internal config types.
- `ConcurrentWalSystem::flush_heartbeat()` (completed background-flusher loop
  iterations; strictly increasing while the flush thread is alive) and
  `flush_cycle_errors()` (process-lifetime count of non-poison flush-cycle
  errors survived instead of dying), Issue #3798.
- `GroupCommitCoordinator::reentrancy_detections()` and `acquire_timeouts()`
  counters, so a health check or soak test can assert both stay at zero
  (Issue #3798). Re-entrancy detection is non-blocking and precedes every
  acquisition; `ALETHEIADB_WAL_REENTRANCY_PANIC=1` escalates a detection from
  an error to a panic for CI. The variable is read once per process, but the
  resulting policy is stored **per coordinator** (captured at construction), so
  the flag and the re-entrancy tests coexist — each test pins the behavior it
  asserts on its own instance instead of inheriting the job's environment.

- `get_node_valid_time_slices` / `get_edge_valid_time_slices` on `AletheiaDB`
  return the current valid-time partition of an entity, and
  `VersionId::is_structural` marks the carry-forward versions (ADR-0061).
- `ConcurrentWal::shutdown_graceful` reports `ShutdownOutcome`, and
  `CompletionHandle::wait_timeout` bounds a synchronous per-entry flush wait
  (default 120 s, deadlock detection, not an SLA) (Issues #3801, #3802).
- `writer_acquire_timeouts()` on `ConcurrentWalSystem` and `FlushCoordinator`:
  a counter of bounded segment-writer-lock acquisitions that timed out (Issue
  #3804).

### Changed

- Build size: autumn-web 0.11 made each `http-server` test binary about 300 MB
  larger with full debug info (about 80 MB on 0.4), which ran the mutation
  shards out of runner disk. `[profile.dev.package.autumn-web]` now uses
  line-table debug info, and the mutation workflow and the Code Coverage job
  build with `CARGO_PROFILE_{TEST,DEV}_DEBUG=line-tables-only` and no
  incremental cache (llvm-cov reads its own coverage maps, not DWARF).
  A representative test binary went from 698 MB to 280 MB (467 MB on trunk).

- The legacy HTTP server's `HardenedConfigLoader` now sets host, port, CORS,
  CSRF, and the body cap directly on autumn's config. `run_server` no longer
  sets `AUTUMN_*` environment variables, and the `unsafe { set_var }` block is
  gone. Precedence is the same as before: these values still win over operator
  TOML and `AUTUMN_*` variables.

- An indexed `find_nodes_by_property` lookup allocates only its result `Vec`
  (Issue #3821). Each property-index value bucket is now a `HashSet` under the
  outer `DashMap` shard lock, not a `DashSet`. A `DashSet` walk allocated once
  for each shard. A remove no longer uses `entry()`, which can rehash a full
  shard.
- Multi-variable Cypher `MATCH` is faster (Issue #3831). The matcher checks
  each top-level `WHERE ... AND ...` conjunct when it binds the last variable
  of that conjunct, and stops a failed branch immediately. It does not clone
  the full node set for each query. Result rows and their order do not change.
  A selective `WHERE` now keeps the intermediate bindings below the
  `max_schema_as_of_entities` cap, so some queries that failed with the cap
  error now succeed. On the `bolt_cypher_workload` example, instructions
  decrease by 89% and allocations by 94%.
- **BEHAVIORAL:** multi-variable Cypher `MATCH` now checks each `$param` in
  its patterns and `WHERE` clause before the match (Issue #3831). An unbound
  parameter always causes an `invalid_params` error. Before, the error came
  only if a candidate reached the check, so some queries returned no rows. The
  single-entity pipeline already used this rule.
- **BEHAVIORAL:** WAL appends can now fail instead of blocking indefinitely
  (Issue #3798). When a stripe ring buffer stays full for
  `max_append_block_ms` (default 30s), the append returns a structured
  `StorageError::WalBackpressureTimeout` naming the stripe, the wait, the bound,
  and the likely cause (for example "the background flusher may be dead or wedged") rather
  than parking the writer forever. Buffer **closed** still takes precedence over
  the deadline and keeps its historical `"WAL buffer closed"` `WalError`
  wording. Set `max_append_block_ms: 0` to restore the unbounded legacy
  behavior.
- **BEHAVIORAL:** the WAL backpressure timeout is now retriable when it is
  transient (Issue #3800). MCP and HTTP map it to `UNAVAILABLE` (503, with
  `Retry-After`), `retriable: true`, with `details {stripe, waited_ms,
  bound_ms, batch_len, entries_placed, ring_capacity, drainer,
  flusher_healthy}`. With an unhealthy flusher it is `INTERNAL`, not
  retriable. Before, every timeout was `INTERNAL` / `retriable: false`.
  Group-commit acquisition timeouts stay `WalError` / `INTERNAL`. See
  `docs/WAL.md` for retry guidance.
- **BEHAVIORAL:** a WAL batch that can never fit fails at once (Issue #3800).
  When nothing drains the ring during the append (`Synchronous` mode, or the
  group-commit commit path), a batch larger than one stripe ring returns
  `StorageError::CapacityExceeded` (`FAILED_PRECONDITION`) before it takes an
  LSN. Before, it waited the full bound under the commit clock, then failed.
- **BEHAVIORAL:** the **synchronous and handle-based** append paths
  (`append_with_handle`, `append_batch_with_handles`) are bounded by the same
  `max_append_block_ms` (Issue #3798) — they were the remaining unbounded
  entries into the ring buffer, and in `Synchronous` mode nothing drains in the
  background, so a full ring could self-deadlock the writer. The error text is
  mode-appropriate there ("no consumer is draining the buffer …") rather than
  blaming a flusher that does not exist. The attribution follows the
  **durability mode**, not the append family: the write-transaction path uses
  the *async* batch append in every mode, so a stalled async append in
  `Synchronous` mode also names the calling thread instead of sending the
  operator to `is_healthy()`, which that mode reports as `true` by
  construction.
- **BEHAVIORAL:** the append bound measures **time without progress**, not
  total call time (Issue #3798). One deadline is shared by every entry of a
  batch, so consecutive blocked entries are one stall window rather than one
  each, and each entry actually placed restarts the window; the deadline is
  lazy, so no clock is read on the never-blocking fast path. There is
  deliberately **no cap on total batch time**: a large batch that keeps getting
  room completes however long it takes (an earlier per-call cap failed slow
  bulk imports mid-flight and blamed a flusher that was draining the whole
  time). An absurd configured value whose deadline instant is unrepresentable
  degrades to "unbounded" instead of panicking the writer; the same applies to
  `acquire_timeout_ms`.
- **BEHAVIORAL:** a slow-but-progressing `append_batch` now narrates itself
  (Issue #3798). Because the bound is never charged against the call as a
  whole, a degraded-but-alive drainer — one freeing a slot just inside every
  window — can keep an N-entry batch running for up to N times the bound, and
  the commit clock is held for all of it, serializing every other writer while
  `is_healthy()` answers `true`. Such a batch is still **not** failed; instead
  it emits one diagnostic each time its cumulative elapsed time crosses another
  multiple of the stall bound, naming entries placed / total, elapsed, the
  bound, and where to look next (`is_healthy()`, flush-thread stats, disk
  throughput). No new configuration — the reporting interval is the stall
  bound — and entries that never blocked read no clock, so the healthy path is
  unchanged.
- WAL flush-coordinator diagnostics no longer use the `std` stderr print
  macros (Issue #3798). The segment-header mismatch, post-sync truncate/seek
  failure, and legacy drain-loop paths all run on a background flush thread,
  where those macros PANIC if stderr has been closed (EPIPE) — killing the only
  drainer precisely while it handles a flush failure, which is the very stall
  the message exists to report. They now route through the shared
  non-panicking `log_wal_diagnostic` helper, and a self-scanning guard test
  keeps them that way.

- **BEHAVIORAL:** `ConcurrentWalSystem::is_healthy()` now reports `false` on a
  stale flush heartbeat, not only on outstanding consecutive flush errors
  (Issue #3798) — a flusher that died or wedged raises no error at all, so
  error counters alone could never see it. Staleness threshold is
  `max(10 × flush_interval, 5s)` — the 5s floor keeps a very small
  `flush_interval_ms` from turning an ordinary scheduling hiccup on a loaded CI
  box into a "dead flusher" verdict. The heartbeat is seeded at construction so
  startup is a grace period, and a durability mode with no background flusher
  (e.g. `Synchronous`) is never stale. This value also feeds
  `database_stats.wal.healthy`.
- **BEHAVIORAL:** flusher heartbeat timestamps are now **monotonic** —
  microseconds since a process-start `Instant` baseline rather than the
  wallclock (Issue #3798) — so a system clock step or a suspend/resume can
  neither invent staleness nor hide it.
- **BEHAVIORAL:** group-commit state-mutex acquisition is now bounded by
  `acquire_timeout_ms` with non-blocking re-entrancy detection (Issue #3798).
  Both refusals are `StorageError::WalError` (`INTERNAL`, non-retriable on the
  MCP surface) carrying a forensic payload — acquiring site, time waited
  against the bound, holder thread token and holder site, waiter count, and
  `current_epoch`/`flushed_epoch`/`batch_count` mirrors — sampled without the
  mutex, so it is a triage lead rather than an authoritative read. The default
  (120_000) is strictly greater than the `timeout_max_ms` default (60_000) so
  the `wait_for_flush` deadlock detector always fires first; this is deadlock
  detection, not a performance SLA. `0` restores unbounded `Mutex::lock`.
  Lock poisoning is unchanged and still maps to `StorageError::LockPoisoned`.

- **BEHAVIORAL:** foreground waits for the WAL segment writer lock are bounded
  (Issue #3804, ADR-0064). `flush()`, `append_sync`, `Synchronous`
  `append_batch` / `commit` and key rotation used an untimed `lock()`, so on a
  hung volume they waited forever at zero CPU. They now use
  `acquire_timeout_ms` (default 120 s, `0` = unbounded) and fail with a
  forensic error that names the holder site, thread, I/O phase (`open`,
  `write`, `fsync`, `rotate`) and the time in that phase. The ring buffer is
  drained only after the lock is held, so a timeout drains nothing. The
  background flusher stays unbounded; its heartbeat reports a stall.
- The group-commit lock probe sleeps at most 2 ms between polls (was 25 ms),
  so a waiter overshoots `acquire_timeout_ms` by at most 2 ms (Issue #3803).
  `register_transaction_contended/64`: 23.6 ns → 19.9 ns.
- A group-commit commit waits for ring room **without** `commit_membership`
  (Issue #3898, ADR-0065). It takes the lock, checks that the whole frame
  fits, and otherwise releases the lock, wakes the flusher and waits. It
  places the whole frame and registers under the lock, so a frame is never
  split across epochs. Before, a full ring made the commit wait the full 30 s
  bound while it held the commit clock, and then fail.
- `with_unified_config` and WAL replay are split into one helper per phase
  (Issue #3885). Startup order and replay semantics do not change. See
  "Startup Phases" in `docs/architecture/storage-layer.md`.
- Every production `unsafe` site has a `// SAFETY:` comment, and
  `tests/unsafe_safety_comments.rs` fails the build when one is missing
  (Issue #3884).
- Id-keyed `DashMap`s use a Fibonacci hasher (`IdHasher`), not the identity
  hash, so sequential ids spread across all shards (PR #3811). Read-heavy
  scaling at 4 threads went from 0.27× to 0.95×.
- The Python SDK (`aletheiadatabase`) version now follows the crate: 0.1.3 →
  0.3.0. Errors have `code` and `retriable` (see Fixed).
- Dependency updates (PRs #3854, #3894): rmcp, sqlparser 0.63,
  opentelemetry 0.33, tracing-opentelemetry 0.34, tracy-client 0.19, rand 0.9
  (`aletheia-server`), pyo3 0.29 (Python SDK), dashmap 6.2, crc32fast 1.5.6,
  and CI actions (setup-node 7, docker/login 4, and others). See Breaking
  changes for the ones on the public surface.

### Performance

- **Lock-free snapshot reads** (PR #3811). A new `CommitClock` replaces the
  `Mutex<Timestamp>` commit clock with a 128-bit atomic frontier (timestamp +
  in-flight and reservation bits). Readers allocate a snapshot timestamp with
  no lock; writers still serialize on the clock guard. A read transaction now
  holds one `Arc<ReadHandles>` instead of three `Arc`s, and a snapshot with no
  in-flight writers clones no `Arc`.
- **Label scans are O(matches)** (Issue #3924). `get_nodes_by_label`,
  `scan_nodes_by_label` and the non-indexed `find_nodes_by_property` fallback
  read a label-to-id index, not every node. 100K nodes, 100 labels:
  `get_nodes_by_label` 1.99 ms → 49 µs.
- Multi-hop traversal keeps one parent-linked path arena, not a copied path
  `Vec` per enqueued edge (Issue #3794).
- Property-index registry and value buckets allocate nothing on a read
  (Issues #3821, #3830).
- Many smaller hot-path cuts measured with callgrind/dhat: identity-hashed id
  maps (#3795, #3845, #3846, #3847, #3857), adjacency reads that skip empty
  tombstone and delta work (#3796, #3809, #3844), one version fetch per
  anchor+delta reconstruction (#3843), in-place property deltas (#3848),
  presized history and index result `Vec`s (#3819, #3858), vector-index write
  hooks that skip an empty registry (#3793, #3867), a cheaper changefeed
  resume check (#3864), and no per-op JSON clone in `apply_batch` (#3836) or
  per-probe response clone in token budgeting (#3842).
- New workload benchmarks: point-in-time reads, MCP dispatch, Cypher, HNSW
  search, crash recovery, backup/restore and uniqueness constraints (#3829,
  #3832, #3834, #3835, #3840, #3849, #3851).

### Fixed

- MCP `await_changes` over `/mcp` caps its wait to the request deadline minus
  250 ms. It returns `timed_out: true` and not a 503 (#3916).

- Temporal vector snapshot creation no longer fails under contention. It
  built optimistically and returned "Exceeded maximum snapshot creation
  retries" after 3 lost races, so `on_transaction_at` could fail
  (`test_concurrent_snapshot_creation` was intermittent on CI). When the
  retries are spent, it now builds one full snapshot under the state lock.
- A replica no longer stops for good at an LSN hole that a failed WAL append
  leaves (Issue #3897). The WAL records the LSNs that a failed append did not
  write, in `{wal_dir}/lsn_holes.json`. The feed skips only these holes and
  sends them to the replica, which checks each one. An oversized WAL entry
  now fails before LSN allocation and takes no LSN. See ADR-0067.

- Security audit: RUSTSEC-2026-0620 (`curve25519-dalek` AVX-512 backend gives
  wrong scalar multiplication results for attacker-chosen points) is now
  fixed, not ignored.
  - Our `audit-export` feature is on `ed25519-dalek` 3, so it uses
    `curve25519-dalek` 5.1.
  - autumn-web 0.11 still depends on `ed25519-dalek` 2, and through it on
    `curve25519-dalek` 4.1.3. `vendor/curve25519-dalek` is that 4.1.3 with
    `build.rs` no longer emitting `cfg(nightly)`, the only switch for that
    backend.
  - It is applied through `[patch.crates-io]` in the root manifest and
    patches only the 4.x requirement. `fuzz/` no longer reaches 4.1.3.
  - Stable builds were never affected. Nightly builds now use AVX2 or serial,
    as stable does.
  - The temporary audit ignore in `ci.yml` and `.cargo/audit.toml` is removed.
- `fuzz/Cargo.lock` had 6 known vulnerabilities (zstd-safe, zstd-sys,
  crossbeam-epoch, ctutils, cxx, memmap2, rustix, anyhow). They are fixed by
  semver-compatible updates, so `cargo audit` is clean for both lockfiles.

- The legacy HTTP server (`run_server`) again rejects an oversized body with
  413. On autumn-web 0.11 the framework mounts its own `DefaultBodyLimit`
  (32 MiB) inside our layers, so our `.layer(DefaultBodyLimit)` no longer
  applied. The configured `max_request_body_bytes` now goes through autumn's
  `security.upload.max_request_size_bytes`, as the daemon already did.
  `tests/http_run_server_body_limit.rs` caught it.
- `/actuator/prometheus` is no longer served without authentication. Since
  autumn 0.6 it has its own `actuator.prometheus` switch, on by default and
  independent of `actuator.sensitive`, so the daemon exposed it and the legacy
  server would have too. Both servers now share
  `aletheiadb::http::harden_autumn_config`. It turns that endpoint and the
  sensitive actuator group off, stops autumn's dev-profile request inspector
  (`/_autumn/inspect`) from recording, disables CSRF, and fills in unset
  slow-client connection limits.
- A graceful shutdown no longer risks skipping the index flush.
  - autumn-web 0.11 gives `on_shutdown` hooks only what is left of
    `server.shutdown_timeout_secs` after the drain: 1s in the `dev` profile the
    daemon runs. If requests are still open at that deadline, it exits with
    status 1 before any hook runs.
  - Both servers now flush after `run()` returns, so the flush has no time
    limit.
  - The drain budget is raised to at least 35s (`MIN_SHUTDOWN_TIMEOUT_SECS`).
  - The daemon's `GET /changes/stream` and `POST /changes/await` end on autumn's
    `ShutdownToken`: a terminal `event: shutdown` frame, or a retriable
    `UNAVAILABLE`. They no longer hold the drain open.
- OpenTelemetry: a malformed `traceparent` no longer nests the HTTP root span
  under the tower `TraceLayer` request span. `extract_context` used the
  propagator's `extract`, which builds on `Context::current()`. Since
  tracing-opentelemetry 0.34, the current context holds the entered span, and
  an invalid header returns it unchanged. Extraction now starts from an empty
  context.

- `AletheiaDB::open()` no longer lets the background adjacency worker compact
  a half-replayed index (Issue #3850). Recovery holds the worker during WAL
  replay. Then it compacts once on the thread that calls `open()` and releases
  the hold. PITR restore and `CheckpointManager` recovery do the same. The
  work of `open()` no longer changes with timing. On `bolt_recovery_workload`,
  the callgrind spread went from up to 3.9% to below 0.2%. Reads can use the
  frozen fast path when `open()` returns. `open()` now includes the tail
  compaction that the worker did later.
- `adjacency_maintenance::register` now moves the worker's sleep deadline
  earlier if the deadline is after the new index's first poll (Issue #3850).
  Before, a long-tick database delayed a short-tick one by up to its sleep (at
  most 60 s).
- HTTP `/query` AQL errors keep their #3234 code and `retriable` flag (Issue
  #3899). This applies to `execute_query`, `bulk_execute_query`, and
  `find_node`. Before, most db errors became `500 INTERNAL`. For example, a
  vector query with no vector index now returns `412 FAILED_PRECONDITION`. An
  engine row or memory limit returns `413 RESOURCE_EXHAUSTED`, and the engine
  wall-clock limit returns `429` with `Retry-After`. Both have
  `details.dimension`.
- Python SDK errors have a `code` and a `retriable` attribute (Issue #3899).
  Before, a caller could not tell a transient error from a permanent error.
- A WAL backpressure timeout in `Synchronous` mode no longer blocks later WAL
  appends (Issue #3800). The timed-out batch left its prefix in the ring, and
  in that mode nothing drained it, so every later append also timed out.
  `ConcurrentWalSystem` now drains and flushes the ring after the timeout. A
  framed prefix has no `CommitTx`, so recovery discards it.
- **SECURITY:** `cargo audit` is clean with no ignores (was 43 advisories plus
  4 ignores).
  - Bumped: rmcp 2.1 -> 3.12, embed_anything 0.6.7 -> 0.7.1,
    candle 0.9/0.10 -> 0.11.1, and autumn-web 0.6 -> 0.11 in
    `aletheia-server` and the spike. autumn-web 0.11 makes `jsonwebtoken`
    optional, so `rsa` and `crypto-bigint` 0.5 are gone. `aletheia-server`
    now needs Rust 1.97.
  - Semver bumps: quinn, rustls, rustls-webpki, url, webpki-roots, zstd,
    pulldown-cmark, ctutils.
  - Vendored with a minimal patch (`[patch.crates-io]`, see `vendor/`):
    docx-rust 0.1.8 on zip 9, and processors-rs 0.7.1 on pdf-extract 0.12
    (lopdf 0.42). Upstream pins kept them on vulnerable versions.
- **DURABILITY:** a commit that failed after its WAL append could come back
  after a restart (Issue #3799, ADR-0062). The frame could still reach disk,
  and recovery replayed it, although the caller got an error. Now, when the
  commit step in the append or `apply_changes` fails, the commit path writes
  a new `AbortTx { tx_id, begin_lsn }` WAL record. Crash recovery, PITR, and
  the replica applier drop the band that the record names. The commit path
  releases the commit clock before it writes the record.
  - A `StorageError::WalError` then says "Transaction aborted: the abort
    record is durable", or "The durability status is UNKNOWN" if the record
    is not confirmed. Other error types keep their type; the outcome goes to
    the WAL diagnostic log.
  - A failed `wait_for_flush` writes no record: other transactions can
    already depend on the published writes. Its error says that the
    durability status is UNKNOWN.
  - Issue #3413 did not add an abort record. Docs that said so are corrected.
- **BEHAVIORAL:** after a failed `apply_changes`, the live state holds writes
  that the WAL disowns. Until the database is reopened, commits,
  `persist_indexes`, `backup`, and encryption enable/disable refuse with
  `FailedPrecondition`, and the background persistence worker skips its cycles
  and the shutdown persist.
- **BEHAVIORAL:** a node vector with a wrong dimension, NaN, or infinity is now
  rejected before the WAL append (Issue #3799). Before, it failed during the
  apply, after the frame was appended.
- **On-disk format:** new WAL op tag 14 (`AbortTx`), no WAL version bump. Do
  not downgrade after a WAL holds the record: an older binary reads a final
  record as a torn tail and replays the aborted band.
- The temporal vector index survives a reopen (Issue #3888, ADR-0063).
  - `enable_temporal_vector_index` builds the snapshots from historical
    storage. Thus as-of vector search also covers data that was written
    before the call. If no vector index exists, the call fills one from
    current nodes. If the call fails, it removes the indexes that it created.
  - With index persistence, the database writes the config to
    `{data_dir}/indexes/temporal_vector_indexes.dat`. A reopen enables the
    index again and rebuilds it. The database moves a bad file aside.
  - A second call with a config equal to the active one now does nothing (it
    was an error). A different config is still an error.
  - Each temporal vector index now adds its own pre-anchor hook. Before, each
    enable replaced the hooks of the other indexes.
  - New API: `AletheiaDB::temporal_vector_snapshot_count` and
    `AletheiaDB::create_temporal_vector_snapshot`.

- Realistic default caps.
  - `max_versions_per_entity` (historical) 1,000 -> 1,000,000. The old cap
    made the 1,001st write to one entity fail with `CapacityExceeded`.
  - The temporal index cap is now 4× the historical cap (it was a fixed
    1,000,000). It counts structural versions, which the historical cap does
    not, so the historical cap now always applies first, also when it is
    configured above the default.
  - `TemporalVectorConfig::max_snapshots` 100 -> 10,000
    (`DEFAULT_MAX_SNAPSHOTS`), and the `RetentionPolicy` default
    `KeepN(100)` -> `KeepAll`. About one snapshot in 10 is a full index copy;
    set a lower value for large indexes that need short history.

- Adjacency compaction could tear a concurrent read (Issue #3810). It retired
  the delta entries **before** publishing the CSR that absorbed them, so a
  reader landing in that window got an adjacency list missing those edges — an
  **empty** one on a freshly built graph. Compaction now publishes first and
  retires selectively, de-duplicating the entries the two layers briefly share.
  Dormant until now because nothing ever ran compaction concurrently with
  reads; routine once the background worker exists. Also fixed in the same
  area: two concurrent compactions could lose edges (compaction is now
  serialized with itself and with `import_frozen_csr`); a compaction that
  panicked mid-publish left permanent duplicates behind; persisted CSR
  export/import could duplicate or drop an edge in one direction when the two
  adjacency indexes were compacted at different instants; and a persisted CSR
  entry whose edge was missing from the persisted edge list was materialized as
  a phantom edge to node 0 instead of being dropped.

- **DURABILITY:** a flush outcome is never discarded (Issue #3798). While an
  un-finished epoch was outstanding, the flusher declined to open a new epoch
  and **dropped that cycle's outcome** — including a FAILED disk flush, which
  then reached nobody; a later cycle published a clean success for the very
  epoch whose entries never reached disk, so its committers were told a lost
  transaction was durable. The flusher now always opens an epoch and always
  delivers its outcome (a queued epoch defers *delivery*, never suppresses the
  *outcome*), which is safe because `finish_flush` already parks out-of-order
  completions and records an error against its own epoch. A failure whose
  `start_flush` was refused is likewise carried into the next epoch that opens,
  since `current_epoch` did not move and that epoch covers the same
  transactions. A coordinator lock unusable for ~1024 consecutive cycles now
  fails fast rather than silently dropping outcomes or growing without bound.
- `GroupCommitCoordinator::contended_acquires()` is now readable (Issue #3798);
  the counter was incremented but exposed nowhere, so a rising ordinary
  contention could not be told apart from a suspected deadlock. It also appears
  in the acquisition-failure forensic payload.

- Documented the durability disclosure on commit-path acquisition timeouts
  (Issue #3798): after a timeout at `register_transaction` or
  `wait_for_flush`, the WAL frame can already be appended. The commit path now
  writes an abort record and reports the final outcome (Issue #3799, see
  above). See [docs/WAL.md](docs/WAL.md) ("Stall Diagnosability") and the
  module documentation on `src/storage/wal/group_commit.rs` for the full
  call-site audit.

- A transient (non-poison) group-commit coordinator error no longer kills the
  background flush thread (Issue #3798): the cycle is counted, logged, and
  retried on the next interval; only a poisoned coordinator lock still fails
  fast. Flush-path logging no longer uses `eprintln!`, which panics when
  stderr is closed (EPIPE) — killing the flush thread is precisely the failure
  that path exists to report.
- The background flusher now splits `start_flush` / `finish_flush` and retains
  a refused `finish_flush` on a FIFO queue of un-finished epochs, drained
  oldest-first at the top of each subsequent cycle (Issue #3798). Previously a
  single bounded-acquisition failure inside `finish_flush` could permanently
  wedge the group-commit epoch chain and the durability frontier, leaving every
  waiter parked behind it. `GroupCommitCoordinator::mark_flushed` consequently
  has no production caller any more and is retained as test /
  back-compatibility API.

- An as-of read at a valid time between two versions of an entity returned
  `NodeNotFound` (PR #3852, ADR-0061). An update now writes a structural
  carry-forward version that re-records the old content over
  `[old_valid_from, t)`. The original version is not rewritten, so earlier
  transaction-time snapshots are unchanged (Issue #3504). Backfill,
  equal-`valid_from` replace, retraction and delete are covered; see
  Breaking changes for the visible effects.
- **DURABILITY:** a failed GroupCommit flush could acknowledge a transaction
  that was not yet registered as durable (Issue #3805). The append→register
  window listed as a known issue in earlier notes is closed: a commit now
  places its whole frame and registers in one `commit_membership` critical
  section (Issue #3898), so a flush cannot drain its frame into an earlier
  epoch.
- **DURABILITY:** `flush()` and the key-rotation seal drained the ring outside
  any epoch, so a failed write reached only their caller and the flusher
  later acknowledged the drained transactions as durable (Issue #3908). They
  now open and finish an epoch under `commit_membership`, and a failed write
  fails every transaction they drained.
- `finish_flush` never lowers `oldest_error_epoch`, so an out-of-order
  eviction cannot hide a failed epoch (Issue #3898).
- `shutdown_graceful` no longer spins forever on a wedged appender (Issue
  #3801). It stops new batches, waits while in-flight batches make progress,
  then closes the buffers; a batch that is still draining is not cut, so
  shutdown stays batch-atomic.
- Backups now carry the vector and temporal vector index configs (Issue
  #3890). `restore`, `restore_to_data_dir`, PITR, replica bootstrap and
  `restore_tenant` enable the indexes again. Before, the restored database had
  no vector index.
- **SECURITY:** `enable_vector_index` refuses a property name that is not one
  path part of 1–255 bytes (`../x`, `a/b`, `/abs`, NUL). A crafted `.albk`
  or MCP call could make index persistence write outside the data directory
  (Issue #3890). A restore also caps the slots it reserves per index.
- An index-persist failure on a replica no longer resets its counters as if it
  succeeded. It keeps the pending count, retries with back-off and shows in
  `ReplicaProgressStats.last_error`. A failed persist at shutdown is logged
  (Issue #3886).
- `MigrationService::stop` could deadlock when it raced `start` (PR #3582).
- The `chronos`, `sherlock` and `kaleidoscope` experimental engines no longer
  panic on internal invariants; `unwrap` / `expect` are denied outside tests
  in those files (Issue #3925).
- The Docker smoke test truncated "now" to before the node it created, so no
  `:trunk` image had been published since 2026-09-22 (PR #3855).
- **SECURITY:** RUSTSEC-2026-0235 is fixed and the RUSTSEC-2026-0258 ignore is
  narrowed (Issue #3807).
- Windows CI flakes in `replication_chaos` and the changefeed slot-pinning
  churn test (Issue #3814).

### Known issues

- MCP convenience wrappers panic if a request fails to serialize (Issue
  #3926). No known input triggers it.
- The derivation-lineage index is still in memory only and does not survive a
  restart (Issue #3371 v1 scope).

## [0.2.0] - 2026-07-30

First crates.io release since 0.1.1. This release ships the trunk work
accumulated since 0.1.1 as 0.2.0. Under 0.x SemVer, any breaking public-API
change forces a minor bump, and there are several (see Breaking changes below),
so a minor bump off 0.1.x is mandatory. MSRV: Rust 1.92, edition 2024. License:
MIT OR Apache-2.0.

**Upgrading from 0.1.x?** See the [0.1 → 0.2 migration guide](docs/guides/migration-0.1-to-0.2.md).
**Drain your WAL before upgrading** — a 0.1.x data directory with an unreplayed
pre-v13 WAL tail is now refused on open (see On-disk format below).

### ⚠️ Breaking changes

- `ReadOps::get_outgoing_edges`, `ReadOps::get_incoming_edges`, and
  `ReadOps::get_outgoing_edges_with_label` now return `Result<Vec<EdgeId>>`
  instead of `Vec<EdgeId>` (Issue #359). A node that does not exist (or is not
  visible in the transaction's snapshot) returns `Err(NodeNotFound)`,
  consistent with `get_node`/`get_edge`; an existing node with no matching
  edges returns `Ok(vec![])`, so callers can distinguish "node has no edges"
  from "node doesn't exist". Migration: append `?` (or `.unwrap_or_default()`
  to keep the old silent-empty behavior) at call sites. The non-transactional
  `AletheiaDB` convenience methods of the same name are unchanged.
- The public error enums are **not** `#[non_exhaustive]` and gained variants,
  so any exhaustive `match` over them now needs a wildcard arm. Notably
  `TransactionError::ValidationFailed` (the #3416 concurrent-orphan-edge
  commit abort), new `ConstraintError` variants (#3378 schema constraints),
  and `Error::Namespace`/`Provenance`/`Lineage`/`Constraint`/`Backup`/
  `FailedPrecondition` (#3349/#3371/#3378/#3351) were added to the top-level
  `Error` and its siblings (`StorageError`, `TransactionError`,
  `ConstraintError`). Late in the cycle the top-level `Error` further gained
  `Tenant` (#3365), `ResourceExhausted` (#3368/#3365), `ReadOnlyReplica`
  (#3355), `PreV13WalTailRequiresMigration` (#3746), `FenceTooLow` (#3755),
  and `IndexKeyringAlreadyInstalled`/`ColdKeyringAlreadyInstalled` (#3708).
- `PersistenceConfig` gained a public field `max_interned_strings: usize`
  (Issue #3716). Struct-literal constructors that name every field break;
  use `..Default::default()`.
- `PersistenceConfig::default()` no longer enables index persistence
  (`enabled: false`, Issue #3388) — a behavioral break. A config that never
  touches `PersistenceConfig` no longer writes index snapshots into a
  cwd-relative `./data`. Opt in explicitly with `enabled: true` + an explicit
  `data_dir`, or use the canonical durable entry points `AletheiaDB::open(path)`
  / `durable_config_for_data_dir(path)` (unaffected; WAL durability is
  independent).
- MCP error responses are now a structured object
  `{"error": {"code", "message", "retriable", "details"?}}` instead of
  `{"error": "<string>"}` (Issue #3234) — a wire break for MCP consumers that
  read `error` as a string. The prior free text is preserved verbatim at
  `error.message`.
- The HTTP error envelope was unified to the same nested `{"error": {...}}`
  shape and the legacy flat body (`{"success": false, "error": "<msg>", ...}`)
  was **removed** (Issue #3234) — a wire break for HTTP clients. HTTP and MCP
  error bodies are now byte-shape-identical; success responses
  (`{"success": true, "data": ...}`) are unchanged.
- Opening a 0.1.x data directory that still holds an **unreplayed pre-v13 WAL
  tail** is now **refused** (`Error::PreV13WalTailRequiresMigration`,
  `FAILED_PRECONDITION`, Issue #3746) instead of succeeding. This replaces
  silent data corruption: pre-v13 segments store labels as raw process-local
  interner ids, which 0.2.0 rebuilds in a different order, so replaying such a
  tail resolved labels to unrelated strings. Migration: drain the WAL under
  0.1.x (clean shutdown / checkpoint) before upgrading — a cleanly-checkpointed
  0.1.x directory opens under 0.2.0 with full integrity. See "Before you
  upgrade (data safety)" in the
  [migration guide](docs/guides/migration-0.1-to-0.2.md).

### On-disk format

- Backup artifact `.albk` bumped to **v7** (folds the crypto-shred keyring +
  subject-designation registry — #3712/#3715 — alongside the #3218
  unique-constraint registry and #3378 schema constraints). The reader still
  decodes v1–v6, so a new binary reads old backups; a v7 backup is **not**
  readable by a ≤0.1.1 binary (forward-incompatible).
- Encryption-at-rest on-disk **state v2** plus keyring / crypto-shred
  designation registry (Issue #3616/#3359) — new persisted structures with no
  0.1.1 equivalent, present only when the `encryption` feature is in use.
- WAL segment format **v13** (plaintext) / **v14** (encrypted) carry node and
  edge labels as strings rather than raw interner ids (Issue #3506), which is
  what makes replay correct under any interner layout. A separate
  variable-length `KEYVERSIONED` container (**v16**) carries a per-segment
  `key_version` so full-MEK rotation can write new appends under a new WAL DEK
  while legacy segments still replay under the old one (Issue #3617). Older
  binaries reject these versions cleanly rather than misparsing them; 0.2.0
  still *reads* ≤v12 segments, but refuses to *replay* a pre-v13 tail (see
  Breaking changes).
- WAL commit framing (`[BeginTx, ..ops.., CommitTx]`, Issue #3413;
  correction: this release wrote no `AbortTx` record, see Issue #3799): a
  transaction whose frame is durably fsync'd and is
  *then* rejected at the commit guard is no longer re-applied by crash
  recovery. Previously such a runtime-refused write could be resurrected on
  replay (a lost CAS/lease claim, a stale fence, an orphaning delete).
- Index-persistence manifest v3 and cold-storage record tag v3 were bumped
  **backward-compatibly** to carry `provenance.principal` (Issue #3350). Older
  artifacts still load, with `principal: None`.

### Added

#### Daemon-owned database (Issue #2905)

- A new `aletheia-daemon` binary makes one process the local owner of the WAL,
  indexes, and recovery, serving REST + **MCP over Streamable HTTP (`/mcp`)** +
  OpenAPI + `/metrics` from a single autumn-web app, and claiming
  `{data_dir}/daemon.lock` so a second
  daemon on the same directory refuses to start. `aletheia daemon start` launches
  it by default (`--surface legacy` keeps the previous HTTP-only
  `aletheia-server`), and `aletheia daemon status [--json]` reports the base URL,
  the MCP endpoint, and a paste-ready MCP client configuration. `aletheia-mcp`
  gains a **daemon-client mode** (`ALETHEIADB_DAEMON_URL` / `--daemon-url`): a
  stdio↔HTTP JSON-RPC relay that never opens local storage, so many MCP client
  sessions share one database instead of each opening (or inventing) their own.
  Embedded stdio mode is unchanged when no daemon URL is configured. The
  ownership claim is honored by every storage-opening process (the CLI, embedded
  `aletheia-mcp`, `aletheia-server`), so a misconfigured client refuses to start
  rather than silently becoming a second writer. Daemon liveness and stop now
  work on Windows and on Unix systems without `/proc` (macOS), not only Linux.
  Install the daemon with `cargo install --path crates/aletheia-server`.
  See `docs/guides/daemon-mode.md`.

#### Multi-tenant isolation (Issue #3365)

- `TenantManager` serves many isolated logical databases from one process,
  owning **one fully-separate `AletheiaDB` per tenant** — so hard data
  isolation, per-tenant history/indexes/constraints/schema, independent
  `.albk` backup/restore, and blast-radius containment fall out by
  construction rather than from leak-prone per-query filtering. Lifecycle
  (`create_tenant`/`get_tenant`/`list_tenants`/`delete_tenant`/
  `restore_tenant`), a session-binding `TenantHandle` (including a
  tenant-scoped `mcp_server()`), and O(1) `TenantUsage` accounting.
- Adjustable `TenantQuota`s: `max_nodes`/`max_edges` enforced **precisely**
  via an atomic reserve-before-write / release-on-failure (never a partial
  write, never a race past the cap); `max_vector_index_bytes`/
  `max_storage_bytes` enforced best-effort against O(1) estimators. A breach
  is `RESOURCE_EXHAUSTED` with `details: {tenant, dimension, current, limit}`
  on both the MCP and HTTP envelopes.
- Tenant ids are lowercase-only (`[a-z0-9._-]`) so a case-insensitive
  filesystem cannot collide two tenants onto one WAL. The single-tenant
  default (`AletheiaDB::new()`/`open()`) is untouched, zero overhead.
  See [docs/guides/multi-tenancy.md](docs/guides/multi-tenancy.md).

#### Asynchronous replication (Issue #3355)

- Single-primary, asynchronous, pull-based replication: a replica polls the
  primary's feed for durable (already-fsynced) WAL entries and applies them
  through the same recovery replay engine crash recovery uses, giving read
  scale-out and a warm standby with effectively zero primary write-path
  overhead. Entry points `AletheiaDB::start_replication` and
  `bootstrap_replica` (snapshot-bootstrap via `.albk`, then stream),
  configured by `[replication]` / `ReplicationConfigBuilder`.
- Replicas are strictly read-only: every write/admin surface rejects with a
  non-retriable `FAILED_PRECONDITION`
  (`details: {node_role: "replica", reason: "read_only_replica"}`). Only
  **whole commit frames** are submitted for apply, so a replica never durably
  stops mid-transaction and its state after each batch is a consistent,
  possibly-stale snapshot. Manual failover via
  `promote_to_primary()` / `POST /admin/promote`; lag and RPO are surfaced by
  `replication_progress()` / `database_stats`. No automatic election or
  fencing. See [docs/guides/replication-guide.md](docs/guides/replication-guide.md)
  and [docs/guides/promotion-runbook.md](docs/guides/promotion-runbook.md).

  **Known issue:** whole-frame submission is not the same as reader isolation
  *during* an apply. `apply_replica_batch` replays a complete frame into the
  current-state storage entry by entry while holding only the `historical`
  write lock, which current-state reads do not take — so a read concurrent
  with an in-progress apply can observe part of a transaction (one node of a
  two-node commit). The window is microseconds and rarely observed, but
  `torn_frame_safety_never_exposes_a_partial_transaction` does catch it
  intermittently under CI load. Reads on an idle replica, and all durability
  and post-promotion guarantees, are unaffected.

#### Semantic analysis over bi-temporal history

- Temporal semantic drift alarms (Issue #3367): declare monitors and the
  database watches its own embedding evolution, firing durable, queryable,
  changefeed-delivered alarms when meaning drifts past a threshold — instead
  of drift being visible only when a human thinks to ask afterwards.
  (`semantic-temporal`.)
- Contradiction genealogy (Issue #3352): reconstruct how conflicting claims
  about a fact evolved across bi-temporal history and provenance, plus a
  `find_contradictions` scan for entity/property contradictions.
  (`semantic-temporal`.)
- Counterfactual exclusion replay (Issue #3357): materialize a **read-only**
  counterfactual view that excludes one source's writes and report the blast
  radius. The real database is never mutated; responses carry a
  `counterfactual: true` marker. (`semantic-temporal`.)
- Trust propagation over derivation lineage (Issue #3382): computed
  confidence as a tree over a fact's derivation lineage, with per-label
  policy and a `trust_breakdown` explainability surface.
  (`semantic-reasoning`.)
- Valid-time-aware trust evaluation (#3382 follow-up): new public
  `AletheiaDB::computed_confidence_as_of_bitemporal` plus
  `TrustOptions::as_of_valid_time` / `TrustOptions::with_as_of_valid_time`, so
  computed confidence over lineage can be evaluated at a caller-supplied
  valid-time coordinate (defaulting to wallclock now when unscoped).
- Knowledge half-life analytics (Issue #3377): read-only survival analysis
  over bi-temporal version history, measuring how long facts of a given kind
  stay true — so an agent can refresh volatile facts and stop over-refreshing
  stable ones.

#### Encryption suite

- Durable encryption-state authority establishing the on-disk source of truth
  for the database's encryption posture (Issue #3616, PR 1 of 4).
- WAL runtime-installable keyring: the write-ahead log can transition from
  plaintext to encrypted while running (Issue #3616 PR2), with keyring
  provisioning at `open()` (Issue #488/#3653).
- `enable_encryption(&mut self, KeyProviderConfig) -> Result<EnableReport>`
  performs an in-place plaintext→encrypted migration, and
  `disable_encryption(&mut self) -> Result<DisableReport>` performs the
  encrypted→plaintext reverse (Issue #3616 PR3/PR4).
- Cold-tier (redb) key rotation, completing full-MEK all-layer key rotation
  across every storage layer (Issue #3617 PR3 of 3).
- New feature flags: `encryption`, `encryption-aws-kms`, `encryption-vault`.

#### GDPR crypto-shred (Issue #3359)

- Subject-key axis foundation for per-subject cryptographic erasure.
- Seal-at-write / unseal-at-read property-path integration, with a
  fail-closed erase-vs-seal race hardening and a public erased accessor.
- Provenance-chain erasure stability (a shredded subject leaves the
  tamper-evident chain verifiable).
- CLI support, plus MCP admin tools `designate_subject` and
  `erase_subject` (tool registry 61→63), with a 1000-target DoS cap on
  designation.
- The keyring + designation registry are folded into `.albk` backups (format
  v7).

#### Namespaces (Issue #3349)

- Core registry model with reserved-key ride-along and elision.
- Storage/query threading: a membership index, namespace-scoped reads, and a
  traversal boundary that respects namespace membership.
- MCP/HTTP namespace parameters and per-namespace counts, plus the
  `create_namespace` / `list_namespaces` / `describe_namespace` MCP tools
  (registry 58→61).
- `ChangeFilter.namespace` for namespace-scoped changefeed subscriptions.

#### Changefeed (Issues #3375, #3216, #3652, #3673, #3678)

- `AletheiaDB::subscribe_changes` in-process subscription primitive with a
  bounded buffer, best-effort at-least-once delivery, and lossless resume via
  `list_changes` (Issue #3375).
- `await_changes` MCP long-poll tool plus the HTTP SSE `GET /changes/stream`
  route (Issue #3652).
- Event-driven await: no worker pinned during the block, prompt slot release
  (Issue #3673).
- Per-principal subscription quota (Issue #3678).
- Filter + limit pushdown into the `list_changes` hot/cold scans (Issue #3216).

#### Query languages (Issues #3622, #558, #557, #548)

- Edge-property `WHERE` + `ORDER BY` predicates for both AQL and Cypher
  (Issue #3622), with consolidated edge-predicate helpers and a `Cow` sort
  path.
- Cypher aggregation — `count`/`sum`/`avg`/`min`/`max`/`collect` (each with
  optional `DISTINCT`) with openCypher implicit grouping (Issue #558).
- Cypher `OPTIONAL MATCH` left-outer patterns (Issue #557).
- Cypher variable-depth traversal `-[:REL*min..max]->` (Issue #548).
- `USE` / `IN NAMESPACE` read-scope grammar in both the AQL and the Cypher
  parser, surfaced through the MCP `query` tool so a namespace can be selected
  in-query rather than only via a tool parameter (Issue #3349).

#### MCP / HTTP surface (Issues #3234, #3368, #3561, #3629, #3353, #3360)

- The MCP tool registry now exposes **74 tools**. The final wave (#3775)
  registered the ten tools whose Rust APIs had landed with their MCP surfaces
  deferred — `create_drift_monitor`, `list_drift_monitors`,
  `delete_drift_monitor`, `query_drift_alarms`, `resolve_drift_alarm` (#3367),
  `contradiction_genealogy`, `find_contradictions` (#3352),
  `counterfactual_replay` (#3357), and `trust_breakdown`,
  `list_trust_policies` (#3382) — and enrolled `get_belief_revisions` in the
  #3353 token budget. Each returns `FAILED_PRECONDITION` with
  `required_feature` when its experimental cohort is not compiled in.
- Structured error codes with a `retriable` flag and per-code `details`
  metadata (Issue #3234).
- Token-budget-aware responses: `max_response_tokens` / `max_response_bytes` /
  `priority_properties` on the budgetable read tools, degrading along a
  disclosed ladder with fetch handles (Issue #3353).
- Cursor continuation for large scans: snapshot-anchored, duplicate-free,
  gap-free paging on the bounded read tools (Issue #3360).
- Per-query resource limits (wall-clock timeout + result-byte cap) extended to
  the read tools, including a default-off memory-budget dimension (Issue #3368).
- Engine-lane per-query resource limits (Issue #3368): the executor now
  enforces limits **cooperatively** inside its pull-based iterator pipeline via
  a row-granular `ResourceGuardIterator` that aborts the scan rather than
  orphaning a background thread. Adds a public Rust builder API
  (`QueryBuilder::with_timeout`/`with_max_rows`/`with_memory_budget`),
  `AletheiaDBConfig::query_limits`, a structured
  `QueryError::ResourceExhausted { dimension, limit, consumed, retriable }`,
  and per-dimension counters via `AletheiaDB::query_limit_counters()`. The
  guard is skipped entirely under a fully-unlimited config, so the
  current-state/temporal hot paths (and the <1µs single-hop target) are
  unaffected.
- Inbound HTTP and MCP-over-HTTP concurrency budgets and body cap, rate-limit
  mounting, and timeout→429 mapping (Issue #3561).
- Constraint / precondition / conflict classification on the legacy JSON-RPC
  write path (Issue #3629/#3234).

#### Bi-temporal, provenance & lineage

- Valid-time writes on the convenience API and the MCP create/update/delete
  node/edge tools via an optional `valid_time` (Issue #3221).
- Valid-time retraction: `retract_node` / `retract_node_detach` /
  `retract_edge` close an entity's valid-time interval without deleting its
  history (Issue #3230).
- Queryable bi-temporal `temporal_extent` reporting the dataset's
  earliest/latest valid-time and transaction-time coordinates (Issue #3238).
- Derivation lineage: version-pinned upstream/downstream fact-to-fact closures
  (`create_*_with_lineage`, `upstream_lineage`/`downstream_lineage`, MCP
  `lineage_upstream`/`lineage_downstream`) (Issue #3371).
- Named snapshots for reproducible reads: pin a name to a bi-temporal
  coordinate whose handle returns identical results regardless of later writes
  (Issue #3370).
- Provenance-weighted retrieval fusion (Rust API + core) (Issue #3372).
- Belief-revision audit — when and why the database changed its mind
  (Issue #3362).
- Tamper-evident provenance hash chain with `aletheia verify` and the
  `verify_chain` / `export_chain_head` MCP tools (Issue #3351).
- Schema constraints — opt-in per-label/per-edge-type property types and
  required keys, enforced at the pre-apply commit hook (Issue #3378).

#### Batching & atomicity

- Atomic multi-write batches with local refs via MCP (Issue #3231): the new
  `apply_batch` tool accepts an **ordered** array of write operations
  (`create_node`, `create_edge`, `update_node`, `update_edge`, `delete_node`,
  `delete_edge`, each supporting the #3221 optional `valid_time`) that commit
  **all-or-nothing** in a single `WriteTransaction` (one WAL batch append,
  one GroupCommit fsync). A `create_node` may carry a `ref` alias; later edge
  operations may reference batch-created nodes as `"$alias"` or positionally
  as `"$<index>"` — forward/unknown/duplicate refs are rejected statically
  with a precise `details.failed_op_index` before any transaction opens. Any
  failure (validation, constraint violation, #3209 detach refusal — enforced
  against committed **and** batch-created edges via a batch-local adjacency
  ledger) rolls the whole batch back: zero writes become visible. On success
  the response returns per-operation results in input order (entity ids,
  version ids for creates/updates) plus a `ref_map` of every alias to its
  committed real id. Batch size is capped (default 1000, tunable via
  `AletheiaMcpServer::with_max_batch_operations`; the limit is echoed on
  rejection per #3226). See
  [docs/guides/mcp-query-tool.md](docs/guides/mcp-query-tool.md#atomic-multi-write-batches-apply_batch).

#### Authentication & RBAC

- Authentication and role-based access control on both server surfaces
  (Issue #3350): the HTTP server (`aletheia-server`) and the MCP server
  (`aletheia-mcp`) require an API key by default and refuse to start with
  zero credentials; anonymous operation is an explicit, loudly-warned
  opt-in (`ALETHEIADB_AUTH_MODE=anonymous`, fail-closed on invalid values).
  Four roles (`admin`/`writer`/`reader`/`metrics`) gate every HTTP route
  and MCP tool via classifications kept in lockstep with
  `docs/guides/access-control-matrix.md` by CI conformance tests. Key
  lifecycle is served by the HTTP `POST/GET /admin/keys` and
  `POST /admin/keys/revoke` endpoints over a persisted, hashed key store
  (`{data_dir}/auth/keys.json`, SHA-256 digests only, `0600`, atomic
  writes with directory fsync); credentials are re-verified per call so
  revocation is immediate. Auth failures are a uniform `UNAUTHENTICATED`;
  role denials are `PERMISSION_DENIED` — both additive to the #3234
  error-code enum. Authenticated writes stamp the verified principal's name
  into version provenance (`provenance.principal`) on the structured
  create/update node/edge paths of both surfaces. See
  [docs/guides/security-quickstart.md](docs/guides/security-quickstart.md).

#### Performance & indexing

- Secondary property (equality) index for `find_nodes_by_property` (Issue
  #3774): a `(label, property)` pair can be opted into a secondary index,
  replacing the O(nodes-per-label) scan-and-compare with a direct lookup. The
  namespace-scoped variant no longer scans then post-filters.

#### Durable workflows (DBOS phases, Issues #3755, #3759)

- Workflow journal schema convention with exactly-once step recording, so an
  agent running a multi-step process across a crash can tell which steps
  already happened instead of repeating a side effect (Phase 3a).
- A safe multi-executor fencing primitive: CAS/lease extensions that close the
  stale-fence collision where two executors stealing an expired lease could
  both stamp the same fence, plus `apply_batch` integration and the new
  `Error::FenceTooLow` (Phase 3e).

#### Tooling & platform

- Shell completions for bash/zsh/fish via `clap_complete` (Issue #3619).
- WebAssembly compatibility groundwork (Issues #3772, #3776): the seven
  non-optional wasm-hostile dependencies moved behind a
  `cfg(not(target_arch = "wasm32"))` target table (Phase 1), and the
  source-level use-sites of the vector and persistence subsystems gated so
  `cargo check` for `wasm32-unknown-unknown` core is green (Phase 2). No
  supported wasm build is shipped yet — this is dependency- and
  compile-layer only.
- LDBC-style benchmark suite with a self-hosted execution path and SF1 /
  large-vector scaling (Issue #3628, `crates/aletheia-bench-ldbc`).

#### Other

- Configurable string-interner cap `max_interned_strings` on
  `PersistenceConfig`, plus elimination of the background-persist infinite
  retry loop (Issue #3716).
- The #3218 unique-constraint registry is now included in `.albk` backups
  (Issue #3663).
- Runtime-installable keyring seams for the index tier (Issue #3708),
  completing the set alongside the merged WAL (#3669) and cold (#3733) seams,
  plus the hot-live `encryption enable` driver that flips a live plaintext
  instance to encrypted without reopening the database.

### Changed

- Vector index loading at startup is now parallel with per-index error
  isolation (Issue #451): with index persistence enabled, all per-property
  HNSW vector indexes load concurrently (one rayon task per property) and a
  corrupted or unreadable vector index is skipped with a warning instead of
  aborting the loading of every remaining index. A skipped index is recovered
  with `AletheiaDB::rebuild_vector_index(property, config)`. See
  [docs/guides/index-persistence-guide.md](docs/guides/index-persistence-guide.md#vector-index-persistence).
- Bulk MCP read responses now evaluate `is_current` against a single
  per-request timestamp (Issue #3391): the wallclock is captured once per
  tool call and every entity's `temporal.is_current` in that response
  (`list_nodes`, `traverse`, `get_outgoing_edges`/`get_incoming_edges`,
  `find_similar`, `find_nodes_at_time`, `hybrid_query`, ...) is judged against
  the same instant, instead of one clock read per serialized entity.
- Removed the legacy single-property temporal vector index state (Issue #450):
  the internal `TemporalVectorIndexState` (which mirrored only the most
  recently enabled temporal index) is gone, and the multi-property
  `temporal_vector_indexes` DashMap (Issue #389) is now the single source of
  truth. No public types were removed, but the property-less temporal APIs
  (`find_similar_as_of` and siblings) now deterministically query the
  **alphabetically first** temporal-indexed property instead of the most
  recently enabled one. Migration: name the property explicitly, e.g.
  `db.find_similar_as_of_in("content_embedding", &query, 10, ts)?`.
- Several breaking behavioral changes are cross-referenced under
  **Breaking changes** above (`PersistenceConfig::default()` no longer enables
  index persistence, #3388; `ReadOps` edge getters now return `Result`, #359).
- `aletheia-server` and the autumn migration spike moved to autumn-web 0.6.0
  (Issue #3761). Both are `publish = false` workspace members, so this does
  not affect the published `aletheiadb` crate.
- The TypeScript client (`@aletheiadatabase/client`, published separately on npm)
  tracks the unified error envelope and gained `priority_properties` support
  on `GET /schema` (Issue #3679).

### Fixed

- Replica reads could observe a partially-applied transaction (#3788): the
  asynchronous-replication applier selected whole `[BeginTx .. CommitTx]`
  frames, but the replay engine then applied the selected frame *operation by
  operation* into current-state storage, which reads do not lock. A read
  landing inside that window could see one node of a two-node commit — a
  referentially inconsistent view (a node whose sibling or edge endpoint did
  not exist yet) returned with no error. The `never torn` half of the
  replication consistency guarantee therefore did not hold for reads concurrent
  with an apply.

  A replica now arms a **current-state apply gate**; the applier publishes each
  batch inside a window, so a gated read sees the state from before the batch or
  after it, never inside it. Point lookups (`get_node`, `get_edge`, edge
  endpoint/label accessors, adjacency lookups, degrees) are atomic with respect
  to an apply. The gate is **disarmed on a primary** (one predictable branch, no
  lock), and is disarmed again after `promote_to_primary()` joins the applier;
  while armed it uses a seqlock — loads only, no atomic read-modify-write — so
  replica reader fan-out still scales across cores. Bulk scans and iterators are
  deliberately not gated (`DashMap` iteration was never a point-in-time snapshot
  even on a primary); use the bi-temporal reads for a true snapshot.

  New coverage: `torn_frame_safety_holds_under_sustained_concurrent_load`
  (`tests/replication_engine.rs`) holds the invariant under continuous apply with
  concurrent readers, and `cargo bench --bench replication_apply_gate` quantifies
  the read-path cost on both a primary and an idle replica. See
  `docs/guides/replication-guide.md` (*Reader isolation during apply*).

  `torn_frame_safety_never_exposes_a_partial_transaction`'s assertion was also
  corrected: it compared the two nodes' presence for *equality*, which flags the
  legitimate interleaving where the apply lands between the two reads (second
  node visible, first not yet read as present). The invariant it should encode —
  and now does — is one-directional: the *first*-written node visible with the
  second missing is the torn shape; the reverse is ordinary staleness.
- Multi-property temporal vector indexes now all receive write-path updates
  (Issue #450): with two or more temporal vector indexes enabled, node
  creates/updates index vectors into **every** matching property index,
  deletes remove the node from every index, and post-commit snapshot
  notifications reach every index. Previously only the most recently enabled
  temporal index was maintained.
- WAL: the flush coordinator no longer appends to an existing segment file
  whose header format version differs from the version the writer emits
  (Issue #3423). Replay derives the parse version solely from the segment
  header, so such an append produced a mixed-version segment whose newer
  entries failed CRC/parsing on recovery. The writer now rolls forward to the
  next segment id on a mismatched (or unreadable) header.
- `create_edge_with_valid_time` now enforces the same "not more than one year
  in the future" cap as every other `*_with_valid_time` operation; it
  previously accepted an arbitrarily-far-future `valid_time` on edges.
- The "valid_time must not precede entity creation" check on
  `update_node_with_valid_time`, `update_edge_with_valid_time`,
  `delete_node_with_valid_time`, and `delete_edge_with_valid_time` now
  compares against the entity's true original creation time instead of its
  most recent version, so backfilling a correction between two existing
  (already backdated) versions no longer fails with a spurious
  `ValidTimeBeforeEntityCreation` error.
- Backup restore no longer calls the process-global `GLOBAL_INTERNER.clear()`
  (Issue #3713), which could corrupt string labels in a concurrently-open
  database sharing the process.
- Recovery refuses a pre-v13 WAL tail instead of corrupting labels (Issue
  #3746). Opening a 0.1.x directory with an unreplayed pre-v13 tail previously
  *succeeded* while silently resolving labels to unrelated interned strings.
  See Breaking changes.
- Key rotation can be cancelled from any generation, not only `v1→v2` (Issue
  #3680). `cancel_pending_rotation` hard-coded the rollback target as the base
  key version, so cancelling an interrupted second (or n-th) rotation
  installed a keyring that could not decrypt the un-migrated files, leaving
  the dataset unrecoverable to its pre-rotation state. The old generation now
  comes from the pending ledger. A pending `enable`/`disable` encryption
  migration is additionally refused rather than driven through the reverse
  rotation pass.
- Cancelling a rotation that would leave the database **split-key** is now
  refused (Issue #3783). `cancel_pending_rotation` drives only the index
  reverse pass, but a full-MEK rotation also re-keys the WAL, cold tier, and
  subject keyring — none of which has a reverse pass. The cancel nevertheless
  cleared the ledger and reported success, so an operator told "the new key
  was never adopted" could discard a key that was still required, making
  new-DEK WAL segments, re-wrapped cold values, and wrapped per-subject DEKs
  permanently undecryptable. It now fails closed with
  `RotationError::UnsupportedCancelWithRekeyedLayers`, naming the offending
  layers and directing the operator to roll **forward** with
  `keys rotate --resume`; the pending ledger is left byte-identical and the
  refusal is audited as `key.rotation.failed`, never `completed`.
- PITR: the vocabulary-drift guard is WAL-version-aware (Issue #3745), so a
  legitimate point-in-time restore whose window crosses a post-backup
  vocabulary change (a new label or property key) succeeds instead of being
  refused with `WindowCrossesVocabularyChange`. A follow-up (Issue #3764)
  narrowed the guard from a whole-archive boolean to per-entry raw-label
  tagging, so a **mixed** archive (out-of-band ≤v12 segments plus a fully-v13
  replay window) restores instead of being conservatively false-rejected.

## [0.1.1] - 2026-05-12

### Fixed

- MCP server startup now uses `AletheiaDB::open_from_env()`, so stdio MCP
  sessions honor `ALETHEIADB_CONFIG` and `ALETHEIADB_DATA_DIR` instead of
  silently creating a fresh ephemeral database.

### Added

- Initial Python SDK package under `python/`, with PyO3 bindings for graph
  CRUD, traversal, temporal queries, vector search, and Cypher/AQL execution.
- Python wheel CI/release workflow for Linux, macOS, Windows, source
  distributions, and Trusted Publishing to PyPI on `python-v*` tags.

### Changed

- `AletheiaDB::new()` is now explicitly tempdir-backed and ephemeral; durable
  entry points should use `AletheiaDB::open_from_env()` or an explicit unified
  config.
- Updated the Python SDK's PyO3 dependency to `0.24`.
- Excluded `python/**` from the root Rust crate package published to crates.io.

## [0.1.0] - 2026-05-06

### Breaking

- **Experimental "Nova" feature split into category flags**
  ([ADR-0050](docs/adr/0050-experimental-feature-categorization.md)).
  The single `nova = []` flag has been replaced with five category flags:
  - `semantic-search` (graduated to **stable**)
  - `semantic-reasoning`
  - `semantic-temporal`
  - `semantic-diagnostics`
  - `semantic-characterization`

  The `nova` umbrella now enables only the four `semantic-*` cohorts. It **no longer
  enables the semantic-search cohort** — add `"semantic-search"` alongside
  `"nova"` in your `features` list to keep prior behaviour:
  ```toml
  aletheiadb = { version = "0.1", features = ["nova", "semantic-search"] }
  ```

- **Path change for graduated modules**: 14 search-cohort modules moved from
  `aletheiadb::experimental::*` to `aletheiadb::semantic_search::*`. Affected
  modules: `fishing`, `gestalt`, `cartographer`, `highlander`, `janus`,
  `chameleon`, `semantic_navigator`, `concept_algebra`, `serendipity`,
  `voyager`, `spectre`, `telepathy`, `tapestry`, `horizon`. Update imports:
  ```rust
  // Before
  use aletheiadb::experimental::fishing::FishingRod;
  // After
  use aletheiadb::semantic_search::fishing::FishingRod;
  ```

### Stabilized

- **Semantic search cohort graduates from experimental** to stable under the
  new `semantic-search` feature flag. Includes 14 modules covering associative
  retrieval, fuzzy pattern matching, clustering, entity resolution, and
  vector-guided traversal. The remaining "Nova" categories continue under
  `semantic-*` flags.

### Added

- `just check-features` recipe verifies each Nova/semantic-search category
  compiles standalone.

#### Phase 2: Hybrid Logical Clock Integration (2026-01-20)

- **Hybrid Logical Clock Timestamps** ([ADR-0024](docs/adr/0024-hybrid-logical-clock-timestamps.md))
  - Replaced simple `i64` timestamps with `HybridTimestamp` (12-byte structure)
  - Combines physical wallclock time (8 bytes) + logical counter (4 bytes)
  - Enables distributed operation with causal consistency
  - Provides strict total ordering for concurrent transactions
  - Maintains MVCC snapshot isolation guarantees
  - 25 new HLC-specific tests, all 1,327+ tests passing

**Breaking Changes:**
- `Timestamp` type alias now maps to `HybridTimestamp` instead of `i64`
- All timestamp parameters require `.into()` for integer literals
- Binary serialization format changed (8 bytes → 12 bytes)
- Arithmetic on timestamps requires wallclock accessor: `(offset + timestamp.wallclock()).into()`

**Migration Guide:**
```rust
// Before (Phase 1):
let timestamp: i64 = 1000;
let later = timestamp + 100;

// After (Phase 2):
let timestamp: Timestamp = 1000.into();
let later: Timestamp = (100 + timestamp.wallclock()).into();

// Or use the From trait:
use aletheiadb::core::temporal::Timestamp;
let timestamp = Timestamp::from(1000);
```

**Performance Impact:**
- Storage: +50% per timestamp (12 vs 8 bytes)
  - Mitigated by anchor+delta compression
  - Overall database overhead: <2%
- CPU: No measurable impact (comparison remains O(1))
- All performance targets maintained

**References:**
- PR #423: Phase 2 HLC Integration (299→0 compilation errors)
- [Logical Physical Clocks Paper](https://cse.buffalo.edu/tech-reports/2014-04.pdf) (Kulkarni & Demirbas, 2014)
- [CockroachDB HLC Blog Post](https://www.cockroachlabs.com/blog/living-without-atomic-clocks/)

---

#### Index Persistence Layer (2026-01-16)

- **Fast Cold Starts** ([ADR-0023](docs/adr/0023-index-persistence-layer.md))
  - Save indexes to disk for 6-30x faster startup
  - Zstd compression reduces disk usage by 60-75%
  - Memory-mapped loading for multi-GB indexes
  - Parallel loading (graph + temporal + vector)
  - Configurable via `PersistenceConfig`

**Performance:**
- 1M nodes: 30-60s WAL replay → 2-5s index loading
- 10M nodes: 5-10min WAL replay → 20-30s index loading
- Compression: ~65% size reduction with Zstd

---

#### Multi-Property Vector Indexing (2026-01-15)

- **Multiple Vector Properties** ([ADR-0022](docs/adr/0022-multi-property-vector-index.md))
  - Support multiple vector embeddings per database
  - Property-scoped vector indexes
  - Independent HNSW configurations per property
  - Temporal vector indexes with semantic drift tracking

**Use Cases:**
- Different embedding models (text vs image)
- Multi-lingual embeddings
- Domain-specific embeddings (code, documentation, data)

---

#### Hybrid Query System (2026-01-14)

- **Unified Query API** ([ADR-0021](docs/adr/0021-hybrid-query-execution.md))
  - Graph traversal + Vector similarity + Temporal queries
  - Builder pattern API
  - Query planner with cost-based optimization
  - Single query combining all three dimensions

**Example:**
```rust
db.query()
    .as_of(valid_time, tx_time)
    .start(alice_id)
    .traverse("KNOWS")
    .rank_by_similarity(&embedding, 10)
    .execute(&db)?;
```

---

#### Concurrent WAL Architecture (2026-01-10)

- **Striped Lock-Free WAL** ([ADR-0020](docs/adr/0020-concurrent-wal-architecture.md))
  - Lock-free ring buffer with 16 stripes
  - Configurable durability modes (Sync, GroupCommit, Async)
  - Background flush coordinator
  - Zero-allocation hot path

**Performance:**
- Sync: ~1.5ms latency, ~600 ops/sec
- GroupCommit: ~10-50ms latency, ~100K ops/sec
- Async: <100ns latency, ~500K ops/sec

---

#### Temporal Vector Search (2026-01-08)

- **Time-Travel Vector Queries** ([ADR-0017](docs/adr/0017-temporal-vector-strategy.md), [ADR-0018](docs/adr/0018-temporal-vector-historical-integration.md))
  - Snapshot-based temporal indexes
  - Point-in-time vector search
  - Semantic drift tracking
  - Integration with HistoricalStorage

**Use Cases:**
- "What was semantically similar in 2023?"
- "How has document meaning changed over time?"
- "Track knowledge evolution for LLM reasoning"

---

#### Embedding Providers (2026-01-04)

- **Pluggable Embedding Generation** ([ADR-0016](docs/adr/0016-embedding-providers.md))
  - OpenAI provider (text-embedding-3-small/large)
  - HuggingFace provider (local models)
  - Ollama provider (local LLMs)
  - ONNX provider (portable inference)
  - Feature flags for optional dependencies

---

### Changed

- **Storage Refactoring (Breaking Change)**: Removed the `ColdStorage` trait and `FileColdStorage` implementation.
  - `RedbColdStorage` is now the sole concrete implementation for cold storage.
  - `TieredStorage` and `MigrationService` now take `Arc<RedbColdStorage>` instead of `Arc<dyn ColdStorage>` or `Box<dyn ColdStorage>`.
  - Simplifies the storage hierarchy and removes dynamic dispatch overhead.
- Improved test coverage to 86.45% line coverage, 89.10% function coverage
- Enhanced CI/CD with automated benchmarking and coverage reporting
- Updated all documentation to reflect HybridTimestamp migration

### Fixed

- Doctest compilation issues in temporal vector examples
- HybridTimestamp deserialization validation for sentinel values
- Cleanup script and temporary file commits in repository

---

## Project Status

**Version:** 0.1.0
**Rust Version:** 1.92+
**License:** MIT OR Apache-2.0

**Test Coverage:**
- Library tests: 1,327 passing
- Doctests: 62 passing
- Property tests: Included
- Total: 1,400+ tests passing

**Performance** (historical averages across 30–212 CI datapoints):
- Node/edge lookup: 25.7 ns / 25.4 ns ✓ (target <1µs)
- Single-hop traversal: 185.8 ns ✓ (target <1µs)
- 3-hop traversal: 24.0 µs ✓ (target <100µs)
- Time-travel reconstruction: 82.8 ns ✓ (target <10ms)
- k-NN search k=10, 10K vectors: 127.2 µs ✓ (target <10ms)
- Graph + vector hybrid k=10: 22.5 µs ✓ (target <20ms)

---

## Contributing

See [docs/DEVELOPMENT_WORKFLOW.md](docs/DEVELOPMENT_WORKFLOW.md) for guidelines on contributing to AletheiaDB.

## References

- [Architecture Documentation](docs/ARCHITECTURE.md)
- [Architecture Decision Records](docs/adr/)
- [Testing Guide](TESTING.md)
- [Development Workflow](docs/DEVELOPMENT_WORKFLOW.md)
