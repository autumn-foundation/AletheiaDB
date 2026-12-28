# Migrating from AletheiaDB 0.2.x to 0.3.0

This guide is for users upgrading a working **0.2.0** deployment to **0.3.0**.
It covers the embedded Rust API, the HTTP and MCP servers, replication, and the
Python SDK. Most of 0.3.0 is fixes and performance work. The changes that can
affect you are listed below. The full list is in the
[0.3.0 section of the changelog](../../CHANGELOG.md#030---2026-12-01).

---

## Before you upgrade (data safety)

**A 0.2.0 data directory opens in place.** 0.3.0 does not change the WAL
segment version, the index-persistence manifest, or the cold-storage format.
0.3.0 does not refuse a 0.2.0 WAL tail, so you do not need to drain the WAL
first.

A test opens a directory that the published 0.2.0 wrote, with and without
encryption, and with writes that are only in the WAL
(`tests/integration/release_compat.rs`). Copy the data directory before the
first 0.3.0 open all the same.

**If you use the provenance hash chain, close 0.2.0 cleanly before the
upgrade.** When 0.3.0 or later replays an update from a 0.2.0 WAL, `aletheia
verify` can report tampering that did not happen. After a clean close nothing is
replayed, and the chain verifies.

**Do not downgrade after 0.3.0 has written to a data directory.**

- 0.3.0 can write a new WAL record, `AbortTx` (op tag 14), when a commit fails
  after its WAL append. A 0.2.0 binary reads that record as a torn tail and
  replays the aborted transaction.
- 0.3.0 writes structural versions (ids with bit 62 set, see below). A 0.2.0
  binary does not know what they are.
- A 0.3.0 `.albk` backup is format **v8**. A 0.2.0 binary cannot read it.
  0.3.0 still reads v1–v7 backups.

To go back to 0.2.0, restore a backup that 0.2.0 wrote.

### Replication: upgrade replicas first

The replication TCP protocol is now version 2 (Issue #3897). A failed WAL
append leaves LSNs that no write fills. A 0.3.0 primary records these holes
and sends them to the replica, which skips them.

1. Upgrade every replica to 0.3.0.
2. Then upgrade the primary.

A 0.2.0 replica still works against a 0.3.0 primary. It gets only the entries
before the first hole and stops there, as it did on 0.2.0.

---

## Upgrade checklist

1. Copy the data directory (and your latest `.albk` backup).
2. Bump the dependency: `aletheiadb = "0.3"`.
3. Fix compile errors (see [Rust API changes](#rust-api-changes)). Most code
   needs none.
4. Check the [behavior changes](#behavior-changes) that apply to you, in
   particular valid-time reads and the new default caps.
5. Replication: upgrade the replicas, then the primary.
6. HTTP clients: read `error.code` from framework errors (404, 405, 413, 429,
   503), see [HTTP and MCP servers](#http-and-mcp-servers).
7. Python: `pip install --upgrade aletheiadatabase` (now 0.3.0).

---

## Rust API changes

These only matter if your code uses the item named.

| Change | What to do |
|---|---|
| `StorageError` is `#[non_exhaustive]` and has `WalBackpressureTimeout` (Issue #3800) | Add a `_` arm to an exhaustive `match`. Code that matched the old `"WAL buffer full"` `WalError` text must match the new variant. |
| `ConcurrentWalSystemConfig`, `ConcurrentWalConfig`, `GroupCommitConfig` gained `max_append_block_ms` / `acquire_timeout_ms`; `FlushCoordinatorConfig` gained `writer_acquire_timeout_ms` | Add `..Default::default()` to struct literals, or use the builders. |
| `ConcurrentWal::shutdown_graceful` returns `ShutdownOutcome` (Issue #3801) | Ignore it, or check for `TimedOut`. |
| `TransactionSnapshot::active_transactions` is `Option<Arc<HashSet<TxId>>>` | `None` means no write transaction was in flight. |
| `FetchOutcome::Entries` has `skipped: Vec<LsnRange>` (Issue #3897) | Set `skipped: Vec::new()` when you build it; add `..` when you destructure it. |
| `RateLimitConfig::default()` is disabled (`http-server`) | Use `RateLimitConfig::new(..)` to turn rate limiting on. |
| `autumn_web::test::TestApp::from_router` takes the router's `AppState` (`http-server` tests) | Use `aletheiadb::http::build_test_client` / `build_test_client_with_auth`. |
| `aletheia-server`: `tower-governor` limiter removed; `SecurableApp::with_body_limit` is `with_framework_config(&SecurityConfig)` | See the changelog. A zero rate or burst is now refused at startup. |

### Dependency versions on the public surface

Match these versions if your code uses the crate together with AletheiaDB
types:

| Feature | Dependency | 0.2.0 | 0.3.0 |
|---|---|---|---|
| `mcp-server` | rmcp | 1.7 | 3.12 |
| `otel` | opentelemetry, opentelemetry_sdk, opentelemetry-otlp | 0.30 | 0.33 |
| `otel` | tracing-opentelemetry | 0.31 | 0.34 |
| `sql` | sqlparser | 0.40 | 0.63 |
| `http-server` | autumn-web | 0.4 | 0.11 |

`sql`: a PostgreSQL `ORDER BY ... USING <op>` is now refused with a structured
`UnsupportedFeature` error.

### MSRV

The root crate still needs Rust **1.92**. The `http-server` feature and the
`aletheia-server` daemon crate need Rust **1.97** (autumn-web 0.11).

---

## Behavior changes

### Valid-time updates (ADR-0061)

An update with `valid_from = t` used to hide the valid-time range before `t`
from the version it replaced. After `create(valid_from = t1)` and
`update(valid_from = t2)`, an as-of read at a valid time between `t1` and `t2`
returned `NodeNotFound`.

In 0.3.0 the update also writes a **structural** version that keeps the old
content over `[t1, t2)`. The original version is not rewritten, so an earlier
transaction-time snapshot sees what it saw before.

What you see:

- As-of reads between two versions return the earlier version.
- Cypher `BETWEEN` returns every state an entity is believed to have in the
  range. An update A → B in the range gives `["A", "B"]`, not `["B"]`.
- `stats()`, `historical_stats()` and `get_node_versions()` count structural
  versions. An update stores 2 versions, a backfill 3. Tests that assert raw
  version counts need new numbers.
- `get_node_history`, `get_*_at_version` and `list_changes` skip structural
  versions. They list only writes.
- `get_node_valid_time_slices` / `get_edge_valid_time_slices` return the
  current valid-time partition.
- `VersionId` bit 62 is reserved (`VersionId::is_structural`).

0.3.0 does not rewrite history that 0.2.0 wrote. Updates committed before the
upgrade have no structural version, so an as-of read into the old gap still
returns not-found.

### New default caps

| Setting | 0.2.0 | 0.3.0 |
|---|---|---|
| `max_versions_per_entity` (historical) | 1,000 | 1,000,000 |
| Temporal index cap | 1,000,000 | 4 × the historical cap |
| `TemporalVectorConfig::max_snapshots` | 100 | 10,000 |
| Temporal vector `RetentionPolicy` default | `KeepN(100)` | `KeepAll` |

About one temporal vector snapshot in 10 is a full index copy. For a large
vector index that needs only short history, set `max_snapshots` lower.
After 0.3.0, a snapshot is a change record and old snapshots go to disk, so
`max_snapshots` does not set the memory (ADR-0072).

### Temporal vector indexes

- `enable_temporal_vector_index` builds its snapshots from history, so it now
  covers data written before the call. On a large history this takes time.
- With index persistence, the config is saved to
  `{data_dir}/indexes/temporal_vector_indexes.dat` and the index is rebuilt on
  reopen. Code that enabled the index again after every open can keep doing
  so: a second call with the same config does nothing (it was an error).
- Backups record the vector and temporal vector index configs, and every
  restore path enables them again.

### WAL: bounded waits and new failures

0.2.0 could block a writer forever. 0.3.0 returns an error instead:

- A WAL append that cannot get ring room for `max_append_block_ms` (default
  30 s) returns `StorageError::WalBackpressureTimeout`. It is retriable when
  the flusher is healthy (MCP/HTTP `UNAVAILABLE`, 503, `Retry-After`).
- A batch that can never fit in one stripe ring fails at once with
  `CapacityExceeded`.
- Group-commit state and the WAL segment writer lock are bounded by
  `acquire_timeout_ms` (default 120 s). This is deadlock detection.
- `ConcurrentWalSystem::is_healthy()` (and `database_stats.wal.healthy`) is
  `false` when the flusher heartbeat is stale.

Set `max_append_block_ms = 0` or `acquire_timeout_ms = 0` to get the old
unbounded waits.

If a commit fails **after** its WAL append, 0.3.0 writes an `AbortTx` record
and recovery drops that transaction. If `apply_changes` fails, the live state
can hold part of the batch. The database then refuses commits,
`persist_indexes`, `backup`, and encryption enable/disable with
`FailedPrecondition` until you reopen it.

A node vector with the wrong dimension, NaN, or infinity is now refused before
the WAL append.

### Other

- `enable_vector_index` refuses a property name that is not one path part of
  1–255 bytes (no `/`, no `..`, no NUL).
- Multi-variable Cypher `MATCH` checks every `$param` before matching. An
  unbound parameter is always an `invalid_params` error.
- `AletheiaDB::open()` compacts the adjacency indexes once after WAL replay,
  so it can take a little longer and reads are on the fast path when it
  returns.

---

## HTTP and MCP servers

- **Framework errors use the #3234 envelope** (Issue #3915). A 404, 405, 413,
  400/415/422 body rejection, bad `Host`, 429, or 503 that the framework
  answers now has the body `{"error":{"code","message","retriable"}}`. Status
  codes are unchanged. Clients that parsed `application/problem+json`
  (`type`, `title`, `detail`) must read `error.code` / `error.message`. The
  TypeScript SDK 0.2.x already parses this envelope.
- **Rate limiting is opt-in.** Set `ALETHEIADB_RATE_LIMIT_RPS` (and
  `ALETHEIADB_RATE_LIMIT_BURST`), or use `RateLimitConfig::new`. Over the
  limit gives `429 RESOURCE_EXHAUSTED`, `retriable: true`.
- **The daemon refuses a wildcard CORS origin**, including the one autumn's
  `dev` profile sets. List origins in `AUTUMN_CORS__ALLOWED_ORIGINS`.
- **Progressive MCP catalog.** The daemon's `/mcp` lists 13 core tools plus
  `search_tools` and `call_tool`. Call other tools through `call_tool`, or set
  `ALETHEIADB_MCP_CATALOG=full` to list them all. The embedded stdio server
  is unchanged.
- `/actuator/prometheus` is no longer served without authentication.
- HTTP `/query` errors keep their #3234 code. For example, a vector query with
  no vector index is now `412 FAILED_PRECONDITION`, not `500 INTERNAL`.

---

## Python SDK

The PyPI package is still `aletheiadatabase` and the import name is still
`aletheiadb`. It is now version 0.3.0, the same as the crate. Errors now have
`e.code` (a #3234 code such as `"NOT_FOUND"`) and `e.retriable`. Existing
`except` clauses keep working.

---

## Getting help

- [CHANGELOG.md](../../CHANGELOG.md) — the full 0.3.0 entry
- [ADR-0061](../adr/0061-append-only-valid-time-supersession.md) — valid-time
  supersession
- [docs/WAL.md](../WAL.md) — WAL stall diagnosis and retry guidance
- [Replication guide](replication-guide.md) and
  [promotion runbook](promotion-runbook.md)
- [Migrating from 0.1.x to 0.2.0](migration-0.1-to-0.2.md)
