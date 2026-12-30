# Tiered Storage Guide

This guide explains how to keep old history on disk and the current state in memory.

## Overview

With cold storage on, AletheiaDB keeps the current version of each node and edge
in memory and moves old versions to disk. Queries do not change: a read
of the past finds a version in memory or on disk and gives the same answer.

```mermaid
flowchart LR
    Writes["Writes"] --> Hot
    subgraph RAM
        Hot["Hot tier<br/>current versions<br/>and recent history"]
        Warm["Warm cache<br/>old versions read lately"]
    end
    subgraph Disk
        Cold["Cold tier<br/>cold.redb.sorted/"]
    end
    Hot -->|"flush: background or manual"| Cold
    Cold -->|"read of an old version"| Warm
```

| Stays in memory | Goes to disk |
|-----------------|--------------|
| The current version of every node and edge | Every older version: properties, labels, provenance |
| The adjacency indexes and the vector indexes | |
| A small entry in the time indexes for each version | |

The design is in [ADR-0089](../adr/0089-history-flush-to-cold-tier.md) and
[ADR-0094](../adr/0094-old-history-in-sorted-files.md). The
snapshots of temporal vector indexes have their own tiers
([ADR-0072](../adr/0072-temporal-vector-snapshot-tiers.md)).

## Quick start

```rust
use aletheiadb::AletheiaDB;
use aletheiadb::config::durable_config_for_data_dir;

let mut config = durable_config_for_data_dir("data");
config.historical.enable_cold_storage_in("data"); // data/cold.redb
let db = AletheiaDB::with_unified_config(config)?;
```

That is all. A background flush now moves old versions to disk.

Use cold storage together with the WAL and index persistence, which
`durable_config_for_data_dir` sets up.

### Files

| Path | Content |
|------|---------|
| `data/cold.redb.sorted/` | The old versions, in sorted files |
| `data/cold.redb` | A short text. It stops an older AletheiaDB, which would start an empty history here |

Both belong to one database. Do not delete them, and do not use them with another
data directory. To copy or move the cold tier, take both.

### Upgrade from a Redb file

Builds before ADR-0094 kept the versions in one Redb file, `cold.redb`. The first
open with this version copies it to sorted files, one time. That open takes
longer (11 s more for 1.6 million small versions in our test) and needs free disk space for the
copy. If it stops, the next open starts the copy again, and the Redb file is not
changed. After the copy, an older AletheiaDB cannot open the database.

## Automatic flush

The background flush runs once per `flush_interval`. It moves a version when
**one** of these is true:

- the database recorded it longer than `migration_age_threshold` ago
- its node or edge has more than `max_hot_versions` versions in memory
- all versions in memory take more than `max_hot_history_bytes`

The current version never moves.

| Setting of `HistoricalConfig` | Default | Meaning |
|-------------------------------|---------|---------|
| `enable_cold_storage` | `false` | Turns the cold tier on |
| `cold_storage_path` | none | The path of the cold tier. Required when it is on. The files are in the directory with `.sorted` added to this name |
| `auto_flush` | `true` | Turns the background flush on |
| `flush_interval` | 60 s | Time between two flushes |
| `flush_batch_size` | 1000 | Versions in one disk commit |
| `migration_age_threshold` | 1 hour | Age at which a version moves |
| `max_hot_versions` | 1000 | Versions of one node or edge that stay in memory |
| `max_hot_history_bytes` | none | Limit for the memory of all versions (an estimate) |

With the builder:

```rust
use aletheiadb::config::{AletheiaDBConfig, HistoricalConfigBuilder};
use std::time::Duration;

let config = AletheiaDBConfig::builder()
    .historical(
        HistoricalConfigBuilder::new()
            .enable_cold_storage(true)
            .cold_storage_path("data/cold.redb")
            .migration_age_threshold(Duration::from_secs(10 * 60))
            .max_hot_versions(5)
            .build(),
    )
    .build();
```

In a TOML file:

```toml
[historical]
enable_cold_storage = true
cold_storage_path = "data/cold.redb"
flush_interval = { secs = 60, nanos = 0 }
migration_age_threshold = { secs = 600, nanos = 0 }
max_hot_versions = 5
max_hot_history_bytes = 268435456  # 256 MB
```

