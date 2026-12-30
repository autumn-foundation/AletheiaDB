# AletheiaDB Configuration Guide

This document describes the unified configuration system for AletheiaDB, including WAL, historical storage, vector indexes, and index persistence.

## Table of Contents

- [Overview](#overview)
- [Programmatic Configuration](#programmatic-configuration)
- [TOML Configuration Files](#toml-configuration-files)
- [Configuration Parameters](#configuration-parameters)
- [Configuration Presets](#configuration-presets)
- [Feature Flags](#feature-flags)

## Overview

AletheiaDB provides a unified configuration system via `AletheiaDBConfig` that consolidates all settings:

- **WAL Configuration**: Write-ahead log durability, concurrency, performance
- **Historical Storage**: Version limits, reconstruction depth, caching
- **Vector Indexes**: k-NN query limits, HNSW parameters
- **Index Persistence**: Disk persistence, compression, loading strategies

## Programmatic Configuration

### Basic Example

```rust
use aletheiadb::{AletheiaDB, config::AletheiaDBConfig};

// Use default configuration
let db = AletheiaDB::new()?;

// Or load from builder
let config = AletheiaDBConfig::builder().build();
let db = AletheiaDB::with_unified_config(config)?;
```

### Complete Example

```rust
use aletheiadb::{AletheiaDB, config::{AletheiaDBConfig, WalConfigBuilder, HistoricalConfigBuilder}};
use aletheiadb::storage::wal::DurabilityMode;
use aletheiadb::storage::index_persistence::PersistenceConfig;

let config = AletheiaDBConfig::builder()
    .wal(WalConfigBuilder::new()
        .num_stripes(32).unwrap()               // 32 concurrent append stripes
        .stripe_capacity(2048).unwrap()          // 2048 entries per stripe
        .write_buffer_size(128 * 1024).unwrap() // 128KB write buffer
        .segment_size(128 * 1024 * 1024).unwrap() // 128MB segments
        .durability_mode(DurabilityMode::group_commit_default())
        .build())
    .historical(HistoricalConfigBuilder::new()
        .max_versions_per_entity(5000).unwrap()
        .max_reconstruction_depth(200).unwrap()
        .reconstruction_cache_size(20000).unwrap()
        .build())
    .persistence(PersistenceConfig {
        enabled: true,
        data_dir: "data/my-database".into(),
        load_on_startup: true,
        ..Default::default()
    })
    .build();

let db = AletheiaDB::with_unified_config(config)?;
```

## TOML Configuration Files

Configuration can be loaded from TOML files (requires default `config-toml` feature).

### Production Configuration Example

```toml
# config/production.toml

[wal]
num_stripes = 64
stripe_capacity = 4096
write_buffer_size = 262144    # 256KB
segment_size = 268435456      # 256MB
flush_interval_ms = 10
wal_dir = "data/wal"
segments_to_retain = 20

[historical]
max_versions_per_entity = 10000
max_reconstruction_depth = 200
reconstruction_cache_size = 100000

[vector]
max_k = 10000
max_layer = 16

[persistence]
enabled = true
data_dir = "data/production"
load_on_startup = true
use_mmap = true
persist_on_shutdown = true
```

```rust
use aletheiadb::{AletheiaDB, config::AletheiaDBConfig};

let config = AletheiaDBConfig::from_toml_file("config/production.toml")?;
let db = AletheiaDB::with_unified_config(config)?;
```

### Durability Mode Configuration

#### Synchronous Mode (Maximum Durability)

```toml
[wal]
[wal.durability_mode]
Synchronous = {}
```

**Characteristics:**
- Latency: ~1-5ms per write
- Throughput: ~600 writes/sec
- ACID: ✅ Full
- Use case: Financial transactions, critical data

#### Group Commit Mode (High Throughput ACID)

```toml
[wal]
[wal.durability_mode.GroupCommit]
max_delay_ms = 1
max_batch_size = 200
```

**Characteristics:**
- Latency: up to `max_delay_ms`, plus the fsync
- Throughput: up to ~40K commits/sec (64 writers, 4 vCPUs)
- Default: this mode with the values above. A longer `max_delay_ms` gives fewer
  fsyncs and slower commits. See [WAL.md](WAL.md#choosing-max_delay_ms).
- ACID: ✅ Full
- Use case: Production workloads, high write rates

#### Async Mode (Highest Throughput)

```toml
[wal]
[wal.durability_mode.Async]
flush_interval_ms = 100
```

**Characteristics:**
- Latency: <100ns per write
- Throughput: ~500K+ writes/sec
- ACID: ❌ Eventual durability
- Use case: Analytics, non-critical data, batch imports

#### Async Batched Mode (Hybrid)

```toml
[wal]
[wal.durability_mode.AsyncBatched]
max_delay_ms = 50
max_batch_size = 1000
```

**Characteristics:**
- Latency: ~1-50ms per write
- Throughput: ~200K+ writes/sec
- ACID: ❌ Eventual durability (better than pure async)
- Use case: High-throughput with better durability than async

## Configuration Parameters

### WAL Configuration

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `num_stripes` | u32 | 16 | Number of concurrent append stripes (must be power of 2) |
| `stripe_capacity` | usize | 1024 | Ring buffer size per stripe. It does not limit the size of a transaction (Issue #4106) |
| `write_buffer_size` | usize | 64KB | I/O buffer size in bytes |
| `segment_size` | u64 | 64MB | WAL segment file size (min: 1MB) |
| `wal_dir` | PathBuf | "data/wal" | Directory for WAL segments |
| `segments_to_retain` | usize | 2 | The fewest old segments to keep (10 up to 0.6). Raise it for replicas and for a job that archives the log. The log keeps more until an index save holds their data, and all of them without index persistence ([WAL.md](WAL.md#which-segments-are-deleted)) |
| `flush_interval_ms` | u64 | 100 | Flush interval for async modes (ms) |
| `durability_mode` | DurabilityMode | Synchronous | Durability mode (see above) |
| `max_append_block_ms` | u64 | 30_000 | Bound on how long one append call blocks on a full ring buffer before failing with `StorageError::WalBackpressureTimeout` (Issue #3800); `0` = unbounded (legacy). Stall detection, not a latency SLA (Issue #3798) |
| `acquire_timeout_ms` | u64 | 120_000 | Bound on acquiring the group-commit coordinator's state mutex (`GroupCommit`/`AsyncBatched`, Issue #3798) and, in all modes, on a foreground wait for the WAL segment writer lock (Issue #3804); `0` = unbounded (legacy). Deadlock detection, not an SLA |

Both `max_append_block_ms` and `acquire_timeout_ms` are settable in TOML under
`[wal]` and via `WalConfigBuilder::max_append_block_ms` /
`WalConfigBuilder::acquire_timeout_ms`:

```toml
[wal]
max_append_block_ms = 30000    # 0 = unbounded (legacy)
acquire_timeout_ms = 120000    # 0 = unbounded (legacy)
```

See [WAL.md](WAL.md#stall-diagnosability-issue-3798) for what each bound
detects and how the failures read.

**Validation:**
- `num_stripes` must be > 0 and a power of 2
- `stripe_capacity` must be > 0
- `write_buffer_size` must be ≥ 1KB
- `segment_size` must be ≥ 1MB

### Historical Storage Configuration

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `max_versions_per_entity` | usize | 1000000 | Maximum logical versions (writes) per entity. A write past the cap fails with `CapacityExceeded`; no old version is removed. The temporal index cap is 4× this value. |
| `max_reconstruction_depth` | usize | 100 | Maximum anchor chain depth (max: 1000) |
| `reconstruction_cache_size` | usize | 10000 | LFU cache size for reconstructed versions |
| `max_schema_as_of_entities` | usize | 50000 | Per-kind (nodes/edges) cap on entities `AletheiaDB::schema_as_of` reconstructs in one call; truncation is disclosed via `GraphSchema::sampled` |

**Validation:**
- `max_versions_per_entity` must be > 0
- `max_reconstruction_depth` must be > 0 and ≤ 1000
- `reconstruction_cache_size` must be > 0

### Vector Index Configuration

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `max_k` | usize | 10000 | Maximum k for k-NN queries (DoS protection) |
| `max_layer` | usize | 16 | Maximum HNSW layers |
| `temporal_tiers.recent_window` | usize | 64 | Newest temporal vector snapshots kept in memory. Older ones go to a spill file |
| `temporal_tiers.cache_capacity` | usize | 4 | Loaded snapshots (states or HNSWs) that the as-of search cache keeps |
| `temporal_tiers.exact_search_limit` | usize | 4096 | An as-of search scans a snapshot of this many vectors or fewer, and builds no HNSW. A larger snapshot gets an HNSW after 64 scans of its group. `0` builds one at the first search |
| `temporal_tiers.spill_dir` | PathBuf | none | Spill directory. None: `{persistence.data_dir}/temporal_vector_spill`, or a temporary directory without persistence. A relative path starts at the working directory |

The `[vector.temporal_tiers]` table needs the `config-toml` feature (on by
default). With encryption at rest, all snapshots stay in memory: the spill
file holds plain vectors. See
[ADR-0072](adr/0072-temporal-vector-snapshot-tiers.md).

### Index Persistence Configuration

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `enabled` | bool | false | Enable index persistence |
| `data_dir` | PathBuf | "data" | Directory for index files (cwd-relative placeholder; always set explicitly when enabling) |
| `load_on_startup` | bool | true | Load indexes on startup (only applies when enabled) |
| `use_mmap` | bool | true | Use memory-mapped loading |
| `persist_on_shutdown` | bool | true | Persist every index one last time when the database closes, if something changed since the last save. Turn it off for a handle that only reads, such as one over a throwaway copy: the next open replays from the WAL whatever the index files lack |
| `incremental_saves` | bool | false | A save writes only the nodes, edges and versions that changed, to a new sorted file, and the background worker merges these files ([ADR-0091](adr/0091-saves-write-what-changed.md)). The next open after a change of this setting converts the files, both ways. Do not open the directory with an older version of AletheiaDB while it is on: 0.6.0 warns, and shows only what the log still has |
| `max_interned_strings` | usize | 4294967295 | Max unique interned strings. The default is the size of the ID space, so it is no limit; read at `open()`, so changing it requires a restart |
| `policies` | PersistencePolicies | Default | Automatic persistence policies |

> **String interner cap (`max_interned_strings`).** AletheiaDB interns every
> distinct node/edge **label**, property **key**, and string property **value**
> into a process-global table mapping each unique string to a compact `u32` id.
> There is no limit by default (ADR-0085). Set `max_interned_strings` to bound
> how many unique strings the table may hold.
>
> **It is a COUNT cap, not a memory cap.** Each entry costs roughly **~100
> bytes** of map/pointer overhead **plus the string's own bytes**.
>
> The cap never stops a database from opening: a load takes every string that
> is on disk. It is read once at **`open()`**, so **changing it requires a
> restart** (there is no hot-reload). Valid range: at least **1** (a cap of `0`
> is rejected at `open()`: it would refuse all interning); values above
> `u32::MAX` are clamped to it, since interner ids are 32-bit.
>
> **Precedence.** The `ALETHEIADB_MAX_INTERNED_STRINGS` environment variable only
> takes effect on the **embedded/ephemeral** path (`AletheiaDB::new()` or direct
> `GLOBAL_INTERNER` use *without* opening a database): it seeds the process-global
> interner at first access. On the `open()` / `with_unified_config` path the
> **config field is authoritative** and effectively overrides the env var,
> because the config field always carries a value (defaulting to no limit) and is
> applied at `open()`. So the practical precedence is: on `open()`, config wins;
> without `open()`, the env seed applies.
>
> **Multi-database semantics (process-global, Issue #3724).** The interner and its
> cap are **process-global** — there is exactly one interner shared by every
> database opened in the process, so there is exactly one effective cap. Rather
> than last-open-wins (which would let a database opened *later* with a **lower**
> cap refuse new interns on an **earlier**-opened database), the effective cap is a
> **max-of-all-opens high-water mark**: the **first** `open()` establishes the
> baseline (so a single database can still set a low bound), and each **subsequent** `open()` may only ever **raise**
> the shared cap toward `max(current, requested)` — **never lower it**. A later,
> lower requested cap is therefore **not applied** (a loud warning naming
> `persistence.max_interned_strings` is emitted) so it can never shrink an
> already-open database's write headroom. The honest tradeoff: in a multi-database
> process the shared DoS bound is the **maximum** of the requested caps (weaker
> isolation), never the minimum; writes are never broken, only the DoS ceiling
> relaxes upward. Existing ids are never evicted or renumbered. Prefer a single
> uniform cap across all databases in one process. (A truly per-database cap would
> require a per-database interner and is out of scope.)
>
> This applies to **any** subsequent `open()` in the process, not only concurrent
> multi-database use: even a **single** database opened, dropped, and reopened in
> the same process with a *lower* cap keeps the higher established cap (and logs
> the warning) — the high-water mark spans the whole process lifetime. To apply a
> lower cap, use a fresh process.
>
> **When the cap is hit**, the write that would exceed it fails immediately with
> a `FAILED_PRECONDITION` error (MCP and HTTP) whose message names
> `persistence.max_interned_strings`; a background index-persist that hits it
> logs one actionable line and **suspends** that index's background persistence
> until restart. **No data is lost** in either case — the WAL is the source of
> truth; only the on-disk index snapshot goes stale. To recover: raise
> `persistence.max_interned_strings` above the reported limit and **restart**.
>
> ```toml
> [persistence]
> enabled = true
> data_dir = "data/production"
> # Bound the interner. Without this line it has no limit.
> max_interned_strings = 50000000
> ```

> **Note (Issue #3388):** Index persistence is opt-in. Before this change,
> `PersistenceConfig::default()` had `enabled: true` with the cwd-relative
> `data_dir: "data"`, so any database built from a default/builder config
> silently persisted into (and loaded from) `./data`, letting unrelated
> instances that share a working directory observe each other's data. If you
> relied on that implicit default, opt in explicitly with `enabled: true`
> and an explicit `data_dir`, or use `AletheiaDB::open(path)` /
> `durable_config_for_data_dir(path)`. TOML configs must now set
> `enabled = true` under `[persistence]`; a `[persistence]` section that
> omits `enabled` (even one that sets `data_dir` or `load_on_startup`) is
> treated as disabled.

#### Persistence Policies

```rust
PersistenceConfig {
    enabled: true,
    data_dir: "data/my-db".into(),
    load_on_startup: true,
    policies: PersistencePolicies {
        graph: GraphPersistencePolicy {
            on_adjacency_rebuild: true,  // Save after rebuilding CSR
            mutation_threshold: 10000,   // Or after 10K mutations
            time_interval_secs: 300,     // Or every 5 minutes
        },
        vector: VectorPersistencePolicy {
            mutation_threshold: 5000,
            time_interval_secs: 300,
        },
        temporal: TemporalPersistencePolicy {
            version_threshold: 10000,
            anchor_threshold: 100,
            time_interval_secs: 600,
        },
    },
    use_mmap: true,
}
```

### History Flush Configuration

Old versions of nodes and edges can move from memory to a file on disk. These
are fields of `HistoricalConfig`, or keys under `[historical]` in a TOML file.
See the [tiered-storage guide](guides/tiered-storage-guide.md).

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `enable_cold_storage` | bool | false | Turns the cold tier on. `enable_cold_storage_in(dir)` sets this and the path |
| `cold_storage_path` | path | none | The file. Required when the cold tier is on |
| `auto_flush` | bool | true | Move old versions in the background. If `false`, only `flush_history()` moves them |
| `flush_interval` | Duration | 60 s | Time between two background flushes |
| `flush_batch_size` | usize | 1000 | Versions in one disk transaction |
| `migration_age_threshold` | Duration | 1 hour | Move a version that was recorded longer ago than this |
| `max_hot_versions` | usize | 1000 | Move the oldest versions of a node or edge that has more in memory |
| `max_hot_history_bytes` | usize | none | Move the oldest versions while all versions in memory take more than this |

One of the last three limits is enough to move a version. The current version
never moves. In TOML, a duration is `{ secs = 60, nanos = 0 }`.

### Cold Storage (Redb) Configuration

A database keeps its cold tier in sorted files
([ADR-0094](adr/0094-old-history-in-sorted-files.md)). They have no settings of
their own: see [History Flush](#history-flush-configuration). The settings below
are for code that builds a `RedbColdStorage` itself. They have no effect on a
database.

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `compression` | CompressionAlgorithm | Zstd | Compression algorithm for stored values |
| `enable_checksums` | bool | true | Application-level CRC32 checksums on compressed payloads (on top of Redb's own) |
| `cache_size_bytes` | usize | 0 | Redb internal cache size in bytes (0 = Redb default) |
| `reencrypt_batch_size` | usize | 4096 | Cold-tier rotation re-encrypt batch size: `(key, value)` pairs re-encrypted per redb write transaction during a key-rotation bulk pass (Issue #3617 PR3) |

**`reencrypt_batch_size` trade-off:** the bulk re-encrypt pass that rewraps
every cold value under a rotated key runs in bounded, cursor-resumable
transactions of this many values each. A **larger** value amortizes commit cost
(fewer, larger transactions → faster) at the price of longer write-transaction
holds, more per-transaction memory, and a longer crash-replay window; a
**smaller** value resumes at finer granularity and uses less memory but commits
more often. A value of `0` would make no forward progress, so it is floored to
`1` (both at the `RedbConfig::with_reencrypt_batch_size` setter and the read
site). This is a **runtime knob only** — it does not affect the on-disk format.

```rust
use aletheiadb::storage::redb_cold_storage::RedbConfig;

// Smaller batches: lower memory + finer-grained rotation resume.
let config = RedbConfig::new().with_reencrypt_batch_size(512);
```

### Tiered Storage (Hot/Warm/Cold) Configuration

`TieredStorageConfig` tunes the warm cache, version-chain prefetch, and the
in-memory cold changefeed directory that backs the `list_changes` cold-tier
pushdown (see the tiered-storage guide).

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `warm_cache_size` | usize | 10,000 | Warm-cache entries retained per version type |
| `prefetch_depth` | usize | 5 | Maximum versions prefetched along a version chain |
| `cold_change_directory_max_entries` | usize | 1,000,000 | Memory budget (entry count) for the in-memory cold changefeed directory (each entry ≈ one `ChangeCursor`, ~5 machine words → ~40-50 MB at the default); `0` disables it so every cold `list_changes` scan degrades to the full scan (Issue #3677) |

### Query Parallelism

A large query runs on all cores. The rows and their order do not change. Set it
to `off` to keep each query on one core, for example on a server where small
requests must stay fast while a large query runs.

```toml
query_parallelism = "off"  # default: "auto"
```

In Rust: `AletheiaDBConfig::builder().query_parallelism(QueryParallelism::Off)`.
A query built with `QueryBuilder::parallel()` still uses all cores. See
[ADR-0087](adr/0087-one-query-uses-several-cores.md).

### Crypto Profile

`crypto_profile` (top level, `AletheiaDBConfigBuilder::crypto_profile`)
names the algorithms the database may use
([ADR-0073](adr/0073-post-quantum-crypto-profile.md)).

| Value | Permits |
|-------|---------|
| `"default"` (default) | Everything in use today. Prefers hybrid post-quantum algorithms (`X25519MLKEM768` first for TLS). |
| `"cnsa2"` | NSA CNSA 2.0 only: ML-KEM-1024, ML-DSA-87, AES-256-GCM, SHA-384/512, no unencrypted transport. |

```toml
crypto_profile = "cnsa2"
```

Opening a database checks the configuration against the profile and returns
`FailedPrecondition` that lists each component the profile does not permit.
`enable_encryption` and `rotate_index_keys` run the same check at runtime.
Signed artifacts follow the profile: audit exports and erasure attestations use
`ed25519+ml-dsa-87` under `default` and `ml-dsa-87` under `cnsa2`
([audit-export guide](guides/audit-export.md#post-quantum-signatures)).
New artifacts follow the profile too, and each records its own algorithm
(ADR-0073 Phase 3): under `cnsa2`, audit exports hash with SHA-384, a new
provenance chain uses SHA-384, a new encrypted database derives its keys with
HKDF-SHA384 (recorded in `key_derivation.state`), and `encryption.algorithm =
"auto"` runs as AES-256-GCM. `cnsa2` refuses an existing SHA-256 chain, an
HKDF-SHA256 database, ChaCha20-Poly1305, the passphrase, KMS and Vault key
providers, and replication without `[replication.tls]`
([encryption guide](guides/encryption.md#key-derivation)).

#### Post-quantum TLS (`pq-tls` feature)

The `pq-tls` cargo feature (on with `sharding-rpc`, `encryption-vault` and
`mcp-server`) builds every outgoing and served TLS connection on rustls with
the `aws-lc-rs` provider:

| Connection | Groups offered |
|------------|----------------|
| Vault client, MCP daemon relay | `X25519MLKEM768`, `MLKEM1024`, `SECP256R1MLKEM768`, then X25519 / P-256 / P-384 |
| Sharding RPC client | The groups of `RpcConfig::crypto_profile` |
| Replication feed (`[replication.tls]`) | The groups of the database's `crypto_profile` |

Under `cnsa2` a connection offers only `MLKEM1024`, TLS 1.3 and
`TLS13_AES_256_GCM_SHA384`, so a peer without ML-KEM-1024 can't connect.
Certificates stay RSA or ECDSA.

Replication TLS:

```toml
# Primary
[replication]
listen_addr = "0.0.0.0:4460"
auth_token_env = "ALETHEIADB_REPLICATION_TOKEN"
[replication.tls]
enabled = true
cert_path = "/etc/aletheiadb/replication.crt"
key_path = "/etc/aletheiadb/replication.key"

# Replica
[replication]
primary_addr = "primary.internal:4460"
auth_token_env = "ALETHEIADB_REPLICATION_TOKEN"
[replication.tls]
enabled = true
ca_path = "/etc/aletheiadb/replication-ca.crt" # default: Mozilla roots
server_name = "primary.internal"               # default: host of primary_addr
```

## Configuration Presets

### Development (Default)

Balanced for local development:

```rust
let db = AletheiaDB::new()?;  // Uses defaults
```

**Characteristics:**
- Moderate memory usage
- Reasonable performance
- Synchronous durability (safe)

### Embedded Systems (Minimal Memory)

Optimized for memory-constrained environments:

```rust
let config = AletheiaDBConfig::builder()
    .wal(WalConfigBuilder::new()
        .num_stripes(4).unwrap()
        .stripe_capacity(256).unwrap()
        .write_buffer_size(16 * 1024).unwrap()
        .segment_size(16 * 1024 * 1024).unwrap()
        .build())
    .historical(HistoricalConfigBuilder::new()
        .max_versions_per_entity(100).unwrap()
        .reconstruction_cache_size(1000).unwrap()
        .build())
    .build();
```

**Characteristics:**
- Memory usage: ~50MB baseline
- Limited history retention
- Suitable for IoT devices, embedded systems

### Cloud Deployment (High Throughput)

Optimized for cloud VMs with ample resources:

```rust
let config = AletheiaDBConfig::builder()
    .wal(WalConfigBuilder::new()
        .num_stripes(64).unwrap()
        .stripe_capacity(4096).unwrap()
        .write_buffer_size(256 * 1024).unwrap()
        .segment_size(256 * 1024 * 1024).unwrap()
        .durability_mode(DurabilityMode::GroupCommit {
            max_delay_ms: 10,
            max_batch_size: 500,
        })
        .build())
    .historical(HistoricalConfigBuilder::new()
        .max_versions_per_entity(10000).unwrap()
        .reconstruction_cache_size(100000).unwrap()
        .build())
    .persistence(PersistenceConfig {
        enabled: true,
        data_dir: "data/production".into(),
        load_on_startup: true,
        use_mmap: true,
        ..Default::default()
    })
    .build();
```

**Characteristics:**
- Memory usage: ~2-4GB baseline
- High concurrency (64 stripes)
- Group commit for throughput
- Index persistence for fast restarts
- Suitable for production workloads

### Analytics (Maximum Throughput)

Optimized for batch data imports:

```rust
let config = AletheiaDBConfig::builder()
    .wal(WalConfigBuilder::new()
        .num_stripes(64).unwrap()
        .stripe_capacity(8192).unwrap()
        .write_buffer_size(512 * 1024).unwrap()
        .segment_size(512 * 1024 * 1024).unwrap()
        .durability_mode(DurabilityMode::AsyncBatched {
            max_delay_ms: 100,
            max_batch_size: 5000,
        })
        .build())
    .historical(HistoricalConfigBuilder::new()
        .max_versions_per_entity(1000).unwrap()
        .reconstruction_cache_size(50000).unwrap()
        .build())
    .build();
```

**Characteristics:**
- Memory usage: ~4-8GB baseline
- Eventual durability (trade durability for speed)
- Massive write throughput (>500K writes/sec)
- Suitable for data warehousing, ETL pipelines

## Feature Flags

### config-toml (Default)

Enable TOML configuration file support:

```toml
[dependencies]
aletheiadb = "0.6"  # config-toml enabled by default
```

**Adds:**
- `from_toml_file()` - Load config from TOML file
- `from_toml_str()` - Parse config from TOML string
- `to_toml_file()` - Save config to TOML file
- `to_toml_string()` - Serialize config to TOML string

**Dependencies Added:**
- `serde` - Serialization framework
- `toml` - TOML parser

**Disable if not needed:**

```toml
[dependencies]
aletheiadb = { version = "0.6", default-features = false }
```

This reduces compile time and binary size when only using programmatic configuration.

## Builder Validation

All builder methods validate inputs and return `Result<Self, ConfigError>`:

```rust
use aletheiadb::config::{WalConfigBuilder, ConfigError};

// This will error with ConfigError::InvalidValue
let result = WalConfigBuilder::new()
    .num_stripes(0);  // Error: must be > 0

assert!(matches!(result, Err(ConfigError::InvalidValue(_))));

// This will error - num_stripes must be power of 2
let result = WalConfigBuilder::new()
    .num_stripes(7);  // Error: not a power of 2

assert!(matches!(result, Err(ConfigError::InvalidValue(_))));
```

**Common Validation Errors:**
- `ConfigError::InvalidValue` - Parameter out of valid range
- `ConfigError::ParseError` - TOML parsing failed
- `ConfigError::IoError` - File I/O error

## Performance Tuning Guide

### Tuning for Write-Heavy Workloads

```rust
// Increase concurrency and buffer sizes
WalConfigBuilder::new()
    .num_stripes(64).unwrap()        // More concurrent writers
    .stripe_capacity(4096).unwrap()  // Larger ring buffers
    .write_buffer_size(512 * 1024).unwrap()  // Larger I/O buffer
    .durability_mode(DurabilityMode::group_commit_default())
```

### Tuning for Read-Heavy Workloads

```rust
// Increase cache sizes
HistoricalConfigBuilder::new()
    .reconstruction_cache_size(100000).unwrap()  // Cache more reconstructed versions
    .max_reconstruction_depth(200).unwrap()      // Allow deeper anchor chains

// Enable index persistence for fast cold starts
PersistenceConfig {
    enabled: true,
    data_dir: "/var/lib/my-app/indexes".into(),  // Always set explicitly when enabling
    load_on_startup: true,
    use_mmap: true,  // Memory-map large indexes
    ..Default::default()
}
```

### Tuning for Memory-Constrained Environments

```rust
// Reduce memory usage
WalConfigBuilder::new()
    .num_stripes(4).unwrap()
    .stripe_capacity(256).unwrap()
    .write_buffer_size(16 * 1024).unwrap()

HistoricalConfigBuilder::new()
    .max_versions_per_entity(100).unwrap()
    .reconstruction_cache_size(1000).unwrap()
```

## MCP Server Resource Limits

The MCP server (`AletheiaMcpServer`) exposes builder-style knobs that bound
per-call resource usage, guarding the surface against denial-of-service from
untrusted callers. All have safe defaults and are optional.

| Knob | Default | Purpose |
|------|---------|---------|
| `with_max_batch_operations(n)` | 1000 | Max operations accepted by one `apply_batch` call (Issue #3231). |
| `with_max_designate_targets(n)` | 1000 | Max targets accepted by one `designate_subject` call (Issue #3701). |
| `with_cursor_config(ttl, max_live_cursors)` | 5 min, 128 | Continuation-cursor TTL and per-connection live-cursor cap (Issue #3360). |
| `with_max_priority_properties(n)` | 1024 | Max entries in a token-budget `priority_properties` array (Issue #3583). |

### `with_max_priority_properties` (Issue #3583)

The token-budget parameter `priority_properties` (Issue #3353) names the
property keys a budgeted read protects from elision. It is consulted for every
property of every returned entity while the response is shaped. Left unbounded,
a caller could pass an array with hundreds of thousands of entries, turning
response shaping into multi-second blocking CPU. The per-key lookup is O(1)
(backed by a `HashSet`), and an array longer than this cap is rejected up front
with a structured `INVALID_ARGUMENT` error naming the cap and the given length
(so re-issuing under the cap succeeds), keeping the one-time validation cost
bounded as well.

```rust
use std::sync::Arc;
use aletheiadb::AletheiaDB;
use aletheiadb::mcp::AletheiaMcpServer;

let db = Arc::new(AletheiaDB::new()?);
// Tighten the priority_properties cap from the default 1024 to 64.
let server = AletheiaMcpServer::new(db).with_max_priority_properties(64);
# Ok::<(), Box<dyn std::error::Error>>(())
```

## References

- [WAL Documentation](WAL.md) - Write-ahead log internals
- [Index Persistence Guide](guides/index-persistence-guide.md) - Index persistence details
- [Architecture Documentation](ARCHITECTURE.md) - System architecture
- [MCP Query Tool Guide](guides/mcp-query-tool.md) - Token budgets, cursors, and MCP resource limits
