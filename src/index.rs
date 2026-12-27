//! Indexing subsystem for fast queries.
//!
//! This module contains various index structures for efficient graph queries:
//! - Current indexes: For fast current-state queries (hot path)
//! - Adjacency indexes: CSR format for cache-friendly traversals
//! - Temporal indexes: B-Tree indexes for historical queries
//! - Vector indexes: Approximate nearest neighbor search for embeddings

pub mod adjacency;
pub mod adjacency_maintenance;
pub mod current;
pub mod incremental_adjacency;
pub mod ordered_property_index;
pub mod property_index;
pub mod temporal;
pub mod temporal_adjacency;
pub mod vector;

// Re-export commonly used types
pub use adjacency::{AdjacencyEntry, AdjacencyIndex};
pub use adjacency_maintenance::AdjacencyMaintenanceConfig;
pub use current::{AdjacencyIndexStats, CurrentIndexes, ExportedCsr, ExportedCsrPair};
pub use incremental_adjacency::{
    AdjacencyLayerStats, CompactionScheduler, FrozenAdjacencyView, IncrementalAdjacencyIndex,
    IncrementalConfig, Tombstone,
};
pub use ordered_property_index::ValueRange;
pub use property_index::{PropertyIndexInfo, PropertyIndexKind, ValueKey, value_key};
pub use temporal::{IndexTemporalExtent, TemporalIndexes};
pub use temporal_adjacency::{TemporalAdjacencyConfig, TemporalAdjacencyIndex};
pub use vector::{DistanceMetric, VectorIndex};
pub use vector::{HnswIndex, HnswIndexBuilder};