**The age is the transaction time**, not the valid time. A commit from 2019 that
you import now is new to the database. For imports, use the manual flush.

## Manual flush

```rust
use aletheiadb::HistoryFlushOptions;
use std::time::Duration;

// Everything except the current versions.
let report = db.flush_history()?;
println!("{} versions moved, {} in memory", report.versions_moved(), report.versions_in_memory);

// Only versions that are a day old, and keep the 10 newest of everything.
let options = HistoryFlushOptions::new()
    .older_than(Duration::from_secs(24 * 60 * 60))
    .keep_per_entity(10);
db.flush_history_with(&options)?;
```

A manual flush moves a version only if it passes **every** option that is set.
It works with `auto_flush = false` too, and other threads can read and write
while it runs.

### Example: the history of a code repository

A code graph has a node for each file or symbol and a version for each commit
that changed it. Queries read the current code all the time and old commits
almost never.

```rust
let mut config = durable_config_for_data_dir(dir);
config.historical.enable_cold_storage_in(dir);
let db = AletheiaDB::with_unified_config(config)?;

for commit in commits {
    import(&db, commit)?;        // update_node_at_valid_time(..., commit.time)
    if commit.number % 100 == 0 {
        db.flush_history()?;     // keep the import itself small too
    }
}
db.flush_history()?;
db.persist_indexes()?;           // the next open does not load old commits
```

The history must be **versions of one node**. A layout that creates a new node
for each commit has only current versions, and nothing can move.

## Memory after a restart

An open loads the versions that the last index snapshot holds. A flush does not
write a snapshot. The close of the database does, and so does
`persist_indexes()`. After either, the next open leaves the moved versions on
disk.

A database that an older AletheiaDB wrote keeps the text of its string
properties in the string table, which is always in memory. That text leaves
memory after the first open, close and open with this version.

## Failure and crash

- A flush syncs the WAL first and removes a version from memory only after the
  disk commit. A crash at any point loses no history.
- If a flush fails, for example because the disk is full, the versions stay in
  memory, and the next flush tries again. Writes still work.
- After a crash, versions that had moved since the last snapshot can be in
  memory again. The next flush removes them.

## Monitoring

```rust
let stats = db.history_flush_stats().expect("cold storage is on");
println!("{} versions moved in {} flushes", stats.versions_moved, stats.flushes);
if let Some(error) = stats.last_error {
    eprintln!("the last flush failed: {error}");
}
```

The MCP tool `database_stats` reports the number of versions in each tier, the
cache hits, and the read latency of the disk. In Rust, `db.stats()` has the same
numbers.

## Other features

- **Backups** (`.albk`) hold the whole history from both tiers. A restored
  database starts with all of it in memory.
- **Encryption**: with encryption on, the cold tier is encrypted. Enabling,
  disabling and key rotation convert it. The flush waits for that.
- **Replicas** have their own cold tier and settings.
- `max_versions_per_entity` counts the versions in memory, so an entity can have
  more versions than that once some of them are on disk.

## Internals

The settings below are for code that builds a `HistoricalStorage` or a cold store
itself. An `AletheiaDB` uses their defaults.

### TieredStorageConfig

```rust
pub struct TieredStorageConfig {
    /// Size of warm cache (number of entries per type)
    /// Default: 10,000
    pub warm_cache_size: usize,

    /// Enable prefetching of version chains
    /// Default: true
    pub enable_prefetch: bool,

    /// Maximum versions to prefetch in a chain
    /// Default: 5
    pub prefetch_depth: usize,

    /// Memory budget (entry count) for the in-memory cold changefeed directory used by the
    /// `list_changes` cold-tier pushdown (Issue #3677). Each entry is one `ChangeCursor`
    /// (~5 machine words). Default: 1,000,000 (~40-50 MB). `0` disables the directory, so every
    /// cold `list_changes` scan degrades to the (correct) full scan.
    pub cold_change_directory_max_entries: usize,
}
```

**Tuning Tips:**
- Increase `warm_cache_size` if you have frequent time-travel queries
- Disable `enable_prefetch` if your queries are random access (not following chains)
- Reduce `prefetch_depth` to save memory if chains are short
- Lower `cold_change_directory_max_entries` (or set `0`) to cap/disable the cold changefeed
  directory's memory; queries over windows beyond the retained newest region degrade to a full scan

