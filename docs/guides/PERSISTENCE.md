# Comprehensive Persistence Guide

**Last Updated:** 2026-02-08
**Status:** Stable
**Related:** [ADR-0023](../adr/0023-index-persistence-layer.md), [Tiered Storage Guide](tiered-storage-guide.md)

## Overview

AletheiaDB provides **three complementary persistence systems** for different use cases:

| System | Purpose | What It Stores | Performance Impact |
|--------|---------|----------------|-------------------|
| **WAL** | Transaction durability | All mutations (creates, updates, deletes) | Minimal (async mode) |
| **Index Persistence** | Fast cold starts | Current state indexes | 6-30x faster startup |
| **Cold Storage** | Unlimited history | Historical versions (bi-temporal) | Enables unlimited depth |

**Quickest path:** `AletheiaDB::open(path)` gives you Pattern 2 (WAL + Index
Persistence) in one line — see below. Reach for `with_unified_config()`
directly only when you need to tune durability mode, stripe counts, or add
cold storage (Pattern 3).

> **Migration note (Issue #3388):** Index persistence is now opt-in —
> `PersistenceConfig::default()` has `enabled: false`; set `enabled: true`
> with an explicit `data_dir` (or use `AletheiaDB::open(path)`) to persist.

## Current Reality (Important)

As of 2026-02, persistence and recovery behave as follows:

- `StringInterner` is persisted to `indexes/strings/interner.idx` and restored on startup.
- Recovery is driven by `storage::checkpoint::CheckpointManager` (not legacy `storage::persistence`).
- Checkpoints are active and meaningful after LSN work: recovery starts replay at `manifest.lsn + 1`, not from WAL start.
- Old PR text claiming the interner is "memory-only" is stale for the current code path.

## Quick Decision Guide

**Choose your persistence pattern:**

### Pattern 1: Basic Durability (WAL Only)
**Use when:** Data must survive crashes, but restarts can be slow
```rust
let config = AletheiaDBConfig::builder()
    .wal(WalConfigBuilder::new()
        .wal_dir("data/wal")
        .build())
    .build();
```
- ✅ Data survives crashes
- ❌ Slow startup (WAL replay)
- ❌ History limited by RAM

### Pattern 2: Fast Restarts (WAL + Index Persistence)
**Use when:** You need fast startup and data persistence

The one-liner:
```rust
let db = AletheiaDB::open("data")?;
```

Equivalent explicit config (useful if you later need to layer in Pattern 3):
```rust
let config = AletheiaDBConfig::builder()
    .wal(WalConfigBuilder::new()
        .wal_dir("data/wal")
        .durability_mode(DurabilityMode::GroupCommit {
            max_delay_ms: 1,
            max_batch_size: 200,
        })
        .build())
    .persistence(PersistenceConfig {
        enabled: true,
        data_dir: "data/indexes".into(),
        load_on_startup: true,
        ..Default::default()
    })
    .build();
let db = AletheiaDB::with_unified_config(config)?;
```
- ✅ Data survives crashes
- ✅ Fast startup (6-30x faster)
- ❌ History limited by RAM

### Pattern 3: Unlimited History (WAL + Index Persistence + Cold Storage)
**Use when:** You need unlimited bi-temporal history on disk
```rust
let config = AletheiaDBConfig::builder()
    .wal(WalConfigBuilder::new()
        .wal_dir("data/wal")
        .build())
    .persistence(PersistenceConfig {
        enabled: true,
        data_dir: "data/indexes".into(),
        load_on_startup: true,
        ..Default::default()
    })
    .historical(HistoricalConfigBuilder::new()
        .enable_cold_storage(true)
        .cold_storage_path("data/cold.redb")
        .build())
    .build();
```
- ✅ Data survives crashes
- ✅ Fast startup
- ✅ Unlimited historical depth

## Part 1: Write-Ahead Log (WAL)

The WAL ensures **transaction durability** by logging all mutations before applying them.

### Basic Setup

```rust
use aletheiadb::config::WalConfigBuilder;
use aletheiadb::storage::wal::DurabilityMode;

let config = AletheiaDBConfig::builder()
    .wal(WalConfigBuilder::new()
        .wal_dir("data/wal")  // Where to store WAL files
        .durability_mode(DurabilityMode::GroupCommit {
            max_delay_ms: 1,
            max_batch_size: 200,
        })
        .build())
    .build();
```

### Durability Modes

| Mode | Latency | Throughput | Durability | Use Case |
|------|---------|------------|------------|----------|
| **Synchronous** | ~1.5ms | ~600/sec | Full ACID | Critical data |
| **GroupCommit** | ~1ms + fsync | up to ~40K/sec | Full ACID | Production (recommended) |
| **Async** | <100ns | ~500K+/sec | Eventual | Bulk loading |

### WAL Directory Structure

```
data/wal/
├── 000001.log        # WAL segment files
├── 000002.log
└── 000003.log
```

The directory also holds `writer.lock`, the
[single-writer lock](#database-directory--is-already-open).

### Configuration Options

```rust
WalConfigBuilder::new()
    .wal_dir("data/wal")                    // Directory for WAL files
    .num_stripes(16)                        // Concurrent append stripes (power of 2)
    .stripe_capacity(1024)                  // Ring buffer capacity per stripe
    .segment_size(64 * 1024 * 1024)        // 64MB segment size
    .segments_to_retain(2)                 // Keep at least 2 old segments
    .durability_mode(DurabilityMode::GroupCommit {
        max_delay_ms: 1,
        max_batch_size: 200,
    })
    .build()
```

**See [docs/WAL.md](../WAL.md) for complete WAL documentation.**

## Part 2: Index Persistence

Index persistence saves the **current state** to disk for fast restarts (6-30x faster than WAL replay).

### What Gets Persisted

- **Graph indexes** - Adjacency lists (CSR format, Zstd compressed)
- **Temporal indexes** - Version chains (Zstd compressed)
- **Vector indexes** - HNSW k-NN indexes (binary format)
- **String interner** - Deduplicated labels and property keys. The text of string
  properties is in the graph and temporal index files (ADR-0089)

### Basic Setup

```rust
use aletheiadb::storage::index_persistence::PersistenceConfig;
use std::time::Duration;

let config = AletheiaDBConfig::builder()
    .persistence(PersistenceConfig {
        enabled: true,
        data_dir: "data/indexes".into(),
        load_on_startup: true,
        ..Default::default()
    })
    .build();
```

### Directory Structure

```
data/indexes/
├── property_indexes.dat         # Property index definitions, no values
├── temporal_vector_indexes.dat  # Temporal vector index configs
├── temporal_adjacency/
│   └── adjacency.idx            # Temporal adjacency index
└── indexes/                     # The index files are one level down
    ├── manifest.idx             # Index registry + LSN
    ├── replicated_constraints.idx  # Unique constraints (replicas only)
    ├── strings/
    │   └── interner.idx         # String deduplication
    ├── graph/
    │   └── adjacency.idx        # Graph structure (compressed)
    ├── temporal/
    │   └── versions.idx         # Version chains (compressed)
    └── vector/
        └── embedding/
            ├── meta.idx
            ├── mappings.idx
            ├── current.usearch  # HNSW index
            └── current.usearch.mappings
```

### Performance Characteristics

| Dataset Size | WAL Replay Time | Index Load Time | Speedup |
|--------------|-----------------|-----------------|---------|
| 100K nodes | 5s | 0.3s | 16x |
| 1M nodes | 60s | 2s | 30x |
| 10M nodes | 10min | 20s | 30x |

### Advanced Configuration

```rust
PersistenceConfig {
    enabled: true,
    data_dir: "data/indexes".into(),
    load_on_startup: true,

    // Memory-mapped loading for large indexes
    use_mmap: true,

    // Save once more when the database closes, if something changed
    persist_on_shutdown: true,

    // Save only what changed, in sorted files (ADR-0091)
    incremental_saves: false,

    // When the background worker saves each kind of index
    policies: PersistencePolicies::default(),

    ..Default::default()
}
```

With `incremental_saves` on, a save takes time for what changed and not for what
the database holds. The files are in `indexes/sorted/`. Do not delete any of
them: the log no longer has what they hold, so the next open fails with an error.

A load has no size limit: a store that was saved opens again, whatever its size
([ADR-0085](../adr/0085-a-load-takes-what-a-save-wrote.md)). The checksum of
each file is always checked.

## Part 3: Cold Storage

Cold storage moves **historical versions** to disk, enabling unlimited bi-temporal history without consuming RAM.

### What Gets Stored

- **Historical node versions** - Old property values, labels
- **Historical edge versions** - Old edge properties
- **Bi-temporal metadata** - Valid time, transaction time ranges

### Three-Tier Architecture

```
┌─────────────────────────────────────────┐
│ Hot Tier (RAM)                          │
│ - Current state                         │
│ - Recent history (configurable)         │
│ - Lookup: 22-70ns                       │
└─────────────────┬───────────────────────┘
                  │
┌─────────────────▼───────────────────────┐
│ Warm Tier (LRU Cache)                   │
│ - Recently accessed history             │
│ - Lookup: <1µs                          │
└─────────────────┬───────────────────────┘
                  │
┌─────────────────▼───────────────────────┐
│ Cold Tier (sorted files on disk)        │
│ - Old historical versions               │
│ - Zstd compressed                       │
│ - Lookup: <1ms                          │
└─────────────────────────────────────────┘
```

### Basic Setup

```rust
use aletheiadb::config::HistoricalConfigBuilder;

let config = AletheiaDBConfig::builder()
    .historical(HistoricalConfigBuilder::new()
        .enable_cold_storage(true)
        .cold_storage_path("data/cold.redb")
        .migration_age_threshold(Duration::from_secs(3600))  // Move to cold after 1hr
        .max_hot_versions(1000)  // Keep 1000 versions in RAM per entity
        .build())
    .build();
```

A background flush moves each version that passes one of the two limits. To move
everything except the current versions at once, call `db.flush_history()`. All
settings are in the
[tiered-storage guide](tiered-storage-guide.md#automatic-flush).

### Cold Storage Files

```
data/cold.redb.sorted/  # Sorted files: one for each batch, merged in the background
data/cold.redb          # A short text that stops an older AletheiaDB
```

A batch is one commit. A crash leaves either all of it or nothing. Files never
change after they are written, and each block has a checksum. A database from a
build that used one Redb file is converted at the first open: see the
[tiered-storage guide](tiered-storage-guide.md#upgrade-from-a-redb-file).

### When to Use Cold Storage

**Use cold storage if:**
- ✅ You need unlimited bi-temporal history
- ✅ You query historical data infrequently
- ✅ RAM is limited but disk space is available
- ✅ You want to track data evolution over months/years

**Skip cold storage if:**
- ❌ You only care about current state
- ❌ All history fits comfortably in RAM
- ❌ You frequently query all historical versions

**See [docs/guides/tiered-storage-guide.md](tiered-storage-guide.md) for complete cold storage documentation.**

## Complete Example: All Three Systems

```rust
use aletheiadb::{AletheiaDB, AletheiaDBConfig};
use aletheiadb::config::{WalConfigBuilder, HistoricalConfigBuilder};
use aletheiadb::storage::index_persistence::PersistenceConfig;
use aletheiadb::storage::wal::DurabilityMode;
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db_path = std::env::current_dir()?.join("my-app-data");

    let config = AletheiaDBConfig::builder()
        // 1. WAL for transaction durability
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

        // 3. Cold storage for unlimited history
        .historical(HistoricalConfigBuilder::new()
            .enable_cold_storage(true)
            .cold_storage_path(db_path.join("cold.redb"))
            .migration_age_threshold(Duration::from_secs(3600))
            .max_hot_versions(1000)
            .build())

        .build();

    // Creates all directories automatically!
    let db = AletheiaDB::with_unified_config(config)?;

    println!("✅ Database initialized with full persistence");

    Ok(())
}
```

### File Structure (All Three)

```
my-app-data/
├── wal/                    # WAL (transaction durability)
│   ├── 000001.log
│   └── 000002.log
├── indexes/                # Index persistence (fast restarts)
│   ├── property_indexes.dat
│   ├── temporal_vector_indexes.dat
│   ├── temporal_adjacency/
│   │   └── adjacency.idx
│   └── indexes/
│       ├── manifest.idx
│       ├── strings/
│       │   └── interner.idx
│       ├── graph/
│       │   └── adjacency.idx
│       ├── temporal/
│       │   └── versions.idx
│       └── vector/
│           └── embedding/
│               └── current.usearch
└── cold.redb.sorted/       # Cold storage (unlimited history)
```

## Common Patterns

### Pattern: Production Web Service

```rust
// Fast restarts + ACID durability + reasonable history depth
AletheiaDBConfig::builder()
    .wal(WalConfigBuilder::new()
        .wal_dir("data/wal")
        .durability_mode(DurabilityMode::GroupCommit {
            max_delay_ms: 1,
            max_batch_size: 200,
        })
        .build())
    .persistence(PersistenceConfig {
        enabled: true,
        data_dir: "data/indexes".into(),
        load_on_startup: true,
        ..Default::default()
    })
    .build()
```

### Pattern: Temporal Analytics Platform

```rust
// Unlimited history + fast queries + time-travel
AletheiaDBConfig::builder()
    .wal(WalConfigBuilder::new()
        .wal_dir("data/wal")
        .durability_mode(DurabilityMode::Async { flush_interval_ms: 100 })
        .build())
    .persistence(PersistenceConfig {
        enabled: true,
        data_dir: "data/indexes".into(),
        load_on_startup: true,
        ..Default::default()
    })
    .historical(HistoricalConfigBuilder::new()
        .enable_cold_storage(true)
        .cold_storage_path("data/cold.redb")
        .migration_age_threshold(Duration::from_secs(3600))
        .build())
    .build()
```

### Pattern: Bulk Data Loading

```rust
// Maximum throughput during import, then switch to production mode
let import_config = AletheiaDBConfig::builder()
    .wal(WalConfigBuilder::new()
        .wal_dir("data/wal")
        .durability_mode(DurabilityMode::Async { flush_interval_ms: 1000 })
        .build())
    .persistence(PersistenceConfig {
        enabled: false,  // Disable during import
        ..Default::default()
    })
    .build();

// After import: save indexes once, then switch to production config
db.persist_indexes()?;
```

## Troubleshooting

### "Failed to load persisted indexes"

**Error:**
```
Storage error: Index file missing or unreadable:
The system cannot find the file specified. (os error 2)
```

**Cause:** Persistence files are missing/corrupted, or startup path is misconfigured.

**Solution:** Use `with_unified_config()` with `PersistenceConfig { enabled: true, load_on_startup: true, .. }` and verify `data_dir` points to the directory that contains `indexes/`.

### "Interned IDs became invalid after restart"

**Symptom:** A review or old note claims interned labels/keys are memory-only.

**Current behavior:** Interned strings are persisted in `indexes/strings/interner.idx` and restored during startup.

No string moves in the interner file of a directory (#4021). A save keeps each string
at its file position and appends new ones. Graph, temporal and temporal
adjacency files store these file positions, not the live ids of the process
that wrote them. So each index file still resolves after a later process saves
the interner on its own schedule.

**What to verify:**
- Persistence is enabled and points to the same `data_dir` on restart.
- `load_on_startup` is `true`.
- Recovery path is `CheckpointManager` (`storage::checkpoint`), not legacy `storage::persistence`.

### "database directory ... is already open"

**Error:**
```
Storage error: database directory '/data/wal' is already open in process 4242. ...
```

**Cause:** Another live handle has the directory open, in a different process or
in this one. AletheiaDB is single-writer: two writers would reuse ids and lose
committed data, so open refuses the second one (Issue #4030,
[ADR-0077](../adr/0077-single-writer-lock.md)).

**Solutions:**
- Drop the other `AletheiaDB` handle, and every write transaction from it.
- To share one database between processes, use [daemon mode](daemon-mode.md).

The lock is an OS lock on `writer.lock`. It ends with the process, so do not
delete the file after a crash.

### "Access is denied" (Windows)

**Error:**
```
Storage error: I/O error while reading persisted index file:
Access is denied. (os error 5)
```

**Causes:**
- Another process has the database open
- Insufficient permissions on data directory
- Antivirus blocking file access

**Solutions:**
- Ensure only one process accesses the database
- Check directory permissions
- Add data directory to antivirus exclusions

### Slow Startup Without Index Persistence

If startup is slow (>30s for 1M nodes), enable index persistence:

```rust
.persistence(PersistenceConfig {
    enabled: true,  // ← Enable this!
    data_dir: "data/indexes".into(),
    load_on_startup: true,
    ..Default::default()
})
```

### RAM Usage Growing Unbounded

If RAM usage grows without limit, enable cold storage:

```rust
.historical(HistoricalConfigBuilder::new()
    .enable_cold_storage(true)  // ← Enable this!
    .cold_storage_path("data/cold.redb")
    .migration_age_threshold(Duration::from_secs(3600))
    .build())
```

The age counts from the time the database recorded a version. After an import,
call `db.flush_history()`.

## Related Documentation

- **[WAL.md](../WAL.md)** - Complete WAL documentation
- **[tiered-storage-guide.md](tiered-storage-guide.md)** - Cold storage deep dive
- **[index-persistence-guide.md](index-persistence-guide.md)** - Index persistence details
- **[CONFIGURATION.md](../CONFIGURATION.md)** - All configuration options
- **[examples/file_based_persistence.rs](../../examples/file_based_persistence.rs)** - Working example

## Summary

| Feature | Purpose | File Size | Startup Impact | Query Impact |
|---------|---------|-----------|----------------|--------------|
| **WAL** | Crash recovery | ~1-10MB per segment | Full replay without indexes | None |
| **Index Persistence** | Fast restarts | 60-75% smaller (compressed) | 6-30x faster | None |
| **Cold Storage** | Unlimited history | Depends on history depth | None (lazy load) | <1ms for cold data |

**Recommended Default:** WAL + Index Persistence for most use cases. Add Cold Storage when you need unlimited temporal depth.
