# AletheiaDB Feature Reference

This file holds the feature notes that used to live in `CLAUDE.md`. Each
feature also has a guide under `docs/guides/`; the guide is the full
reference. `AGENTS.md` keeps the rules a contributor must follow.

## Major Features

### Write-Ahead Log (WAL)

Striped lock-free ring buffer architecture for high-throughput concurrent writes.

**Performance:**
- **Synchronous**: ~1.5ms latency, ~600/sec throughput, Full ACID
- **GroupCommit**: ~1ms + fsync latency, up to ~40K/sec throughput, Full ACID
- **Async**: <100ns latency, ~500K+/sec throughput, Eventual durability

**Batch Append API (Issue #219):**
For high-throughput workloads with multiple operations, use `append_batch()` for significant performance improvements:
- Single atomic LSN allocation for all operations
- Better CPU cache locality during serialization
- 20-50% throughput improvement for batch sizes > 10

**See [docs/WAL.md](WAL.md) for comprehensive WAL documentation.**

### Persistence Systems

AletheiaDB provides four persistence layers for different needs:

**1. WAL (Write-Ahead Log)**
- Transaction durability and crash recovery
- Required for data safety
- Up to ~40K commits/sec (GroupCommit mode)

**2. Index Persistence**
- Fast cold starts (6-30x faster than WAL replay)
- Saves current state to disk
- Zstd compression (60-75% size reduction)

**3. Cold Storage**
- Unlimited bi-temporal history on disk
- Three-tier architecture (Hot RAM → Warm Cache → Cold Disk)
- Enables time-travel queries over years of data

**4. Backup / Restore (`*.albk`)**
- Portable single-file artifact capturing complete bi-temporal state (hot + cold tiers)
- Records the vector and temporal vector index configs. A restore enables
  each index again (Issue #3890)
- Atomic write (temp → rename); consistent point-in-time snapshot at WAL LSN
- `AletheiaDB::backup(path)` / `::restore(path)` / `::restore_to_data_dir(path, dir)`
- CLI: `aletheia backup <path>` / `aletheia restore <path>`
- See [docs/guides/backup-restore.md](guides/backup-restore.md)

**See [docs/guides/PERSISTENCE.md](guides/PERSISTENCE.md) for comprehensive persistence documentation.**

### Vector Storage & Indexing

Dense vector embeddings as first-class properties with HNSW k-NN search for semantic similarity.

**Quick Start:**
```rust
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use aletheiadb::index::vector::{HnswConfig, DistanceMetric};

let db = AletheiaDB::new()?;

// Enable vector indexing
db.vector_index("embedding")
    .hnsw(HnswConfig::new(384, DistanceMetric::Cosine))
    .enable()?;

// Store node with embedding - automatically indexed!
let node_id = db.create_node("Document",
    PropertyMapBuilder::new()
        .insert("title", "Introduction to Rust")
        .insert_vector("embedding", &embedding)
        .build()
)?;

// Find similar nodes
let similar = db.find_similar(node_id, 10)?;
```

**Key Features:**
- Multi-property vector indexes (multiple embeddings per database)
- Temporal vector indexes (track embedding evolution over time). When you
  enable the index, it builds its snapshots from history, so it covers old
  data. With index persistence, `{data_dir}/indexes/temporal_vector_indexes.dat`
  records the config, and a reopen rebuilds the index from history. If you
  enable the index again with the same config, nothing changes.
  `max_snapshots` (default 10,000, retention `KeepAll`) sets how far back an
  as-of search goes (Issue #3888, ADR-0063). A snapshot is a change record:
  a commit and an open build no snapshot HNSW. The newest `recent_window`
  snapshots stay in memory; older ones go to a spill file in
  `{persistence.data_dir}/temporal_vector_spill` (with encryption at rest,
  all stay in memory). An as-of search scans a small snapshot or builds an
  HNSW on first use, through a bounded cache. When the HNSW configs are
  equal, the temporal index uses the live HNSW of the vector index. Configure with
  `VectorIndexConfig::temporal_tiers`; watch with
  `temporal_vector_tier_stats` (ADR-0072).
  The `.albk` backup records the configs, so a restore enables the indexes
  again (Issue #3890).
- Semantic drift tracking (detect knowledge changes)
- Full bi-temporal versioning

**See:**
- [docs/guides/vector-search-integration.md](guides/vector-search-integration.md) - Complete API reference
- [docs/guides/vector-search-performance.md](guides/vector-search-performance.md) - Tuning guide
- [docs/VECTOR_SEARCH_DESIGN.md](VECTOR_SEARCH_DESIGN.md) - Architecture and roadmap

### Hybrid Query API

Unified API combining **graph traversal + vector similarity + bi-temporal queries**.

**Quick Start:**
```rust
use aletheiadb::query::QueryBuilder;

// Simple: Graph + Vector hybrid
let results = db.traverse_and_rank(alice_id, "KNOWS", &bob_embedding, 10)?;

// Complex: Full hybrid with builder
let results = db.query()
    .as_of(valid_time, tx_time)
    .start(alice_id)
    .traverse("KNOWS")
    .rank_by_similarity(&bob_embedding, 10)
    .filter(Predicate::gt("score", 0.8))
    .execute(&db)?;
```

**Performance Targets:**
- Single node lookup: <1µs
- 3-hop traversal: <100µs
- k-NN search (k=10, 1M vectors): <10ms
- Graph+Vector hybrid: <20ms
- Full hybrid (temporal): <30ms

A large query runs on all cores by default: scans, filters, hops, counts,
aggregates, `DISTINCT`, `ORDER BY ... LIMIT` and vector ranking over a scan. The
rows and their order do not change
([ADR-0087](adr/0087-one-query-uses-several-cores.md)).

**See [docs/guides/hybrid-query-guide.md](guides/hybrid-query-guide.md) for complete guide.**

### Tiered Storage

Three-tier storage architecture for unlimited historical depth while preserving current-state query performance.

**Architecture:**
- **Hot Tier (RAM)**: Current state and recent history, 22-70ns lookup
- **Warm Tier (LRU Cache)**: Recently accessed history, <1µs lookup
- **Cold Tier (sorted files)**: Compressed historical versions, <1ms lookup

**Quick Start:**
```rust
use aletheiadb::{AletheiaDB, config::AletheiaDBConfig};
use aletheiadb::config::HistoricalConfigBuilder;
use std::time::Duration;

// Configure cold storage via unified config builder
let config = AletheiaDBConfig::builder()
    .historical(
        HistoricalConfigBuilder::new()
            .enable_cold_storage(true)
            .cold_storage_path("data/cold.redb")
            .migration_age_threshold(Duration::from_secs(3600)) // 1 hour
            .max_hot_versions(1000)
            .build(),
    )
    .build();

// A background flush moves old versions to disk.
let db = AletheiaDB::with_unified_config(config)?;

// Or move them now, for example after an import.
let report = db.flush_history()?;
```

**Key Features:**
- Unlimited historical depth on disk
- Pure Rust implementation (no FFI dependencies)
- Current-state performance unchanged (22-70ns)
- Automatic flush by age, number of versions, or memory; manual flush with
  `flush_history()` ([ADR-0089](adr/0089-history-flush-to-cold-tier.md))
- Zstd/LZ4 compression (3-5x compression ratio)
- LSN-based WAL truncation for efficient recovery
- Latency metrics with percentiles (p50, p95, p99)

**See [docs/guides/tiered-storage-guide.md](guides/tiered-storage-guide.md) for complete guide.**

### Background Adjacency Maintenance (Issue #3810)

Adjacency reads (`get_outgoing_edges`, `get_incoming_edges`, traversal) have a
frozen-CSR fast path (~8-14ns) that is only available while the delta buffer and
tombstone set are **globally empty** -- a state only compaction produces.
ADR-0026 shipped a `CompactionScheduler` that no shipping constructor ever
started, so 100% of adjacency reads permanently took the merged (delta) path.

A single **process-wide** worker now services every database's two adjacency
indexes through `Weak` references (**not** two threads per database, and no
shutdown obligation -- dropping a database deregisters it). It compacts an index
when writes go **quiescent** (pending count unchanged across `quiet_ticks`),
which is what actually unlocks the fast path and is size-independent -- closing
ADR-0026's threshold bootstrap gap, where `should_compact()`'s ratio branch is
dead on a fresh index (`frozen == 0`) and a graph under 10,000 edges could never
trigger compaction. `should_compact()`'s size thresholds still bound delta growth
under a burst that never goes quiet, and a **duty-cycle limiter** (default 10% of
one core per index, measured from the last compaction's own cost) keeps a
read/write-interleaved workload off the O(E log E) rebuild cliff. All policy runs
on the worker: neither the read nor the write hot path gains an instruction of it.

Compaction now **publishes the rebuilt CSR before retiring** the delta entries it
absorbed (selectively, so a mid-compaction write is not dropped), and is
serialized with itself. The old order left a window in which an edge was in
neither layer -- a concurrent reader got an adjacency list *missing* those edges,
or an **empty** one on a freshly built graph. The new order's window has an edge
in *both* layers, which readers de-duplicate. Read order is a correctness
contract (counters→frozen on the fast path; delta→frozen→publish-window on the
merged path) and is documented at each reader.

```rust
use aletheiadb::{AletheiaDB, AletheiaDBConfig, AdjacencyMaintenanceConfig};

let db = AletheiaDB::new()?;
db.adjacency_stats().is_fully_compacted();   // true == reads are on the fast path
db.compact_adjacency();                       // force it now (bulk load, benchmarks)

// Opt out (reads stay correct, they just keep taking the merged path):
let config = AletheiaDBConfig::builder()
    .adjacency(AdjacencyMaintenanceConfig::disabled())
    .build();
```

During WAL replay, `open()` holds the worker (Issue #3850). After replay,
`open()` compacts once on the calling thread and releases the hold. The worker
does not compact a half-replayed index. The work of `open()` does not change
with timing.

`ALETHEIADB_ADJACENCY_MAINTENANCE=off` disables it for a whole process -- the
opt-out for `AletheiaDB::new()`/`open()`, which take no config, and the switch a
profiler flips to compare the two read paths in one binary.

**See [docs/adr/0060-background-adjacency-maintenance.md](adr/0060-background-adjacency-maintenance.md).**

**Buffer-reuse reads (Issue #3808).** `get_outgoing_edges` / `get_incoming_edges`
(and `_with_label`) allocate one `Vec` on each call, on the frozen path and on
the merged path. In a loop, use the `_into` form with one buffer:
`get_outgoing_edges_into(node, &mut buf)`. It appends (call `buf.clear()`
first) and returns the count appended. It does not allocate when `buf` has
capacity. Unlike `_iter`, it keeps no shard guard. On a replica, it runs in the
apply gate. The gate can retry a read: `ApplyGate::read_append` truncates the
buffer before each attempt. See
[docs/adr/0068-buffer-reuse-adjacency-reads.md](adr/0068-buffer-reuse-adjacency-reads.md).

### MCP Server (Claude Integration)

Model Context Protocol server enabling LLMs to interact with AletheiaDB.

**Quick Start:**
```bash
# Run the MCP server (communicates over stdio). Authentication is required
# by default: without a credential the server exits 1 at startup.
ALETHEIADB_BOOTSTRAP_ADMIN_KEY="$(openssl rand -base64 32)" \
  cargo run --bin aletheia-mcp --features mcp-server

# Or explicitly opt into anonymous mode (local development only):
ALETHEIADB_AUTH_MODE=anonymous cargo run --bin aletheia-mcp --features mcp-server
```

**Daemon-owned mode (Issue #2905)**: AletheiaDB is single-writer, but MCP
clients spawn one server process per session — so without a daemon each session
either gets its own **ephemeral** database or is refused, because another
process has the **same** data directory open (Issue #4030, ADR-0077) (on Windows the live
`aletheia-mcp.exe` handles also break `cargo install --force` with
`Access is denied. (os error 5)`). `aletheia daemon start` makes **one**
`aletheia-daemon` process the local owner of the WAL, indexes, and recovery,
serving REST + **MCP over Streamable HTTP at `/mcp`** + OpenAPI + `/metrics` from
one autumn-web app (the routes are shared with the parity-tested proving ground
via `aletheia_server::all_routes`, and the same `/mcp` security gate applies:
uniform `UNAUTHENTICATED` 401, per-tool RBAC 403, unknown tool names refused
fail-closed). It claims `{data_dir}/daemon.lock`, so a second daemon on the same
directory **refuses to start** (a lock from a crashed daemon is reclaimed by
liveness, not deleted blindly). MCP clients that speak HTTP connect to `/mcp`
directly; command-based clients run `aletheia-mcp` with `ALETHEIADB_DAEMON_URL`
(or `--daemon-url`) set, which turns it into a **stdio↔HTTP relay** that forwards
JSON-RPC frames verbatim and **never calls `open_from_env()` or opens local
storage** — so N sessions share one database. The relay makes no access-control
decisions (it forwards `ALETHEIADB_MCP_API_KEY` as `Authorization: Bearer`; the
daemon decides), never silently falls back to an embedded database when the
daemon is unreachable (it answers a JSON-RPC transport error naming
`aletheia daemon status`), and exits 0 on stdin EOF when its client disconnects —
the daemon is the long-lived process. Omitting the daemon URL preserves the
**embedded** stdio mode exactly. `aletheia daemon start --surface legacy` keeps
launching the older HTTP-only `aletheia-server`; `aletheia daemon status [--json]`
reports liveness, the base URL, the `/mcp` endpoint, and a paste-ready
`mcpServers` client config. Liveness/stop work on Windows (`tasklist` filtered on
pid **and** image name and parsed by column, `taskkill`), Linux (`/proc`), and
other Unix (`kill(pid,0)` + `ps`). The ownership claim is honored by every
storage-opening process — the CLI, embedded `aletheia-mcp`, and `aletheia-server`
all refuse a directory a live daemon owns — and is resolved from
`ALETHEIADB_DATA_DIR` **or** an `ALETHEIADB_CONFIG` TOML's `persistence.data_dir`.
It is advisory (pid-file based, exclusively created and ownership-checked on
release), not OS-enforced. The daemon binary lives in the `aletheia-server`
workspace member: `cargo install --path crates/aletheia-server`. Anonymous auth
on a non-loopback bind is **refused** unless
`ALETHEIADB_ALLOW_ANONYMOUS_NETWORK=1`. The daemon's `/mcp` lists a short
**progressive catalog** by default (13 core tools + `search_tools` +
`call_tool`; `ALETHEIADB_MCP_CATALOG=full` lists all). The gate checks RBAC
against the inner tool of `call_tool` (Issue #3916). See
[docs/guides/daemon-mode.md](guides/daemon-mode.md).

**Available Tools:**
| Category | Tools |
|----------|-------|
| **Nodes** | `get_node`, `create_node`, `update_node`, `delete_node`, `delete_node_cascade`, `retract_node`, `list_nodes`, `count_nodes` |
| **Edges** | `get_edge`, `create_edge`, `update_edge`, `delete_edge`, `retract_edge`, `get_outgoing_edges`, `get_incoming_edges`, `count_edges` |
| **Batch** | `apply_batch` (ordered multi-op write batch committing all-or-nothing in one transaction; edge ops may reference batch-created nodes via `$alias`/`$<index>` local refs; see below) |
| **Traversal** | `traverse` (multi-hop graph traversal; optional bi-temporal `as_of_valid_time`/`as_of_transaction_time`) |
| **Vector** | `find_similar`, `enable_vector_index`, `list_vector_indexes` |
| **Embeddings** | `embed_query`, `embed_text`, `semantic_search`, `create_node_with_embedding`, `update_node_embedding` (generate embeddings from text and run text-based semantic search; require the `embeddings` feature + a configured model, else return a structured unavailable/precondition error — see [docs/EMBEDDINGS.md](EMBEDDINGS.md#mcp-embedding-tools)) |
| **Semantic** | `semantic_path`, `concept_analogy`, `concept_mean`, `find_duplicate_candidates`, `semantic_horizon`, `context_aspects` (read-only analysis over the stable `semantic-search` cohort; gated on the `semantic-search` feature — return `FAILED_PRECONDITION` with `required_feature` when absent; see [docs/guides/mcp-semantic-search-tools.md](guides/mcp-semantic-search-tools.md)) |
| **Temporal** | `get_node_at_time`, `get_edge_at_time`, `find_nodes_at_time` (point-in-time find by label/property, no NodeId needed), `get_node_at_valid_time`, `get_node_at_transaction_time`, `get_edge_at_valid_time`, `get_edge_at_transaction_time` (single-dimension point-in-time reads), `get_node_history`, `get_edge_history`, `diff_node_versions`, `diff_edge_versions` (version history + pairwise diff), `temporal_extent` (dataset's queryable bi-temporal extent; optional by_label breakdown), `get_belief_revisions` (audit when/why the database changed its mind about a node/edge — classified revision sequence + confidence trajectory; requires the `semantic-temporal` feature; see below) |
| **Changefeed** | `list_changes` (pull: what changed in a tx-time window), `await_changes` (push long-poll: block for the next committed changes; see below) |
| **Drift alarms** | `create_drift_monitor`, `list_drift_monitors`, `delete_drift_monitor`, `query_drift_alarms`, `resolve_drift_alarm` (declare/manage semantic-drift monitors and query/resolve durable drift alarms; require the `semantic-temporal` feature — else `FAILED_PRECONDITION` with `required_feature`; Issue #3367) |
| **Contradiction** | `contradiction_genealogy`, `find_contradictions` (reconstruct how conflicting claims about a fact evolved across bi-temporal history + provenance, and scan for entity/property contradictions; require the `semantic-temporal` feature; Issue #3352) |
| **Counterfactual** | `counterfactual_replay` (materialize a read-only counterfactual view excluding a source's writes and report the blast radius; the real DB is never mutated; response carries a `counterfactual: true` marker; requires the `semantic-temporal` feature; Issue #3357) |
| **Trust** | `trust_breakdown`, `list_trust_policies` (explain a fact's computed confidence as a tree over its derivation lineage, and list the active trust-propagation policies; require the `semantic-reasoning` feature; Issue #3382) |
| **Hybrid** | `hybrid_query` (combined graph + vector + temporal; every argument applies to every combination, see [the query tool guide](guides/mcp-query-tool.md#hybrid_query-how-the-arguments-combine-issue-4118)) |
| **Lineage** | `lineage_upstream` / `lineage_downstream` (fact-to-fact derivation closure in both directions; the write tools take an optional `derived_from`) |
| **Query** | `query` (execute a single read-only Cypher/AQL statement; see below) |
| **Schema** | `get_schema` (node labels, edge types, and property keys, each with counts; optional bi-temporal `as_of_valid_time`/`as_of_transaction_time`) |
| **Stats** | `database_stats` (holistic snapshot: current size, bi-temporal depth + anchor/delta compression, hot/warm/cold tier distribution, WAL state; no arguments) |
| **Property indexes** | `enable_property_index` (`kind`: `equality` for `=`, `ordered` for `=`, ranges, `STARTS WITH` and `ORDER BY ... LIMIT`), `drop_property_index`, `list_property_indexes` (see [the guide](guides/property-indexes.md)) |
| **Constraints** | `enable_unique_constraint` (enable a uniqueness constraint on a label+property pair; fails fast on existing duplicates), `list_unique_constraints` (list active uniqueness constraints) |
| **Namespaces** | `list_namespaces`, `describe_namespace`, `create_namespace` (agent-scoped namespaces — register/list/describe scopes with O(1) current-state node/edge counts; writing to an unknown namespace auto-registers it; see Namespaces guide) |
| **Audit** | `audit_export` (produce a SIGNED, self-contained bi-temporal + provenance audit export of one node/edge, verifiable OFFLINE with only the signer's public key — for compliance, GDPR/CCPA subject-access, legal discovery; optional `redact_keys`) |
| **GDPR crypto-shred (Admin)** | `designate_subject`, `erase_subject` (the only Admin-class tools; designate GDPR erasure targets then irreversibly destroy their key material — sealed payload becomes permanently undecryptable — returning a signed erasure attestation; require encryption configured; see [docs/guides/crypto-shred.md](guides/crypto-shred.md)) |

**Atomic multi-write batches (Issue #3231)**: `apply_batch` accepts an
**ordered** array of write operations (`create_node`, `create_edge`,
`update_node`, `update_edge`, `delete_node`, `delete_edge`, each supporting
the #3221 optional `valid_time`, plus `compare_and_set_node` — a
version-precondition CAS on a committed node whose stale expected version
aborts the whole batch → zero writes) committing **all-or-nothing** in one
`WriteTransaction` (single WAL batch append / GroupCommit fsync) — an LLM
builds an entity-with-relationships subgraph in ONE call instead of N calls
with N−1 possible partially-committed states. A `create_node` may carry a
`ref` alias; later edge operations reference batch-created nodes as
`"$alias"` or positional `"$<index>"` endpoints, freely mixed with committed
integer ids; forward/unknown/duplicate refs, malformed ops, and over-cap
batches (default 1000 ops, `with_max_batch_operations`, limit echoed per
#3226) are rejected statically **before any transaction opens**. Every
per-operation error carries `details.failed_op_index` (JSON `null` for
commit-phase failures like a retriable `CONFLICT` and for the over-cap
rejection; absent on top-level malformed-request errors); any acknowledged
failure means **zero** writes take effect. The WAL frames each transaction
(#3413), so recovery replays a batch whole or not at all. If the commit step or
the apply fails after the WAL append, an `AbortTx` record makes recovery drop
the batch (#3799). An error that says the durability status is UNKNOWN can
still replay (always so after a failed flush wait). After a failed apply, live
reads can see part of the batch, and the database refuses writes and snapshots
until reopen (ADR-0062).
In-batch `delete_node` honors the #3209 DETACH contract against committed
AND batch-created edges (batch-local adjacency ledger; distinct edges, a
self-loop counts once). Success returns per-op results in input order (ids +
version ids for creates/updates) and a `ref_map` alias→committed-id. v1
limits: no update/delete of batch-created refs, one write per committed
entity per batch, no version_id on deletes. See
[docs/guides/mcp-query-tool.md](guides/mcp-query-tool.md#atomic-multi-write-batches-apply_batch).

**`query` tool (read-only Cypher/AQL):** Lets an LLM answer a multi-hop,
filtered, temporally-scoped question with **one declarative statement** instead
of chaining `get_node`/`traverse`/filter calls. Accepts `language`
(`"cypher"` | `"aql"`), `query` (the statement), optional `params` (`$param`
bindings, Cypher only — numeric arrays are treated as embeddings), and `limit`
(default 100, max 10000). Returns `{language, columns, rows, row_count,
truncated}`. It is **read-only**: mutating clauses
(CREATE/MERGE/SET/DELETE/REMOVE/DETACH/DROP/CALL/FOREACH/LOAD) are rejected
before execution and never write. Errors come back as a structured
`{error:{kind, message, clause?, language}}` payload (kinds: `invalid_request`,
`read_only_violation`, `language_unavailable`, `parse_error`,
`unsupported_construct`, `invalid_params`, `runtime_error`) so the caller can
self-correct. When the `cypher` feature is not compiled in, `language:"cypher"`
returns `language_unavailable` (AQL is always available). The query tool's
`kind` field is preserved verbatim; the uniform `code`/`retriable` fields
below are carried additively alongside it. See
[docs/guides/mcp-query-tool.md](guides/mcp-query-tool.md).

**Structured error codes with retriable flag (Issue #3234)**: Every MCP tool
error response is `{"error": {"code", "message", "retriable", "details"?}}`.
`code` is drawn from a small, stable enum -- `NOT_FOUND`, `INVALID_ARGUMENT`,
`CONSTRAINT_VIOLATION`, `FAILED_PRECONDITION`, `CONFLICT`, `UNAVAILABLE`,
`INTERNAL` -- so an LLM/caller branches on category (retry transient errors,
repair invalid arguments, escalate the rest) with zero substring matching.
`message` preserves the pre-existing free text (the change is additive);
`retriable` is `true` **only** for transient classes (timeouts, clock skew,
serialization/write conflicts -- `UNAVAILABLE` and most `CONFLICT`s), always
`false` for caller-fault classes (not-found, invalid-argument, constraint,
failed-precondition); `details` carries per-code structured metadata (e.g.
the #3209 DETACH refusal is `FAILED_PRECONDITION` with
`details.connected_edges`; a unique violation is `CONSTRAINT_VIOLATION` with
`details.existing_node_id` -- the legacy top-level fields remain alongside).
Recovery loop: `retriable: true` -> retry with backoff; `INVALID_ARGUMENT` /
`FAILED_PRECONDITION` / `CONSTRAINT_VIOLATION` -> repair the call from
`message` + `details` and re-issue; otherwise escalate. Codes may be added
over time but never change meaning; treat unknown codes as non-retriable. See
[docs/guides/mcp-query-tool.md](guides/mcp-query-tool.md#structured-error-codes-and-the-retriable-contract).
For a database error, the code table is `Error::classify` in
`src/core/error_code.rs` (Issue #3899). MCP, the HTTP query path
(`execute_query`, `bulk_execute_query`, `find_node`), and the Python SDK
(`e.code`, `e.retriable`) use it. The HTTP `from_db_error` arms add `details`;
their codes must agree with the table. Do not make a new copy of the table.
**The HTTP surface now shares this exact nested envelope (breaking change):**
`AletheiaHttpError` emits `{"error":{"code","message","retriable","details"?}}`
(with `trace_id`, when present, a **top-level** sibling of `error`) — the legacy
flat HTTP body (`{"success":false,"error":"<msg>","code":…}`, top-level
`success`/`error`/`code`/`retriable`/`details`) has been **removed**, so HTTP and
MCP error bodies are byte-shape-identical. Success responses are unchanged
(`{"success":true,"data":…}`).
**Framework-answered errors (Issue #3915)**: errors the web framework answers
before a handler runs (404 unknown route, 405, 413 body cap, 400/415/422 body
rejections, bad `Host`, 429 rate limit, 503 deadline/load shed) use the same
envelope on both HTTP servers, through `aletheiadb::http::FrameworkErrorLayer`
(autumn's user-layer slot, also in the legacy test router) and
`EnvelopeExceptionFilter` (errors raised outside that slot). The status table
is `classify_status` in `src/http/framework_errors.rs`; do not copy it. The
layer rewrites only error responses that are not `application/json`, so
handler envelopes and MCP JSON-RPC bodies pass through. **Rate limiting** is
opt-in on both servers (`ALETHEIADB_RATE_LIMIT_RPS` / `_BURST`, or
`RateLimitConfig::new` / `SecurityConfig::with_rate_limit`):
`NativeRateLimitLayer` mounts autumn's own `RateLimitLayer` keyed per
authenticated principal (a valid API key, verified first by
`RateLimitPrincipalLayer`) and per peer IP otherwise. It is mounted in the user
slot rather than enabled through `[security.rate_limit]`, because autumn's
`/mcp` envelope stack would key MCP by IP and answer problem+json. It covers
HTTP routes and MCP `tools/call` (charged once, on the replay). The `/mcp` gate
holds a clone of the same limiter, so the buckets are shared. It charges
non-tool methods, refused frames, and auth failures (per peer IP). It does not
charge a passing `tools/call` (Issue #3919). See
[docs/adr/0069-framework-errors-and-native-rate-limiting.md](adr/0069-framework-errors-and-native-rate-limiting.md)
and [docs/adr/0070-mcp-gate-rate-limiting.md](adr/0070-mcp-gate-rate-limiting.md).

**Database stats (Issue #3222)**: `database_stats` (no arguments) returns a
holistic snapshot in one call so an LLM/operator can orient itself before
querying: `current` (node/edge counts), `historical` (total/unique version
counts plus anchor/delta breakdown and `compression_ratio` — the bi-temporal
depth held **in RAM**; versions migrated to the cold tier are counted under
`cold_storage` instead), `cold_storage` (`{enabled: false}` when the
disk tier is not configured — never misleading zeros — or counters plus a
`tier_access` hot/warm/cold read distribution when it is), and `wal`
(`enabled`, `durability_mode` token, `current_lsn`, `total_appends`,
`healthy`). Backed by the public `AletheiaDB::stats()` returning a
serializable `DatabaseStats`; every field is an O(1)/cached counter read
(no version scans; see Issue #212), so it is safe to call frequently. See
[docs/guides/mcp-query-tool.md](guides/mcp-query-tool.md#database-stats-and-storage-tier-health-database_stats).

**Per-query resource limits (Issue #3368)**: the wall-clock-timeout and
result-byte-cap enforcement that guards the `query` tool now also governs the
read tools — `traverse`, `hybrid_query`, `find_similar`, `get_node_at_time`,
`get_edge_at_time`, `find_nodes_at_time`, plus the six #2907 semantic-search
analysis tools (`semantic_path`, `concept_analogy`, `concept_mean`,
`find_duplicate_candidates`, `semantic_horizon`, `context_aspects`) enrolled for
uniform coverage — wrapped at the dispatch seam
(`RESOURCE_LIMITED_READ_TOOLS`), reusing the `query` tool's timeout thread-race
and bounded in-flight-worker DoS guard. A breach returns `RESOURCE_EXHAUSTED`
with `details.dimension` (`wall_clock_timeout`, retriable; `result_bytes`,
non-retriable) — but via **tool-agnostic** emitters that produce the plain
#3234 envelope (`{error:{code,message,retriable,details}}`); unlike the `query`
tool's builders these carry **no** `kind` and **no** `language` field (a
wrapped read tool is not a query language) and their remediation is
tool-neutral (no `limits.timeout_ms`/`limits.max_response_bytes` advice, since
these tools have no per-call `limits` override in v1). Ordering is cursor
(#3360) → resource cap → token budget (#3353). **Overhead:** the output is
unchanged under the default config, but the zero-overhead inline path applies
**only** when the effective timeout is `0` (the `disabled()` config); under the
*default* config the effective timeout is 30_000 ms, so each covered call runs
on a timeout-race worker (exactly like the `query` tool) — response-identical
but not free. Workers come from a per-server pool that reuses its threads
(`src/mcp/server/worker_pool.rs`, Issue #4104,
[ADR-0081](adr/0081-mcp-read-worker-pool.md)), so a call pays for a handoff to
another thread and back, not for a new thread; `benches/mcp_timed_reads.rs`
measures it. The `max_in_flight_queries` cap
(default 64) is a **single shared pool** across the `query` tool and these
wrapped read tools, so a flood of slow calls to one can make the others return
`UNAVAILABLE` (bounded, retriable); a per-class sub-budget is a Lane-2
follow-up. `database_stats` additively surfaces a
`resource_limits` block (`timeout_terminations`, `byte_cap_terminations`,
`override_rejections`) from process-lifetime atomic counters (the
`DatabaseStats` struct/storage layer are untouched; row-cap breaches are **not**
counted — they self-disclose via `truncated`/`has_more`). **v1 scope for these
read tools:** server defaults only (no per-call `limits` override), **post-hoc**
byte cap (the response is fully serialized then rejected if over cap). See
[docs/guides/mcp-query-tool.md](guides/mcp-query-tool.md#extended-to-the-read-tools-issue-3368-residue).
**Engine lane (landed):** the executor now enforces limits *cooperatively*
inside its pull-based iterator pipeline via a `ResourceGuardIterator` — a
row-granular guard checked before each `next()` that aborts the scan (no
orphaned background thread), closing most of the deferred "Lane-2" work: a
public **Rust builder API** (`QueryBuilder::with_timeout`/`with_max_rows`/
`with_memory_budget`) + `AletheiaDBConfig::query_limits`
(`EngineQueryLimitsConfig`, default/override/ceiling mirroring the MCP+HTTP
merge), a **memory-budget** dimension (an `estimate_row_bytes` working-memory
proxy, default-off; also wired into the MCP `query` tool so its detached
timeout-race worker self-cancels near its deadline), structured
`QueryError::ResourceExhausted { dimension, limit, consumed, retriable }` →
`RESOURCE_EXHAUSTED`, per-dimension counters via
`AletheiaDB::query_limit_counters()` (deliberately **not** on `DatabaseStats`),
a **benchmark** (`benches/query_resource_limits.rs`, guard-on vs -off — the
guard is off the direct current-state/temporal hot paths the standard suite and
the <1µs single-hop target measure, so 0% there), a **concurrency soak**
(`tests/query_resource_limits_soak.rs`), and an LLM **self-correction** test.
The guard is skipped entirely under a fully-unlimited (`disabled()`) config
(zero-alloc fast path). Still deferred: true per-allocation memory accounting +
spill, HTTP-surface memory dimension, per-call overrides on the MCP read tools.
See [docs/guides/query-resource-limits.md](guides/query-resource-limits.md).

**Valid-time writes (Issue #3221)**: `create_node`, `create_edge`,
`update_node`, `update_edge`, `delete_node`, and `delete_edge` accept an
optional `valid_time` (ISO 8601 / RFC 3339 or microseconds since epoch) so a
caller/LLM can record when a fact became true in the real world, independent
of when it was recorded. On a delete, `valid_time` only dates the deletion
record: the fact is withdrawn at every valid time. To record when a fact
stopped being true, use `retract_node` / `retract_edge` (below). Omitting it
reproduces prior behavior exactly (valid time defaults to the transaction
time). On `delete_node`, `valid_time` is not supported together with `detach: true`
(cascade delete does not support backdating). Transaction time is always
system-assigned and cannot be set. See
[docs/guides/mcp-query-tool.md](guides/mcp-query-tool.md#recording-facts-at-a-specific-valid-time).

**Valid-time retraction (Issue #3230)**: `retract_node` / `retract_edge`
close an entity's valid-time interval at an optional `valid_time` (default
now) **without deleting its history** -- `AS OF VALID_TIME` before `T` still
returns the fact, at/after `T` does not, and `AS OF SYSTEM_TIME` before the
retraction's commit still shows it open-ended (append-only). `retract_node`
mirrors the #3209 safe-by-default contract (refuses with `connected_edges`
unless `detach: true`, which co-retracts edges and reports
`edges_retracted`); re-retraction is an idempotent no-op returning the
existing `[valid_from, valid_to)` interval. An optional `provenance` records who
said that the fact ended (Issue #4265). Rust API:
`retract_node(_detach)` / `retract_edge` on `AletheiaDB`. See
[docs/guides/mcp-query-tool.md](guides/mcp-query-tool.md#retracting-a-fact-closing-valid-time).

**Append-only valid-time supersession on update (ADR-0061)**: an update with
`valid_from = t` no longer leaves the superseded version's valid-time prefix
unreachable. The version whose valid interval contains `t` is closed on the
transaction axis only (#3504: recorded valid intervals are never rewritten, so
earlier-tx snapshots still see it open-ended), and a **structural carry-forward**
version re-records its content over `[old_valid_from, t)` at the update's
commit. The still-recorded versions of a live entity therefore partition valid
time with no gaps or overlaps: an as-of read between two versions returns the
earlier one. A **backfill** (`t` before later versions) covers only
`[t, next_valid_from)` and re-asserts the open head, so the successor and current
state are unchanged; an update at exactly the current `valid_from` is a
degenerate replace. Structural versions carry the reserved
`STRUCTURAL_VERSION_TAG` id bit (`VersionId::is_structural`), persist through
every format without a format change, are skipped by `list_changes` and by
`get_*_history` / `get_*_at_version` (history lists writes), and are exempt from
the per-entity version cap. `get_node_valid_time_slices` /
`get_edge_valid_time_slices` return the current partition. Delete
withdraws every slice; retraction keeps the earlier slices. Still-recorded
versions never migrate to the cold tier. See
[docs/adr/0061-append-only-valid-time-supersession.md](adr/0061-append-only-valid-time-supersession.md).

**Point-in-time (AS OF) traversal (Issue #3225)**: `traverse` accepts optional
`as_of_valid_time` / `as_of_transaction_time` (ISO 8601 / RFC 3339 or
microseconds since epoch), independently settable (valid-time only, tx-time
only, both, or neither), so an LLM can ask "who did Alice know on
2024-01-01?" in one call instead of stitching together point-in-time node
lookups edge-by-edge. When a temporal coordinate is supplied, traversal
follows only edges and nodes valid at that bi-temporal point (edges created
after the coordinate, or whose valid interval doesn't contain it, are
excluded; a node no longer valid at the coordinate stops traversal from
continuing past it) and node properties reflect their state at that
coordinate; when neither is supplied, behavior is unchanged (current-state
traversal). Each dimension defaults independently to the current time when
the *other* one is supplied but it isn't, mirroring `get_schema`'s `as_of_*`
convention -- note that recalling a since-deleted edge requires anchoring
*both* dimensions before the deletion, not just `as_of_valid_time` (see the
guide below for why). See
[docs/guides/mcp-query-tool.md](guides/mcp-query-tool.md#point-in-time-as-of-graph-traversal).

**Point-in-time (AS OF) node find (Issue #3236)**: `find_nodes_at_time`
resolves *"the Person named Alice, as of 2024-01-01"* in one call, without a
prior `NodeId` -- the entry-point resolver the #3225 AS OF traversal assumes
the caller already has. It accepts `label` (required), optional
`property_key` + `property_value` (both-or-neither, mirroring `list_nodes`),
`valid_time` (required, ISO 8601 / RFC 3339 or microseconds since epoch),
optional `transaction_time` (defaults to now), and `limit`/`offset` (same
clamps as `list_nodes`; results sorted by node id for stable pagination).
Each returned node is reconstructed **as it existed** at
`(valid_time, transaction_time)` -- not its current state -- and nodes that
did not exist (or whose property value did not hold) at that point are
excluded. With both dimensions at now, the result set equals the
current-state `list_nodes` property lookup *for nodes whose valid interval
has begun* (a #3221 future-dated `valid_from` node is in current state but
not yet visible at `(now, now)`). The response echoes the resolved
`valid_time`/`transaction_time` (RFC 3339). Nodes since deleted from current
state are found too (candidates come from history, not the live index), but
recalling superseded or deleted states requires anchoring *both* dimensions
before the superseding write, exactly as with #3225. Backed by the
`AletheiaDB::find_nodes_at_time` / `find_nodes_by_property_at` convenience
API (returning `NodesAtTime`). v1 scans historical version heads, capped at
the same `max_schema_as_of_entities` limit bi-temporal `get_schema` uses
(default 50,000, lowest node ids kept); when truncated the response sets
`sampled: true` and `total_matching` counts matches within the sampled
candidate set only. Properties are reconstructed only for label matches; a
temporal label index is a deliberate follow-up. See
[docs/guides/mcp-query-tool.md](guides/mcp-query-tool.md#point-in-time-as-of-node-find-by-label-and-property).

**Temporal bounds on read responses (Issue #3232)**: every node/edge read
response (`get_node`, `create_node`, `update_node`, `get_edge`, `create_edge`,
`update_edge`, `list_nodes`, `traverse`, `get_outgoing_edges`,
`get_incoming_edges`, `find_similar`, `hybrid_query`, and all
`get_*_at_time`/`at_valid_time`/`at_transaction_time` tools) carries an
additive `temporal` block stamping the bi-temporal bounds of the exact
version returned: `valid_from`/`valid_to`/`transaction_from`/`transaction_to`
as RFC 3339 strings (UTC, `Z` suffix) plus `is_current`. Open-ended bounds are
explicit JSON `null` (present, never omitted); `is_current` is `true` iff the
version's transaction interval is open AND the wallclock now falls within its
valid interval (false for superseded versions returned by point-in-time reads
and for expired or not-yet-valid facts). In the rare case version metadata
cannot be loaded, the whole `temporal` block is omitted (mirroring
`provenance`). The shape is identical for nodes
and edges, current and point-in-time; `get_node_history` keeps its existing
microseconds-as-string format. See
[docs/guides/mcp-query-tool.md](guides/mcp-query-tool.md#temporal-bounds-on-read-responses).

**Vector properties are elided by default (Issue #3220)**: `get_node`,
`list_nodes`, `get_edge`, `list_edges`, `get_outgoing_edges`,
`get_incoming_edges`, `traverse`, `find_similar`, `hybrid_query`, and
`find_nodes_at_time` replace vector/embedding properties with a
`{type, dim, elided: true}` descriptor
(or `{type: "sparse_vector", dim, nnz, elided: true}` for sparse vectors)
instead of the raw float array -- a single embedding can otherwise cost
thousands of tokens of context an LLM can't reason over. Pass
`include_vectors: true` on the request to receive the full array. This does
not affect `find_similar`'s `score` or `hybrid_query`'s `similarity_score`,
which are always returned in full, nor the write path (`create_node`,
`update_node`, `create_edge`, `update_edge`) or the single-entity
temporal/history tools (`get_node_at_time`, `get_edge_at_time`,
`get_node_history`), which have no `include_vectors` flag and always return
full vectors.

**Token-budget-aware responses (Issue #3353)**: the twenty budgetable read
tools — `get_node`, `list_nodes`, `get_edge`, `list_edges`,
`get_outgoing_edges`, `get_incoming_edges`, `traverse`, `find_similar`,
`semantic_search`, `hybrid_query`, `query`, `find_nodes_at_time`,
`get_node_history`, `get_schema`, `semantic_path`, `concept_analogy`,
`concept_mean`, `find_duplicate_candidates`, `semantic_horizon`,
`context_aspects`
(the single source of truth is `BUDGETABLE_READ_TOOLS`; not *every* read tool —
e.g. `get_node_at_time`, `get_edge_history`, `diff_node_versions`,
`temporal_extent`, `database_stats`, `count_nodes` are out of scope) — accept an
optional `max_response_tokens` (estimated as `ceil(utf8_bytes / 4)`) or the
byte-exact `max_response_bytes`, so a context-bounded caller can say "spend at
most N tokens answering this" instead of guessing a row `limit`. These three
parameters (`max_response_tokens`, `max_response_bytes`, `priority_properties`)
are injected into each budgetable tool's advertised `inputSchema.properties`, so
they are machine-discoverable, not just described in prose. The serialized
response — **including its own truncation metadata** — is guaranteed not to
exceed the stated budget (hard contract, CI conformance sweep 256..32K tokens,
0 overruns). This bound governs **success** responses; a structured *error*
response (e.g. the too-small-budget `INVALID_ARGUMENT` below) is itself small
and returned intact. The rare non-object success payload (JSON scalar/array or
plain text) cannot degrade along the entity ladder but is still held to the byte
cap via a disclosed truncation marker (never emitted unbounded). Over budget the
response degrades along a deterministic, disclosed ladder — full →
`elided_properties` (bulky property values become `{elided: true, ...}`
descriptors, reusing #3220's convention, and only when the descriptor is
actually smaller than the value, so the ladder never enlarges the response) →
`entity_summaries` (properties reduced to protected keys;
ids/labels/relationships/temporal coordinates/provenance/scores always survive)
→ `counts_and_handles` (entity arrays truncated to the prefix that fits, with the
object's own `count`/`row_count`/`has_more`/`next_offset`/`truncated` siblings
rewritten to describe the retained prefix so a paginating caller sees no gap and
no duplicate) — carrying a `budget` block that names the rung applied per
section. Every elision/truncation site carries a **fetch handle**: a concrete
`get_node`/`get_edge` call with `include_vectors: true` for an elided entity, a
`get_node_at_time`/`get_edge_at_time` call for an elided history version (parent
id + that version's own coordinates, not the current state), and for a truncated
array a concrete resume call for the rest of the requested page on paginated tools
(`list_nodes`/`traverse`/`find_nodes_at_time`) or an honest "re-request with a
larger budget" disclosure on non-paginated ones — so nothing is lost: an agent
following handles reconstructs the full response. `priority_properties` names
properties to protect; they out-survive unprotected ones at every rung.
`find_similar`/`hybrid_query` never drop or reorder ranked results to meet a
budget (only per-result payloads degrade), and temporal responses never omit
temporal coordinates. A budget too small for even the minimal rung returns a
#3234 `INVALID_ARGUMENT` stating a minimum viable budget that is self-consistent
(re-issuing at the reported `min_viable_tokens` or `min_viable_bytes` succeeds)
— never a silently empty success. Omitting the budget parameters reproduces prior behavior exactly,
and a **misspelled/unknown budget key** (e.g. `max_tokens`) is ignored — the
full response is returned — so use the exact key names. Write/admin tools are out
of scope. See
[docs/guides/mcp-query-tool.md](guides/mcp-query-tool.md#token-budget-aware-responses-issue-3353).

**Temporal extent (Issue #3238)**: `temporal_extent` reports the dataset's
queryable bi-temporal extent — the earliest/latest valid-time and
transaction-time coordinates across recorded history (including
expired/superseded versions and delete tombstones) as RFC3339 strings — so
an LLM can calibrate `AS OF` queries to land inside real data instead of
misreading an out-of-range empty result as "the fact never existed". An
empty database returns explicit `null`s (never epoch 0); `latest` is the
max of interval starts and *closed* ends, so the open-interval sentinel
never leaks. Overall bounds are O(1) reads of a write-time-maintained
aggregate and only ever widen while the server runs (cacheable per
session). Optional `by_label: true` adds per-node-label / per-edge-type
bounds folded from hot-tier history. Overall bounds also span history
migrated to the cold tier across restarts (Issue #3389): the cold store
persists its per-dimension extent bounds and they are merged into the
aggregate at startup (the per-label breakdown remains hot-tier-only). See
[docs/guides/mcp-query-tool.md](guides/mcp-query-tool.md#discovering-the-queryable-temporal-extent-temporal_extent).

**Cursor continuation for large scans (Issue #3360)**: the bounded read tools
(`list_nodes`, `find_nodes_at_time`, `get_outgoing_edges`,
`get_incoming_edges`, `traverse`) and `query` accept an additive `use_cursor: true` on the
first call (returning an opaque `cursor` token) and a `cursor` continuation
token thereafter — passed back **with no other parameters** — for
**snapshot-anchored** paging that is consistent, duplicate-free, and gap-free
under concurrent writes. Every page of one scan is evaluated at the
bi-temporal coordinate captured on the first page (disclosed as
`snapshot_valid_time`/`snapshot_transaction_time`), leveraging the existing
point-in-time read semantics: a row **created** after the first page is never
seen, a row **deleted** after it is still seen, and the union of all pages
equals exactly the unbounded result at that one moment. A requested transaction
time that is still ahead is lowered to the moment of the first page (Issue
#4225). A node-scan page reads
at most `max_schema_as_of_entities` candidates (default 50,000); a page that
reaches the cap ends early and still carries a cursor, and `sampled: true`
means `total_matching` stopped counting there. The node and adjacency tools and
`query` use a **keyset** (ascending id) and start each page after the last row
read, so page cost does not grow with depth; `traverse` pins the snapshot but
walks again from the start by an internal offset (ADR-0084). Note `use_cursor:true` on
`get_outgoing_edges`/`get_incoming_edges`/`traverse` with no `as_of` answers
"as of first-page now" via the bi-temporal-at-now path, and therefore
**excludes future-valid** (`valid_from > now`) edges/nodes that a plain
current-state (non-cursor) call would return — the same tradeoff #3236
documents for point-in-time reads. Tokens are opaque,
printable, bounded base64url strings signed with a per-process secret (so
tampered/wrong-tool tokens are rejected `INVALID_ARGUMENT`, never wrong data;
they do not survive a server restart). Cursors have a documented, configurable
**TTL** (default 5 min, `cursor_ttl_seconds`) and a per-connection **cap** on
concurrently live cursors (default 128; both via
`AletheiaMcpServer::with_cursor_config`); resuming after expiry or exceeding
the cap returns `FAILED_PRECONDITION` with remediation guidance, and expired
cursors pin no storage. The design is **stateless** (all resume state is in
the token) with only a tiny in-process registry for cap enforcement. Cursor
composition with #3353 token budgets is **live** (both features have landed):
within one call the cursor page is produced first, then the token budget shapes
that page, so a budget-limited page ends smaller while the cursor still resumes
the same snapshot-anchored scan. When the budget drops rows, the `cursor` resumes
at the first dropped row (Issue #4164). Offset paging (#3226)
remains unchanged for backward compatibility. `query` pages unsorted results
only: `ORDER BY`, `DISTINCT`, aggregates and vector ranking return a structured
`unsupported_construct` error (no silent fallback);
`list_edges` is not cursorable (it does not enumerate edges — use the
adjacency tools). `parallel: N` on the first call of `list_nodes`,
`find_nodes_at_time` or `query` opens up to `N` cursors on one snapshot that
clients read at the same time; together they return every row once (ADR-0086). See
[docs/guides/mcp-query-tool.md](guides/mcp-query-tool.md#paging-large-results-cursor-continuation).

**Authentication & RBAC (Issue #3350)**: both server surfaces (MCP and
HTTP) require an API key by default and refuse to start with zero
credentials; anonymous access is an explicit opt-in
(`ALETHEIADB_AUTH_MODE=anonymous`) with a prominent warning. Four roles
(admin/writer/reader/metrics) gate every tool/route via a classification
kept in lockstep with [docs/guides/access-control-matrix.md](guides/access-control-matrix.md)
by CI conformance tests. Keys are stored as SHA-256 hashes
(`{data_dir}/auth/keys.json`, 0600), verified constant-time and re-verified
per call (revocation is immediate); auth failures are a uniform
`UNAUTHENTICATED` (never distinguishing missing/unknown/revoked), role
denials are `PERMISSION_DENIED` with `details.required_class` /
`details.principal_role` — both additive to the #3234 enum, both
`retriable: false`. Since the #3234 HTTP error-envelope unification these
denials render identically on **both** surfaces as the nested
`{"error":{"code","message","retriable","details"}}` body (the HTTP surface no
longer emits the legacy flat `{"success":false,…}` shape, and its 403 now carries
`error.details.{required_class,principal_role}` too). Authenticated writes stamp the principal's name into
version provenance (`provenance.principal`, composing with the
caller-supplied `source`) on creates, updates, deletes and retracts, on the
stdio MCP server, the daemon and HTTP `/query`; anonymous writes
record no principal. MCP
sessions authenticate via `ALETHEIADB_MCP_API_KEY`; key lifecycle is served
by the HTTP `/admin/keys*` endpoints. Programmatic
`AletheiaMcpServer::new()` stays anonymous (embedded API); use
`with_auth(db, McpAuthConfig)` to serve. See
[docs/guides/security-quickstart.md](guides/security-quickstart.md).

**Programmatic Usage:**
```rust
use aletheiadb::mcp::AletheiaMcpServer;
use aletheiadb::AletheiaDB;
use rmcp::{ServiceExt, transport::stdio};
use std::sync::Arc;

let db = Arc::new(AletheiaDB::new()?);
let server = AletheiaMcpServer::new(db);
server.serve(stdio()).await?.waiting().await?;
```

### Query Language (AQL)

Cypher-like query language with temporal and vector extensions.

**Grammar Support:**
- Graph patterns: `MATCH (n:Label)-[:REL]->(m)`
- Variable-depth traversal: `-[:KNOWS*1..3]->`
- Vector search: `SIMILAR TO $embedding LIMIT 10`
- Hybrid queries: `RANK BY SIMILARITY TO $embedding TOP 10`
- Bi-temporal: `AS OF '2024-01-15T10:00:00Z'`, `BETWEEN ... AND ...`
- Filtering: `WHERE`, `ORDER BY`, `LIMIT`, `SKIP`

**Example Queries:**
```cypher
-- Basic graph query
MATCH (n:Person {name: "Alice"})-[:KNOWS]->(friend:Person)
RETURN friend

-- Hybrid: temporal + graph + vector
AS OF '2024-06-01T00:00:00Z'
MATCH (user:User {id: $user_id})-[:VIEWED]->(item:Product)
RANK BY SIMILARITY TO $recommendation_embedding TOP 20
WHERE item.price < 100
RETURN item
ORDER BY score DESC
LIMIT 10
```

**See [docs/query-language-design.md](query-language-design.md) for complete grammar and semantics.**

### Cypher Query Language

OpenCypher-compatible query language with temporal and vector extensions.

**Quick Start:**
```rust
// Enable the feature: cypher = [] in Cargo.toml
use aletheiadb::AletheiaDB;

let db = AletheiaDB::new()?;

// Basic graph query
let results = db.execute_cypher("MATCH (n:Person {name: 'Alice'})-[:KNOWS]->(friend) RETURN friend")?;

// With parameters
use std::collections::HashMap;
use aletheiadb::cypher::CypherParameterValue;
let mut params = HashMap::new();
params.insert("name".into(), CypherParameterValue::String("Alice".into()));
let results = db.execute_cypher_with_params("MATCH (n:Person {name: $name}) RETURN n", params)?;
```

**Supported Syntax:**
- Graph patterns: `MATCH (n:Label {prop: value})-[:REL]->(m)`
- Left-outer patterns (Issue #557): `OPTIONAL MATCH (a)-[:KNOWS]->(x)` -- unmatched
  patterns preserve the base row and bind null; the clause's `WHERE` and inline
  properties are scoped inside the optional pattern (they decide matched vs
  unmatched); multiple/leading `OPTIONAL MATCH` clauses supported. The first
  node of a subsequent `OPTIONAL MATCH` must be unlabeled and either unnamed
  (`()`) or name the previous clause's binding (the last node of the prior
  MATCH/OPTIONAL MATCH, or the `WITH`-projected variable) -- re-anchoring on an
  earlier variable is rejected, and comma-separated patterns per optional
  clause are rejected (no variable-binding analysis yet -- all three would
  silently produce wrong rows)
- Single hop: `-[:KNOWS]->` gives one row per matching relationship, as in
  openCypher. Parallel relationships give one row each and a self-loop gives one
  row, whether or not the query names the relationship. The hops of one pattern
  never use the same relationship twice (Issue #4100)
- Variable-depth: `-[:KNOWS*1..3]->` -- binds the far node to every node
  reachable within the range (Issue #548); `*min..max`, `*..max`, `*min..`,
  `*n`, and bare `*` are all honored. **Known v1 limitations**: (1) matching is
  **node-distinct / shortest-path reachability**, a deliberate simplification of
  openCypher trail (path-enumeration) semantics -- each distinct target is bound
  once at its *shortest* hop-distance, so a node whose shortest path is below
  `min` (or an anchor reached only via an in-range cycle) is not re-emitted at a
  longer in-range depth (full trail semantics is a tracked follow-up); (2) the
  open-ended upper bounds (`*` and `*min..`) are capped at depth **10**
  (`DEFAULT_MAX_TRAVERSAL_DEPTH`; a configurable cap is a follow-up).
- Directions: `->` (outgoing), `<-` (incoming), `-` (both)
- Filtering: `WHERE n.age > 18 AND n.name = 'Alice'`
- Results: `RETURN`, `RETURN DISTINCT`, `AS` aliases
- Aggregation (Issue #558): `count(*)`, `count(expr)`, `count(DISTINCT expr)`,
  `sum`/`avg`/`min`/`max`/`collect` (each with optional `DISTINCT`), with
  openCypher **implicit grouping** — non-aggregate `RETURN` items become the
  group key (`RETURN n.dept, count(*)` groups by `n.dept`; a keyless
  `RETURN count(*)` is one global row, `0` over empty input). `ORDER BY` over
  aggregate output sorts by the output column / aggregate alias.
- Ordering: `ORDER BY n.age DESC` — multi-key `ORDER BY a, b` sorts by `a`
  (primary) then `b`; openCypher null placement (nulls **last** for `ASC`,
  **first** for `DESC`)
- Pagination: `SKIP 10 LIMIT 20`
- Query chaining: `WITH b WHERE b.score > 0.5 RETURN b`
- Parameters: `$paramName`

**Aggregation v1 limitations (Issue #558):**
- **Grouping by a whole node/edge is rejected** (`RETURN n, count(*)` returns a
  structured `UnsupportedFeature` error): the single-entity row model cannot
  express node-identity grouping — group by a property (`n.id`) instead.
  `count(n)` (bare variable) is allowed and counts non-null bindings.
  `count(DISTINCT *)` is a parse error (openCypher disallows it).
- **`min`/`max`/`sum`/`avg` over mixed or non-numeric types are lenient**:
  non-numeric values are skipped by `sum`/`avg`, and `min`/`max` treat
  incomparable pairs as equal (retain input order) rather than erroring. An
  all-integer `sum` that overflows `i64` promotes to `Float` (never silently
  wraps).
- **`RETURN DISTINCT <scalar projection>`** (e.g. `RETURN DISTINCT n.dept`)
  deduplicates by entity id, **not** the projected value — a pre-existing
  projection-model limitation (property projection is not yet lowered into the
  row), independent of aggregation.
- **MCP `query`-tool rendering (cross-lane)**: aggregate rows are carried on
  `QueryRow.columns` with a null entity, but the MCP serializer
  (`query_row_to_json`, `src/mcp/server.rs`) ignores `columns` and renders the
  row as `{"entity": null, ...}`. Aggregation is correct at the
  `execute_cypher`/Rust-API level; surfacing it through MCP is a one-branch
  follow-up for the MCP lane owner (serialize `row.columns` via
  `property_value_to_json` and make `query_columns()` dynamic).

**Temporal Extensions:**
- `AS OF TIMESTAMP '2024-01-15T10:00:00Z'`
- `AS OF VALID_TIME '2024-01-15'`
- `AS OF SYSTEM_TIME '2024-01-15'` / `FOR SYSTEM_TIME AS OF '...'`
- Bi-temporal: `AS OF VALID_TIME '...' AS OF SYSTEM_TIME '...'`
- `BETWEEN '2024-01-01' AND '2024-12-31'`

**Vector Extensions:**
- `ORDER BY vector.similarity(n.embedding, $query) DESC LIMIT 10`
- `vector.cosine()`, `vector.euclidean()` distance functions
- Hybrid: graph traversal + vector ranking in one query

**See [docs/plans/2026-03-26-cypher-query-language.md](plans/2026-03-26-cypher-query-language.md) for complete Cypher grammar and implementation details.**

### Graph Sharding

Domain-based horizontal scaling for datasets exceeding single-machine capacity.

**Key Features:**
- Domain-based partitioning (nodes partitioned by label)
- Edge replication for cross-shard traversal
- Two-Phase Commit (2PC) distributed transactions
- Circuit breakers for fault tolerance
- Online migration with dual-write support

**Quick Start:**
```rust
use aletheiadb::storage::sharding::{
    ShardConfig, ShardDefinition, ShardCoordinator,
};

// Define shard topology
let config = ShardConfig::new(vec![
    ShardDefinition::new(0, "shard0:9000", vec!["Person", "User"]),
    ShardDefinition::new(1, "shard1:9000", vec!["Place", "Location"]),
    ShardDefinition::new(2, "shard2:9000", vec!["Event", "Activity"]),
]);

let coordinator = ShardCoordinator::new(config);
let shard = coordinator.router().route_node("Person");
```

**When to Use:**
- Dataset exceeds single-machine RAM (~256GB → ~1.2B nodes)
- Need geographic distribution
- Require isolation between domains

**See [docs/guides/sharding-guide.md](guides/sharding-guide.md) for complete guide.**

### Embedding Generation (Optional)

Optional embedding providers via feature flags (OpenAI, HuggingFace, Ollama, ONNX).

**See [docs/EMBEDDINGS.md](EMBEDDINGS.md) for comprehensive user guide.**

### Derivation Lineage (Issue #3371)

Records **fact-to-fact derivation** at write time — "fact B was computed from
facts A1..An" — the complement to write-time provenance (#3224), which only
records external-source origin. Each reference is **version-pinned**
(`LineageRef { entity, version }`), so lineage refers to exactly the fact
version that was read, immune to later updates of the input.

**Rust API:** `create_node_with_lineage` / `create_edge_with_lineage` /
`update_node_with_lineage` / `update_edge_with_lineage` accept a
`derived_from: &[LineageRef]` (omit/empty == today's behavior); a nonexistent
reference fails the write with a structured error **before any commit**.
`upstream_lineage` ("what was this derived from?") and `downstream_lineage`
("what has been derived from this?" — the retraction **blast radius**) return a
depth-bounded, entry-limited `LineageView` with `has_more` (#3226) and each
entry's current-state `FactStatus` (`Current`/`Superseded`/`Absent`);
`with_as_of(ts)` scopes the closure to lineage recorded by that transaction
time. Lineage records are **immutable** and survive supersession/retraction of
the facts they reference (a retracted input still resolves in the closure,
marked `Absent`). v1 lineage index is **in-memory** (does not survive restart —
keeps the WAL format untouched during #3413; durable rehydration is a
follow-up).

**MCP surface:** the `create_node`/`create_edge`/`update_node`/`update_edge`
tools accept an optional `derived_from` array of version-pinned refs
(`[{entity_kind:"node"|"edge", id, version}]`); `lineage_upstream` /
`lineage_downstream` query the closure (args: `entity_kind`/`id`/`version`
root, `max_depth`, `limit`, `offset`, `as_of_transaction_time`) returning
entries with the version-pinned ref, `depth`, `status`, plus `has_more` /
`next_offset` (#3226). Write params stay `writer`-class; the query tools are
`reader`-class. Errors use the #3234 structured codes (`NOT_FOUND` for a
dangling ref, `INVALID_ARGUMENT` for self/cycle, `FAILED_PRECONDITION` for
already-recorded), all non-retriable. Durable persistence of lineage is a
#3413 follow-up; see also the
[docs/guides/derivation-lineage.md](guides/derivation-lineage.md).

**Confidence tripwire (experimental, `semantic-reasoning`):**
`confidence_tripwire(&TripwireQuery)` joins the changefeed, trust reach
and trust propagation: for a transaction-time window it reports each fact whose
computed confidence crossed a threshold, its value before and after, and the
upstream changes (with lineage hop depth) that moved it. Cursor-resumable and
read-only. See
[docs/guides/trust-propagation.md](guides/trust-propagation.md).

**Premise attestation (experimental, `semantic-reasoning`):**
`attest_premises(&PremiseAttestationQuery)` joins upstream derivation lineage
and the provenance hash chain: for a conclusion and every premise version it
reports whether that exact version is sealed and whether its entity still
verifies, with one verdict (`intact`, `incomplete`, `tampered`) and the chain
head to anchor it. Read-only. See
[docs/guides/provenance-hash-chain.md](guides/provenance-hash-chain.md).

**Retraction preview (experimental, `semantic-reasoning`):**
`preview_retraction(&RetractionPreviewQuery)` joins trust reach and
trust propagation before a write: for the facts you are about to retract it
lists each live conclusion that would lose computed confidence, its value now
and after, its hop depth, and whether it loses all trust or falls below an
optional threshold, largest drop first. Read-only. See
[docs/guides/trust-propagation.md](guides/trust-propagation.md).

**Source re-rating preview (experimental, `semantic-reasoning`):**
`preview_source_rating(&SourceRatingQuery)` answers "what if every claim from
this source had confidence `c`?": the source's facts the trust evaluator
reads, and each live conclusion whose computed confidence would move, its
value now and after, and whether it falls below or rises above an optional
threshold, largest change first. Read-only. See
[docs/guides/trust-propagation.md](guides/trust-propagation.md).

**Verification priority (experimental, `semantic-reasoning`):**
`verification_priority(&VerificationQuery)` answers "which premise should I
re-check first?" for one conclusion: each live leaf its computed confidence
reads, with the conclusion's value if a check confirms that premise and if it
refutes it, ranked by the spread, and whether the answer decides the side of
an optional threshold. Read-only. See
[docs/guides/trust-propagation.md](guides/trust-propagation.md).

**Trust reach (experimental, `semantic-reasoning`):**
`trust_dependents(&TrustReachQuery)` lists every live fact whose computed
confidence reads a given fact, with hop depth and a shortest-path predecessor,
by walking the head-following graph the trust evaluator walks rather than
version-pinned lineage. The tripwire and the retraction preview take their
candidates from it (ADR-0076). Read-only, `AS OF` capable. See
[docs/guides/trust-propagation.md](guides/trust-propagation.md).

**Corroboration audit (experimental, `semantic-reasoning`):**
`corroboration(fact)` and `corroboration_audit(&CorroborationQuery)` join
trust propagation and the evaluator's reads graph: they group a derived fact's
premises by overlapping upstream evidence and recompute its noisy-OR
confidence with each group counted once, so three summaries of one source no
longer read as three independent confirmations. The audit lists every echo,
largest inflation first. Read-only. See
[docs/guides/trust-propagation.md](guides/trust-propagation.md).

**Breaking sets (experimental, `semantic-reasoning`):**
`breaking_sets(&BreakingSetQuery)` answers "how many premises must be wrong
before this conclusion falls below a line, and which ones?": the minimal sets of
premises that, discredited together, put its computed confidence below a
threshold, smallest first. A conclusion that rests on one source three times
over has a set of one; three independent sources need two or more failures. The
search is bounded by set size and by evaluations, and reports the largest size
it searched completely. Read-only. See
[docs/guides/trust-propagation.md](guides/trust-propagation.md).

**Hidden premises (experimental, `semantic-temporal`):**
`hidden_premises(&HiddenPremiseQuery)` joins derivation lineage and
namespaces: for a reader scope it reports each live conclusion the scope can
see whose upstream lineage reaches facts outside the scope, with each hidden
premise's namespace and hop depth. It answers "did a private note get promoted
into the shared knowledge base?" and "can this agent check what it sees?".
Cursor-paged and read-only. See
[docs/guides/derivation-lineage.md](guides/derivation-lineage.md).

**Decision review (experimental, `semantic-temporal`):**
`review_decision(&DecisionReviewQuery)` answers "was I wrong, or did the world
move on?" for a past conclusion. It joins derivation lineage and bi-temporal
reads: each cited premise is judged at the moment the citing version is about,
and is `holds`, `outdated`, `mistaken`, `overlooked`, `withdrawn` or
`unresolved`. See [belief-revision.md](guides/belief-revision.md#decision-review-was-i-wrong-or-did-the-world-move-on).

**Source track record (experimental, `semantic-temporal`):**
`source_track_record(&TrackRecordQuery)` answers "how often has this source been
right?". It joins provenance and version history: each property value a write set
is a claim that `holds`, is `outdated`, `mistaken` or `withdrawn`. Per source it
gives the counts, the mistakes, stated confidence against outcome, and the
confidence the record supports. See
[belief-revision.md](guides/belief-revision.md#source-track-record-how-often-has-this-source-been-right).

**Recheck schedule (experimental, `semantic-temporal`):**
`recheck_schedule(&RecheckQuery)` answers "which facts should I check again, and
when?". It joins knowledge half-life and version history: each fact is dated by
when the probability that it is still true, given when it was last confirmed,
falls to a floor. Writing a value again confirms it and moves its date. See
[knowledge-half-life.md](guides/knowledge-half-life.md#recheck-schedule-which-facts-should-i-check-again-and-when).

**Nowcast (experimental, `semantic-temporal`):**
`nowcast(&NowcastQuery)` answers "how many facts began last week, counting those
nobody has recorded yet?". It learns from valid and transaction time how late this
kind of fact is recorded, corrects a recent count for it, and tells when the window
will have settled. See
[knowledge-half-life.md](guides/knowledge-half-life.md#nowcast-how-much-of-last-week-have-i-not-heard-about-yet).

**Volatility shift (experimental, `semantic-temporal`):**
`volatility_shift(&VolatilityShiftQuery)` answers "is this kind of fact changing
faster than it used to?". It compares facts of equal age before and after a date
in valid time, and says whether the difference is larger than chance. See
[knowledge-half-life.md](guides/knowledge-half-life.md#volatility-shift-is-this-kind-of-fact-changing-faster-than-it-used-to).

**Surprising changes (experimental, `semantic-temporal`):**
`surprising_changes(&SurpriseQuery)` answers "what changed while I was away that I
should not just believe?". It learns from the history up to a moment how long values of
each property last, and lists the changes recorded since then that came much sooner,
with the two writes to look at. See
[knowledge-half-life.md](guides/knowledge-half-life.md#surprising-changes-what-changed-that-i-should-not-just-believe).

**Loose ends (experimental, `semantic-temporal`):**
`loose_ends(&LooseEndsQuery)` answers "this fact changed, so which others should have
changed with it?". It learns which properties of a label or edge type change together,
and lists those left behind when their companion moved. See
[knowledge-half-life.md](guides/knowledge-half-life.md#loose-ends-which-facts-should-have-changed-with-this-one).

**Knock-ons (experimental, `semantic-temporal`):**
`knock_ons(&KnockOnQuery)` answers "this node changed, so which linked ones should have
changed too?": the company moved, and these people still have the old office. It learns
which properties follow each other across an edge type, and lists the nodes that were
linked at the time, still are, and did not follow. See
[knowledge-half-life.md](guides/knowledge-half-life.md#knock-ons-which-linked-records-should-have-changed-too).

**Blank spots (experimental, `semantic-temporal`):**
`blank_spots(&BlankSpotQuery)` answers "what should I know by now, and don't?". It learns
how soon records of a label or edge type usually get each property, and lists those past
that age without it. Records that are still young are neither listed nor counted against.
See [knowledge-half-life.md](guides/knowledge-half-life.md#blank-spots-what-should-i-know-by-now-and-dont).

**Half-life reads in a namespace scope (experimental, `semantic-temporal`):**
`HalfLifeOptions::with_scope(scope)` keeps every half-life read above, and
`knowledge_half_life`, `fact_freshness` and `staleness_inventory`, to the namespaces an
agent may see. Records out of scope are neither listed nor learned from. See
[knowledge-half-life.md](guides/knowledge-half-life.md#whose-history-counts-namespaces).

**Stale premises (experimental, `semantic-temporal`):**
`stale_premises(&StalePremiseQuery)` joins derivation lineage and version
history: it reports each live conclusion with a premise that was `revised`
(a newer non-structural version exists), `retracted` (deleted or retracted),
or `inherited` (the premise is itself a stale conclusion), with when it went
stale, upstream conclusions first. `StalePremiseQuery::as_of(t)` runs the audit
as of a past transaction time, and `stale_premises_since(&StalenessSinceQuery)`
lists what went stale since a checkpoint and what became of the conclusions
that were stale then (`superseded`, `withdrawn`, `refreshed`), with the next
checkpoint. Cursor-paged and read-only. See
[docs/guides/derivation-lineage.md](guides/derivation-lineage.md).

**Drift lineage (experimental, `semantic-temporal`):**
`explain_drift_alarm(alarm_id, LineageQueryOptions)` joins drift alarms and
derivation lineage: it diffs the upstream lineage of a per-entity alarm's two
compared versions and reports each upstream fact that was `revised`, `added`
or `dropped` between them, with hop depth and current status, nearest first.
A label-centroid alarm is `INVALID_ARGUMENT`. Read-only. See
[docs/guides/derivation-lineage.md](guides/derivation-lineage.md).

### Schema Constraints: Property Types & Required Keys (Issue #3378)

**Opt-in** per-label (node) / per-edge-type declarations that a property must be
present and/or hold a declared type; a label with no declaration stays fully
schemaless (zero behavior change, zero write-path overhead). Declared via a
builder mirroring `unique_constraint`:

```rust
use aletheiadb::core::{EntityKind, constraint::DeclaredType};
db.schema_constraint(EntityKind::Node, "Person")
    .require("name")                              // required, any type
    .require_typed("age", DeclaredType::Integer)  // required + typed
    .typed("email", DeclaredType::String)         // optional but typed
    .enable()?;                                    // -> ConformanceReport
```

`DeclaredType` = `String|Integer|Float|Boolean|Temporal|Bytes|Vector{dim:Option<usize>}`
(`Temporal` maps to `Int` micros-since-epoch; `Vector{dim:Some(d)}` requires
exactly dim `d`). Enforced at the existing pre-apply commit hook
(`check_constraints`, alongside #3218 uniqueness) for **both nodes and edges**,
so all write paths (incl. bulk import) are covered atomically — one violating op
aborts the whole transaction, zero partial writes. Updates are **PATCH**: checks
run against the effective post-merge map (a patch nulling a required key fails; a
patch not touching it passes). `enable()` scans **current state** only and
returns a `ConformanceReport` (`conforms`, counts, aggregated `violations` with
sample ids); on a populated non-conforming label it returns
`ConstraintError::NonConformingOnEnable` and declares nothing; `.dry_run()`
returns the report without applying. **Forward-only temporal**: history is never
re-scanned/invalidated (time-travel reads keep working; reads never blocked); a
backdated (`valid_time`) write is validated against the constraint set active at
its transaction time = now (AC7). API: `schema_constraint(kind,label)` builder,
`list_schema_constraints()`, `drop_schema_constraint(kind,label)`. `get_schema`
gains `declared_constraints` per label/type (declared vs merely observed keys).

**Errors (#3234):** `TypeViolation`/`MissingRequiredKey` → `CONSTRAINT_VIOLATION`,
`NonConformingOnEnable` → `FAILED_PRECONDITION` (all `retriable:false`).

**Durability:** a bitcode+CRC sidecar `{data_dir}/schema_constraints.dat` (atomic
temp→fsync→rename, tolerant/quarantining load) — ephemeral `new()` is in-memory
only — and folded into the `.albk` backup payload (round-trips through
restore). #3218 uniqueness constraints are in `.albk` too (format 6).

**v1 scope:** Rust API + a minimal MCP error-classification hunk only. MCP/CLI
declaration tools and AQL/Cypher DDL (#560) are follow-ups.

**See [docs/guides/schema-constraints.md](guides/schema-constraints.md).**

### Changefeed Subscriptions (Issue #3375)

Push counterpart to the #3216 `list_changes` pull feed: `AletheiaDB::subscribe_changes(filter)`
returns a `Subscription` whose bounded buffer fills with matching `ChangeRecord`s as
transactions commit — no polling. `poll()` drains non-blocking; `recv_timeout(dur)` is a
sync `Mutex`+`Condvar` long-poll (no async dep). A `ChangeFilter`
selects by node label / edge type / change type (unset dimension = match-all on that axis;
setting only labels excludes edges and vice-versa; `change_types` is a kind-independent AND).
The broadcast runs in the commit path **after** the write is applied, visible and its flush wait is over (Issue #4183), and
**outside every write-path lock** (the broadcaster's locks are leaves; records are built via a
targeted O(txn-size) `historical.read()` of just that transaction's versions, so they are
byte-identical to `list_changes`). Delivery is **best-effort at-least-once**; the durable
ground truth is `list_changes`. A lagged (bounded-buffer overflow → disconnected, never
back-pressures the writer), reconnecting, or crash-surviving consumer resumes with **zero
loss** by pulling `list_changes` from its last `resume_token` (the encoded `ChangeCursor` of
the last event drained); duplicates on resume dedup by that stable cursor
`(tx_time, kind, entity_id, version_id)`. Caps are configurable via `set_changefeed_config`
(defaults: 128 subscriptions, 1024-event buffer); exceeding the subscription cap fails
`subscribe_changes` with `CapacityExceeded`. Dropping a `Subscription` deregisters it. v1 is
in-memory (no WAL change). See [docs/guides/reacting-to-change.md](guides/reacting-to-change.md).

**MCP `await_changes` long-poll + HTTP SSE stream (changefeed surface):** the
`await_changes` MCP tool (read-class) wraps this primitive as a **stateless**
per-call subscribe→catch-up→block long-poll: it subscribes (capturing the
frontier so nothing is lost between catch-up and blocking), optionally catches
up from a prior `from_token` via `list_changes` (returning immediately if any
change already exists), else blocks up to `timeout_ms` (default 25000, hard cap
60000) for the next matching commit. Response:
`{changes:[…list_changes shape…], count, resume_token, timed_out, has_more}`.
Error mappings (#3234): a lagged subscription → retriable `RESOURCE_EXHAUSTED`
with `details.resume_token` (resume losslessly via `list_changes`); a
subscribe-cap breach → retriable `UNAVAILABLE`; a malformed `from_token` →
`INVALID_ARGUMENT`. It is deliberately **excluded** from the #3368 per-read
timeout, #3353 token-budget, and #3360 cursor wrappers (a long-poll is expected
to block). The HTTP surface adds `POST /changes/await` (the tool projection) and
a **route-only** `GET /changes/stream` Server-Sent Events stream (read-class,
NOT an MCP tool — like `GET /metrics`): one `data:` frame per committed change,
a terminal `event: lagged` frame carrying the resume token on overflow. Filter
via `?node_labels=…&edge_types=…&change_types=…` (comma-separated). On daemon
shutdown (autumn's `ShutdownToken`) both end at once, so they never hold the
graceful drain open: the stream sends a terminal `event: shutdown` frame
(`{"reason":"server_shutting_down"}`), and `/changes/await` (and the MCP
projection) returns a retriable `UNAVAILABLE` with
`details.reason: "server_shutting_down"`. Resume from the last cursor via
`list_changes`. `/changes/await` carries `timeout = "off"`, so autumn's `prod`
request deadline (30s) does not cut the HTTP long-poll short. The `/mcp`
projection keeps the deadline. Its handler caps `timeout_ms` to the time left
minus 250 ms, so the call returns `timed_out: true` and not a 503 (Issue #3916).
### Named Snapshots — Reproducible Reads (Issue #3370)

Pins a human-readable name to a bi-temporal coordinate
`(valid_time, transaction_time)`; reads through the resulting handle resolve
via the deterministic historical (`*_at_time`) path, so the same handle returns
**identical results regardless of later writes**. A snapshot is a **coordinate,
not a held resource**: it pins no storage and adds no lasting write-path
overhead (the registry is off the data write path). Creation takes the
commit-clock lock just long enough to copy one `Timestamp` (nanosecond-scale,
not literally zero); a snapshot created racing an in-flight commit inherits the
engine's standard committed-but-not-yet-applied visibility window (same caveat
as #3225/#3236). **Rust API:** `create_snapshot(name, description)` defaults
**valid-time = wallclock `time::now()`** (the engine's "now" convention, so
facts actually valid at creation are not dropped) and **transaction-time = the
commit frontier under `current_timestamp`** (race-free monotonic, so post-pin
commits are invisible and pre-pin commits visible) / `create_snapshot_at(name,
vt, tt, description)` (explicit/backdated, not extent-checked) /
`snapshot(name) -> Snapshot` / `get_snapshot` / `list_snapshots` (stable order:
created_at, then name) / `delete_snapshot`. The `Snapshot<'_>` handle pins
`get_node`/`get_edge`/`find_nodes`/`find_nodes_by_property`, adjacency
(`get_outgoing_edges`/`get_incoming_edges`), and a pre-pinned `query()` builder
(traversal at the pin). Errors reuse the #3234 codes (dup name → `CONFLICT`,
missing → `NOT_FOUND` with the name). Durably persisted (atomic
temp+rename+fsync, coordinates as the **full HLC** `{wallclock, logical}` so a
same-microsecond supersession pin resolves correctly after restart; sidecar
`version: 2`, a legacy `version: 1` bare-i64 file still loads as logical 0)
**inside** the persistence dir at `{persistence.data_dir}/snapshots.json`
(`{data_dir}/indexes/snapshots.json` under the durable config) when index
persistence is enabled — survives restart; in-memory-only for ephemeral
`AletheiaDB::new()`. A corrupt/unparseable sidecar does **not** brick startup
(unlike the auth key store): it is quarantined aside (`*.corrupt`) and startup
proceeds with an empty registry. Caveats mirror `temporal_extent` (#3238) /
point-in-time reads: cold-tier/truncation eviction can make a pinned version
unreadable, and pinning "now" excludes future-valid facts. MCP exposure and an
`AS OF SNAPSHOT <name>` query DDL are a coordinated follow-up (this wave is
Rust-API-only). See [docs/guides/snapshot-pin.md](guides/snapshot-pin.md).

### Multi-Tenant Isolation (Issue #3365)

Serve many isolated logical databases — **tenants** — from one process. A
`TenantManager` (`src/tenant/`) owns **one fully-separate `AletheiaDB` per
tenant** (instance-per-tenant), so hard data isolation, per-tenant
history/indexes/constraints/schema, ID-collision-without-interference,
independent `.albk` backup/restore, single-tenant-equivalent temporal/WAL/recovery
semantics, and blast-radius containment all fall out **by construction** rather
than from leak-prone per-query filtering. Deliberately unlike agent-scoped
namespaces (#3349), which are a cooperative in-tenant convenience, **not** a
security/resource boundary. **Rust API:** `TenantManager::new_ephemeral()` /
`open(root)` (durable per-tenant dirs under `{root}/tenants/{id}`, registry
sidecar `{root}/tenants.json`, quarantine-on-corrupt); `create_tenant` /
`get_tenant` / `get_tenant_info` / `list_tenants` / `tenant_usage` /
`set_tenant_quota` / `delete_tenant` / `restore_tenant`; a `TenantHandle` binds a
session to one tenant (`db()` for isolated reads/queries; quota-enforced
`create_*`/`delete_*` for writes; `mcp_server()` for a tenant-scoped MCP server so
existing agent tooling works unchanged). **Quotas** (`TenantQuota`, adjustable):
`max_nodes`/`max_edges` enforced **precisely** via an atomic reservation
taken-before-write / released-on-failure (never a partial write, never a
concurrent race past the cap); `max_vector_index_bytes`/`max_storage_bytes`
enforced **best-effort** against O(1) estimators (v1). A quota breach →
`TenantError::QuotaExceeded` → `RESOURCE_EXHAUSTED` (non-retriable, `details:
{tenant, dimension, current, limit}`) on both the MCP and HTTP #3234 envelopes;
lifecycle errors → `INVALID_ARGUMENT`/`NOT_FOUND`/`CONFLICT`. **Usage
accounting** (`TenantUsage`, O(1) counters) is metering-suitable. Tenant ids are
**lowercase-only** (`[a-z0-9._-]`) so a case-insensitive-filesystem directory
collision (`Acme` vs `acme` sharing one WAL) is impossible by construction. The
single-tenant default (`AletheiaDB::new()`/`open()`) is untouched, zero overhead.
**v1 scope:** Rust-API core + MCP tenant-scoping + #3234 error wiring; the string
interner is process-global (a documented cross-tenant capacity/DoS caveat — data
values are never shared, per-tenant interners are a follow-up), and admin *tool*
wiring on the MCP/HTTP/CLI surfaces plus #3350 identity→tenant binding are
coordinated follow-ups that compose directly on this core. See
[docs/guides/multi-tenancy.md](guides/multi-tenancy.md).

### Asynchronous Replication (Issue #3355)

Single-primary, asynchronous, pull-based replication: a replica polls the
primary's feed for durable (already-fsynced) WAL entries and applies them via
the same recovery replay engine crash recovery and PITR use, giving read
scale-out and a warm standby for manual failover with effectively zero
primary write-path overhead. Config via `[replication]`
(`ReplicationConfig`/`ReplicationConfigBuilder` in `src/config.rs`):
`listen_addr`, `primary_addr`, `auth_token` / `auth_token_env`,
`poll_interval_ms`, `batch_max_entries` — setting `listen_addr`/`primary_addr`
without a resolvable token fails `with_unified_config` fast, never falling
back to anonymous replication. Rust entry points:
`AletheiaDB::start_replication(source, opts)` (stream into an existing
database) and `AletheiaDB::bootstrap_replica(source, data_dir, opts)`
(snapshot-bootstrap a fresh replica via the `.albk` format, then stream).
Promotion: `AletheiaDB::promote_to_primary() -> PromotionReport` (Rust) or
`POST /admin/promote` (HTTP, Admin-class — the one write path a replica is
allowed to accept). **Consistency contract**: replicas are strictly
read-only — every other write/admin surface rejects with a structured,
non-retriable `FAILED_PRECONDITION`
(`details: {node_role: "replica", reason: "read_only_replica"}`) — and apply
only whole commit frames, so reads are always a consistent, possibly-stale
(never torn) snapshot at transaction time ≤ the replica's applied LSN. Whole-frame
*submission* is only half of "never torn": the replay engine walks a frame
operation by operation, so a replica also arms a **current-state apply gate**
(Issue #3788) that the applier publishes each batch inside — a point lookup
(`get_node`/`get_edge`, edge endpoint/label accessors, adjacency lookups,
degrees) sees the state before the batch or after it, never mid-apply. The gate
is disarmed on a primary (a predictable branch, no lock) and re-disarmed once
`promote_to_primary()` joins the applier; while armed it is a seqlock (loads
only, no atomic RMW) so replica reader fan-out still scales. Bulk scans and
iterators are deliberately NOT gated (`DashMap` iteration was never a
point-in-time snapshot even on a primary) — use the bi-temporal reads for a true
snapshot.
A failed WAL append leaves LSNs that no write fills. The WAL records these
holes in `{wal_dir}/lsn_holes.json` (`src/storage/wal/lsn_holes.rs`). The
feed skips only recorded holes and declares them in
`FetchOutcome::Entries::skipped` (TCP protocol v2). The replica checks each
skip (Issue #3897, ADR-0067). RPO
under primary loss equals replication lag at failure, surfaced via
`replication_progress()`/`database_stats`. Manual failover only — no
automatic election or fencing (split-brain risk if an old primary is not
isolated before promotion). See
[docs/guides/replication-guide.md](guides/replication-guide.md) and
[docs/guides/promotion-runbook.md](guides/promotion-runbook.md).

### Encryption & Compliance

Encryption-at-rest for on-disk data plus GDPR-oriented compliance tooling.
All encryption is **opt-in behind feature flags** — a default build carries no
encryption code or write-path overhead.

- **Encryption-at-rest** (`encryption` feature, ADR-0028): transparent
  authenticated encryption of persisted data (WAL, index persistence, cold
  storage). See `src/encryption/` (`manager`, `cipher`, `key_provider`,
  `rotation`).
- **KMS / Vault key providers** (`encryption-aws-kms`, `encryption-vault`
  features): envelope encryption with an external key-management service —
  AWS KMS (`src/encryption/kms_provider.rs`) or HashiCorp Vault
  (`src/encryption/vault_provider.rs`).
- **Crypto profile and post-quantum TLS** (ADR-0073): `crypto_profile =
  "default" | "cnsa2"` (`src/crypto_profile.rs`) names the algorithms the
  database may use and is checked at open, `enable_encryption` and key
  rotation. The `pq-tls` feature (`src/crypto_profile/tls.rs`) puts the
  Vault client, the MCP daemon relay, sharding RPC and replication
  (`[replication.tls]`) on rustls with ML-KEM key exchange.
  Audit exports and erasure attestations are signed with
  `ed25519+ml-dsa-87` (`default`) or `ml-dsa-87` (`cnsa2`)
  (`src/audit/signing.rs`). Under `cnsa2`, audit exports and new provenance
  chains hash with SHA-384, and a new encrypted database derives its keys
  with HKDF-SHA384 (`src/db/key_derivation_state.rs`).
- **Key rotation** (`src/encryption/rotation.rs`): rotate the data-encryption
  key without re-encrypting the whole dataset.
- **Hot-live enable** (`src/db/encryption_enable.rs`,
  `AletheiaDB::enable_encryption`): turn encryption on for an already-running
  database with no reopen required (paired disable engine in
  `src/db/encryption_disable.rs`).
- **GDPR crypto-shred** (`src/db/crypto_shred/`): designate an erasure subject
  over whole entities or specific property keys, then irreversibly destroy the
  per-subject key material so the sealed payload becomes permanently
  undecryptable, emitting a signed erasure attestation. Exposed as the
  Admin-class MCP tools `designate_subject` / `erase_subject`.

**Start here: [docs/guides/encryption.md](guides/encryption.md)** — the end-to-end encryption narrative that ties these pieces together. **See also [docs/ENCRYPTION.md](ENCRYPTION.md), [docs/adr/0028-encryption-at-rest.md](adr/0028-encryption-at-rest.md), and [docs/guides/crypto-shred.md](guides/crypto-shred.md).**

### Feature Flags: Stable vs Experimental

Semantic features are split between a stable cohort and four experimental
("Nova") cohorts. Pick a category flag rather than the umbrella when you only
need one slice.

| Flag | Status | Cohort |
|------|--------|--------|
| `semantic-search` | **Stable** | Retrieval, matching, clustering, traversal, entity resolution (Fishing, Gestalt, Cartographer, Highlander, Janus, Chameleon, Semantic Navigator, Concept Algebra, Serendipity, Voyager, Spectre, Telepathy, Tapestry, Horizon) |
| `semantic-reasoning` | Experimental | Prediction & synthesis (Prophet, Dreamer, Omen, Oracle, Hindsight, Muse, Luna, Metaphor, Synergy, Chimera, Alchemy, Trust Propagation, Confidence Tripwire) |
| `semantic-temporal` | Experimental | Bi-temporal + semantic (Sherlock, Chronos, Echo, Kairos, Temporal Narrative, Temporal Diff, Aura, Mnemosyne, Ariadne, Drift Alarms, Drift Lineage) |
| `semantic-diagnostics` | Experimental | Anomaly & validation (Dissonance, Sentinel, Fossil, Tremor, Polygraph, Wormhole, Ripple, Entanglement, Thermos) |
| `semantic-characterization` | Experimental | Concept characterization + export (Archetype, Prism, Gravity, Sybil, Synapse, Kaleidoscope, Papyrus, GraphContext) |
| `nova` | Umbrella | Enables every `semantic-*` cohort still in R&D (does **not** include `semantic-search`) |

Verify each flag still compiles standalone with `just check-features`.

**See [docs/adr/0050-experimental-feature-categorization.md](adr/0050-experimental-feature-categorization.md) for the categorization rationale and graduation pattern.**

## Configuration

AletheiaDB uses a unified configuration system for WAL, historical storage, vector indexes, and persistence.

**Quick Start:**
```rust
use aletheiadb::{AletheiaDB, config::AletheiaDBConfig};

// Default configuration
let db = AletheiaDB::new()?;

// Load from TOML file
let config = AletheiaDBConfig::from_toml_file("config/production.toml")?;
let db = AletheiaDB::with_unified_config(config)?;

// Programmatic configuration
let config = AletheiaDBConfig::builder()
    .wal(WalConfigBuilder::new()
        .num_stripes(32).unwrap()
        .durability_mode(DurabilityMode::group_commit_default())
        .build())
    .build();
```

**See [docs/CONFIGURATION.md](CONFIGURATION.md) for all configuration options and presets.**

## Persistence Quickstart

AletheiaDB provides **two persistence systems** (cold storage requires manual setup):

| System | Purpose | Setup |
|--------|---------|-------|
| **WAL** | Transaction durability | ✅ Via `open()` |
| **Index Persistence** | Fast restarts (6-30x) | ✅ Via `open()` |
| **Cold Storage** | Unlimited history | ⚙️ Manual (see guide) |

### Quick Setup (WAL + Index Persistence)

The one-line entry point for a durable database is `AletheiaDB::open(path)`:

```rust
use aletheiadb::AletheiaDB;

let db_path = std::env::current_dir()?.join(".my-app-data");

// ✅ Creates directories automatically! Idempotent across restarts.
let db = AletheiaDB::open(&db_path)?;
```

`open(path)` is the durable counterpart to `AletheiaDB::new()` (which is
ephemeral/tempdir-backed). It is exactly
`with_unified_config(durable_config_for_data_dir(path))` under the hood —
WAL + index persistence with `load_on_startup`, group-commit durability —
so power users who need to tune those settings can still call
`with_unified_config` directly with a custom config:

```rust
use aletheiadb::{AletheiaDB, AletheiaDBConfig};
use aletheiadb::config::WalConfigBuilder;
use aletheiadb::storage::index_persistence::PersistenceConfig;
use aletheiadb::storage::wal::DurabilityMode;

let db_path = std::env::current_dir()?.join(".my-app-data");

let config = AletheiaDBConfig::builder()
    // 1. WAL for crash recovery
    .wal(WalConfigBuilder::new()
        .wal_dir(db_path.join("wal"))
        .durability_mode(DurabilityMode::GroupCommit {
            max_delay_ms: 1,
            max_batch_size: 200,
        })
        .build())
    // 2. Index persistence for fast restarts
    .persistence(PersistenceConfig {
        enabled: true,
        data_dir: db_path.join("indexes"),
        load_on_startup: true,
        ..Default::default()
    })
    .build();

// ✅ Creates directories automatically!
let db = AletheiaDB::with_unified_config(config)?;
```

**File Structure:**
```
.my-app-data/
├── wal/                # WAL (transaction durability)
└── indexes/            # Index persistence (fast restarts)
```

### Adding Cold Storage (Optional)

For unlimited bi-temporal history, set up cold storage manually:

```rust
use aletheiadb::storage::tiered::{TieredStorage, TieredStorageConfig};
use aletheiadb::storage::redb_cold_storage::{RedbColdStorage, RedbConfig};
use std::sync::Arc;

// After creating database, set up cold storage
let cold = Arc::new(RedbColdStorage::new(
    &db_path.join("cold.redb"),
    RedbConfig::new()
)?);

let tiered = Arc::new(TieredStorage::new(
    TieredStorageConfig::default(),
    cold
));

// Manually set on historical storage (requires db internals access)
// See docs/guides/tiered-storage-guide.md for complete setup
```

**See:**
- **[docs/guides/tiered-storage-guide.md](guides/tiered-storage-guide.md)** - Cold storage setup
- **[examples/file_based_persistence.rs](../examples/file_based_persistence.rs)** - Working example

## LLM Integration

AletheiaDB is designed for LLM integration with temporal query patterns.

**Temporal query patterns (real API — illustrative snippets):**

```rust
// "What did we know about X at time T?"
// Point-in-time reconstruction of a single entity (bi-temporal coordinate).
let node = db.get_node_at_time(node_id, valid_time, transaction_time)?;

// "Who was a Person named Alice, as of T?" — resolve entry points without a NodeId.
let matches = db.find_nodes_at_time("Person", valid_time, transaction_time)?;

// "How has Y changed?" — full version history of an entity.
let history = db.get_node_history(node_id)?;

// Bi-temporal graph traversal via the query builder
// (as_of/between live on QueryBuilder and take two `Timestamp` args).
let results = db.query()
    .as_of(valid_time, transaction_time)
    .start(alice_id)
    .traverse("KNOWS")
    .execute(&db)?;

// Or express the same temporally-scoped question declaratively:
let rows = db.execute_cypher(
    "MATCH (n:Person {name: 'Alice'})-[:KNOWS]->(f) AS OF SYSTEM_TIME '2024-01-15T10:00:00Z' RETURN f",
)?;
```

The snippets above are illustrative; see the linked guides and `src/db/` for
exact signatures (`get_node_at_time`, `find_nodes_at_time`, `get_node_history`,
`QueryBuilder::as_of` / `between`, `execute_cypher`).

**Integration Methods:**
1. Direct Rust API (for embedded use)
2. MCP Server (for Claude integration)
3. REST/GraphQL API (for general LLM tool use)

**See [docs/ARCHITECTURE.md](ARCHITECTURE.md) for complete LLM integration patterns.**

## Future Considerations

### Vector Search (SUPERRAG) - Remaining Phases

**Status**: Phases 1-4 complete (storage, indexing, temporal, hybrid queries); Phase 5 partially landed — vector index persistence has shipped (`src/storage/index_persistence/vector.rs`; HNSW meta/mappings persistence — see [docs/guides/index-persistence-guide.md](guides/index-persistence-guide.md)).

**Phase 5 remaining:**
- Streaming temporal queries
- Incremental index updates
- Advanced optimization techniques

**See [docs/VECTOR_SEARCH_DESIGN.md](VECTOR_SEARCH_DESIGN.md) for complete roadmap.**

### Scalability

- ✅ Sharding for horizontal scale (implemented)
- ✅ Distributed transaction coordination with 2PC (implemented)
- ✅ Asynchronous replication for read scale-out and manual failover
  (implemented, Issue #3355 — see the Asynchronous Replication section above)
- Automatic leader election / fencing (not planned; failover is manual)

### Query Language

- ✅ Cypher-like temporal extensions (implemented)
- ✅ SQL:2011 temporal syntax (implemented, behind the `sql` feature; see [SQL Queries](guides/sql-queries.md))
- ✅ Time-aware pattern matching (implemented)

### Advanced Features

- Temporal graph algorithms (shortest path over time)
- Streaming temporal queries
- Incremental materialized views
- LLM-assisted query generation

## References

- [AeonG: Efficient Temporal Graph Database](https://arxiv.org/abs/2304.12212)
- [XTDB Bi-temporality](https://v1-docs.xtdb.com/concepts/bitemporality/)
- [Temporal Database Concepts](https://en.wikipedia.org/wiki/Temporal_database)
- [Rust Performance Book](https://nnethercote.github.io/perf-book/)