### RedbConfig

Only for code that builds a `RedbColdStorage` itself: see [CONFIGURATION.md](../CONFIGURATION.md#cold-storage-redb-configuration).

### MigrationPolicy

`MigrationService` and `MigrationPolicy` (`src/storage/migration.rs`) drive
`HistoricalStorage::migrate_to_cold` without a database: the policy has an age, a
number of versions to keep, a memory limit and a batch size. An `AletheiaDB`
makes its own service from `HistoricalConfig`. Do not run a second one on the
same storage.

### Tier metrics

```rust
// Get tiered storage metrics
let metrics = historical.tiered_storage().unwrap().metrics();

println!("Hot hits: {}", metrics.hot_hits);
println!("Warm hits: {}", metrics.warm_hits);
println!("Cold hits: {}", metrics.cold_hits);
println!("Misses: {}", metrics.misses);
println!("Prefetches: {}", metrics.prefetches);

// Computed ratios
println!("Hot ratio: {:.2}%", metrics.hot_ratio() * 100.0);
println!("Warm ratio: {:.2}%", metrics.warm_ratio() * 100.0);
println!("Cache hit ratio: {:.2}%", metrics.cache_hit_ratio() * 100.0);
```

### Latency percentiles

```rust
let latency = metrics.cold_latency;

println!("p50: {} μs", latency.p50_us);
println!("p95: {} μs", latency.p95_us);
println!("p99: {} μs", latency.p99_us);
println!("min: {} μs", latency.min_us);
println!("max: {} μs", latency.max_us);
println!("avg: {} μs", latency.avg_us);

// Check if meeting target (p50 < 1ms)
if latency.meets_target() {
    println!("Latency target met!");
}
```

### Cold Storage Stats

```rust
let cold_stats = historical.tiered_storage().unwrap().cold_stats();

println!("Node versions stored: {}", cold_stats.node_versions_stored);
println!("Edge versions stored: {}", cold_stats.edge_versions_stored);
println!("Bytes written (raw): {}", cold_stats.bytes_written_raw);
println!("Bytes written (compressed): {}", cold_stats.bytes_written_compressed);
println!("Compression ratio: {:.2}x",
    cold_stats.bytes_written_raw as f64 / cold_stats.bytes_written_compressed as f64);
```

## Compression

A database compresses its sorted files with Zstd, many versions together. A
`RedbColdStorage` compresses each version alone and has a choice:

| Algorithm | Ratio | Speed | Use Case |
|-----------|-------|-------|----------|
| Zstd (level 3) | 3-5x | Medium | Default, best overall |
| Zstd (level 10+) | 4-6x | Slow | Archive, disk-constrained |
| LZ4 | 2-3x | Fast | High write throughput |
| None | 1x | Fastest | SSD with spare capacity |

## Troubleshooting

**Memory does not go down.**

1. Look at `db.history_flush_stats()`. No `versions_moved` and no `last_error`
   means that no version is old enough. Lower `migration_age_threshold` or
   `max_hot_versions`, or call `flush_history()`.
2. Look at the layout. New nodes instead of new versions leave nothing to move.
3. The process can keep freed memory. Look at `versions_in_memory` in the
   report, or at the resident size after a restart.
4. After an upgrade, close the database and open it two times (see
   [Memory after a restart](#memory-after-a-restart)).

**Reads of the past are slow.** The first read of a version on disk takes a disk
read. If your queries often go back one day, keep one day in memory with
`migration_age_threshold`.

**"cannot flush history: cold storage is off".** Set `enable_cold_storage` and
`cold_storage_path`, and open the database again.

**The open fails and names the directory that ends in `.sorted`.** The text file
is there, and the directory is not. Put the directory back from where it was moved
to, or restore a backup. The database does not start with an empty history.

## See Also

- [ADR-0089: Old History Moves From Memory to the Cold Tier](../adr/0089-history-flush-to-cold-tier.md)
- [ADR-0013: Tiered Storage Architecture](../adr/0013-tiered-storage-architecture.md)
- [Index Persistence Guide](index-persistence-guide.md)
- [Configuration Reference](../CONFIGURATION.md)
