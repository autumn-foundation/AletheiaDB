//! Storage subsystem for graph data.
//!
//! This module contains storage engines for both current and historical data:
//! - Current storage: Optimized for fast current-state queries (hot path)
//! - Historical storage: Anchor+delta compression for temporal queries
//! - Cold storage: Disk-based tiered storage for historical versions
//! - Tiered storage: Transparent hot/warm/cold data access
//! - Version management: Version chain structures and compression
//! - WAL: Write-ahead log for durability and crash recovery
//! - Checkpoint: Full state snapshots via index persistence
//! - Sharding: Horizontal scaling via domain-based partitioning (ADR-0014)

#[cfg(not(target_arch = "wasm32"))]
pub mod backup;
#[cfg(not(target_arch = "wasm32"))]
pub mod checkpoint;
/// Crash-safe durable file write primitives (temp → fsync → rename → dir fsync).
pub(crate) mod durable_write;
// Only reached from the (gated) tiered cold-storage tier.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod cold_change_directory;
#[cfg(not(target_arch = "wasm32"))]
pub mod cold_store;
// Only reached from the (gated) cold-storage / index-persistence tiers, which
// use zstd — unavailable on wasm32.
#[cfg(not(target_arch = "wasm32"))]
pub mod compression;
pub mod current;
/// The single-writer lock on a database's directories (Issue #4030).
pub(crate) mod dir_lock;
pub mod historical;
pub mod index_persistence;
#[cfg(not(target_arch = "wasm32"))]
pub mod migration;
#[cfg(not(target_arch = "wasm32"))]
pub mod redb_cold_storage;
/// Asynchronous replication engine (Issue #3355, Slice B): pull-based WAL
/// shipping feed/source/applier. Native-only, like the `backup`/`pitr`
/// durability features it is built on (bootstrap-from-artifact, index
/// persistence at an explicit LSN).
#[cfg(not(target_arch = "wasm32"))]
pub mod replication;
pub mod sharding;
pub mod snapshot;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod sorted_files;
#[cfg(not(target_arch = "wasm32"))]
pub mod tiered_storage;
pub mod wal;
pub mod wal_reader;

// Re-export commonly used types
pub use crate::core::version;
pub use crate::core::version::{
    AnchorConfig, EdgeVersion, NodeVersion, PropertyDelta, VersionData,
};
#[cfg(not(target_arch = "wasm32"))]
pub use checkpoint::{
    CheckpointConfig as UnifiedCheckpointConfig, CheckpointManager, CheckpointStats,
};
pub use current::{CurrentStats, CurrentStorage, DEFAULT_MAX_VECTOR_PROPERTIES, VectorIndexInfo};
pub use historical::{CacheMetrics, HistoricalStats, HistoricalStorage};
#[cfg(not(target_arch = "wasm32"))]
pub use migration::{
    MigrationCallback, MigrationCandidate, MigrationPolicy, MigrationProgress, MigrationService,
    MigrationStats,
};
#[cfg(not(target_arch = "wasm32"))]
pub use redb_cold_storage::{
    AtomicColdStorageStats, ColdStorageConfig, ColdStorageStats, ColdTemporalExtentBounds,
    CompressionAlgorithm, RedbColdStorage, RedbConfig, decode_edge_version, decode_node_version,
    encode_edge_version, encode_node_version,
};
pub use snapshot::{CurrentStorageSnapshot, HistoricalStorageSnapshot};
#[cfg(not(target_arch = "wasm32"))]
pub use tiered_storage::{
    LatencyPercentiles, TieredStorage, TieredStorageConfig, TieredStorageMetrics,
};
pub use wal::{LSN, WalEntry, WalOperation};
pub use wal_reader::read_wal_entries;

/// Recovery logic for replaying WAL into storage.
pub(crate) mod recovery;
