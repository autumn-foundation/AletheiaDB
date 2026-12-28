//! Sharded vector index for managing large vector collections.
//!
//! This module provides a sharded implementation of the `VectorIndex` trait,
//! distributing vectors across multiple underlying HNSW indexes for scalability.
//!
//! # Overview
//!
//! The `ShardedVectorIndex` partitions vectors across multiple shards using
//! consistent hashing on NodeId. This enables:
//!
//! - **Horizontal scalability**: Handle larger datasets by adding more shards
//! - **Parallel search**: Query all shards concurrently and merge results
//! - **Memory distribution**: Spread memory usage across shards
//!
//! # Sharding Strategy
//!
//! Vectors are assigned to shards using hash-based partitioning:
//!
//! ```text
//! shard_index = hash(node_id) % num_shards
//! ```
//!
//! This provides even distribution regardless of NodeId patterns.
//!
//! # Important: Fixed Shard Count
//!
//! The number of shards is **fixed at construction time** and cannot be changed
//! dynamically. This is because hash-based routing depends on the modulo of the
//! shard count - changing it would cause existing vectors to be routed to wrong
//! shards on lookup.
//!
//! To scale to more shards, create a new index with the desired count and
//! migrate data.
//!
//! # Performance Characteristics
//!
//! - **Add operation**: Same as single HNSW (~1-10µs per vector)
//! - **Search operation**: Parallel search across shards, merge top-k results
//! - **Memory**: Distributed across shards, ~(dimensions + M) * 4 bytes per vector
//!
//! # Examples
//!
//! ```rust,no_run
//! use aletheiadb::index::vector::sharded::{ShardedVectorIndex, ShardedVectorConfig, ShardingStrategy};
//! use aletheiadb::index::vector::{HnswConfig, DistanceMetric, VectorIndex};
//! use aletheiadb::core::id::NodeId;
//!
//! # fn example() -> aletheiadb::core::error::Result<()> {
//! // Create a sharded index with 4 shards
//! let config = ShardedVectorConfig::new(4)
//!     .with_hnsw_config(HnswConfig::new(384, DistanceMetric::Cosine))
//!     .with_strategy(ShardingStrategy::HashBased);
//!
//! let index = ShardedVectorIndex::new(config)?;
//!
//! // Add vectors - automatically routed to appropriate shard
//! let node1 = NodeId::new(1).unwrap();
//! let embedding1 = vec![0.1f32; 384];
//! index.add(node1, &embedding1)?;
//!
//! // Search across all shards
//! let query = vec![0.15f32; 384];
//! let results = index.search(&query, 10)?;
//! # Ok(())
//! # }
//! ```
//!
//! # Thread Safety
//!
//! `ShardedVectorIndex` is fully thread-safe:
//! - Multiple threads can add vectors simultaneously
//! - Multiple threads can search simultaneously
//! - Searches can run concurrently with additions

use crate::core::error::{Error, Result, VectorError};
use crate::core::id::NodeId;
use crate::core::vector::validate_vector;
use crate::index::vector::{
    DistanceMetric, HnswConfig, HnswIndex, Quantization, VectorIndex, merge_top_k_results,
};
use rayon::prelude::*;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

/// Maximum number of results that can be requested in a search.
///
/// This prevents DoS attacks via excessive memory allocation.
const MAX_K: usize = 100_000;

/// Default number of shards.
const DEFAULT_NUM_SHARDS: usize = 4;

/// Strategy for assigning vectors to shards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShardingStrategy {
    /// Hash-based partitioning: shard = hash(node_id) % num_shards
    /// Provides even distribution regardless of NodeId patterns.
    #[default]
    HashBased,
    /// Range-based partitioning: divides the u64 ID space evenly across shards.
    /// Better for range queries but may have uneven distribution if IDs are clustered.
    RangeBased,
}

/// Statistics for the sharded index.
///
/// `ShardStats` details the distribution of vectors across all shards within a
/// [`ShardedVectorIndex`]. It computes the `imbalance_ratio` which is critical
/// for determining if a rebalance operation is necessary.
///
/// # Examples
///
/// ```rust
/// # #[cfg(feature = "semantic-search")]
/// # fn main() {
/// use aletheiadb::index::vector::sharded::ShardStats;
///
/// let stats = ShardStats {
///     shard_sizes: vec![100, 150, 120, 90],
///     total_vectors: 460,
///     imbalance_ratio: 1.66,
/// };
/// # }
/// # #[cfg(not(feature = "semantic-search"))]
/// # fn main() {}
/// ```
#[derive(Debug, Default, Clone)]
pub struct ShardStats {
    /// Number of vectors in each shard.
    pub shard_sizes: Vec<usize>,
    /// Total number of vectors.
    pub total_vectors: usize,
    /// Imbalance ratio (max/min shard size, 1.0 = perfectly balanced).
    pub imbalance_ratio: f64,
}

/// Configuration for rebalancing shards.
///
/// The `RebalanceConfig` sets thresholds and limits for the rebalancing process
/// inside a [`ShardedVectorIndex`]. It determines when the index is considered
/// unbalanced and how aggressively it should attempt to fix the distribution.
///
/// # Examples
///
/// ```rust
/// # #[cfg(feature = "semantic-search")]
/// # fn main() {
/// use aletheiadb::index::vector::sharded::RebalanceConfig;
///
/// let config = RebalanceConfig::new()
///     .with_imbalance_threshold(1.5)
///     .with_batch_size(2000);
/// # }
/// # #[cfg(not(feature = "semantic-search"))]
/// # fn main() {}
/// ```
#[derive(Debug, Clone)]
pub struct RebalanceConfig {
    /// Trigger rebalancing when imbalance ratio exceeds this threshold.
    pub imbalance_threshold: f64,
    /// Maximum vectors to move in a single rebalance operation.
    pub batch_size: usize,
}

impl Default for RebalanceConfig {
    fn default() -> Self {
        Self {
            imbalance_threshold: 2.0, // Rebalance when max shard is 2x min shard
            batch_size: 1000,
        }
    }
}

impl RebalanceConfig {
    /// Create a new rebalance configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the imbalance threshold.
    pub fn with_imbalance_threshold(mut self, threshold: f64) -> Self {
        self.imbalance_threshold = threshold.max(1.0);
        self
    }

    /// Set the batch size.
    pub fn with_batch_size(mut self, size: usize) -> Self {
        self.batch_size = size.max(1);
        self
    }
}

/// Configuration for the sharded vector index.
///
/// `ShardedVectorConfig` dictates the architecture of a [`ShardedVectorIndex`],
/// configuring the number of shards, the underlying `HnswConfig` for each shard,
/// and the [`ShardingStrategy`] used to route vectors.
///
/// # Examples
///
/// ```rust
/// # #[cfg(feature = "semantic-search")]
/// # fn main() {
/// use aletheiadb::index::vector::sharded::{ShardedVectorConfig, ShardingStrategy};
/// use aletheiadb::index::vector::{HnswConfig, DistanceMetric};
///
/// let hnsw_cfg = HnswConfig::new(384, DistanceMetric::Cosine);
/// let config = ShardedVectorConfig::new(4)
///     .with_strategy(ShardingStrategy::HashBased)
///     .with_hnsw_config(hnsw_cfg);
/// # }
/// # #[cfg(not(feature = "semantic-search"))]
/// # fn main() {}
/// ```
#[derive(Debug, Clone)]
pub struct ShardedVectorConfig {
    /// Number of shards.
    pub num_shards: usize,
    /// Strategy for assigning vectors to shards.
    pub strategy: ShardingStrategy,
    /// Configuration for each HNSW shard.
    pub hnsw_config: HnswConfig,
    /// Configuration for rebalancing.
    pub rebalance_config: RebalanceConfig,
}

impl ShardedVectorConfig {
    /// Create a new configuration with the specified number of shards.
    pub fn new(num_shards: usize) -> Self {
        Self {
            num_shards: num_shards.max(1),
            strategy: ShardingStrategy::default(),
            hnsw_config: HnswConfig::default(),
            rebalance_config: RebalanceConfig::default(),
        }
    }

    /// Set the sharding strategy.
    pub fn with_strategy(mut self, strategy: ShardingStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// Set the HNSW configuration for shards.
    pub fn with_hnsw_config(mut self, config: HnswConfig) -> Self {
        self.hnsw_config = config;
        self
    }

    /// Set the rebalance configuration.
    pub fn with_rebalance_config(mut self, config: RebalanceConfig) -> Self {
        self.rebalance_config = config;
        self
    }
}

impl Default for ShardedVectorConfig {
    fn default() -> Self {
        Self::new(DEFAULT_NUM_SHARDS)
    }
}

/// A sharded vector index distributing vectors across multiple HNSW indexes.
///
/// This structure provides horizontal scalability by partitioning vectors
/// across multiple shards and coordinating search operations.
///
/// See [`ShardedVectorConfig`] for initialization options and [`ShardingStrategy`]
/// for details on vector distribution.
///
/// # Fixed Shard Count
///
/// The number of shards is fixed at construction time. This is because the
/// routing algorithm (hash % num_shards) depends on a consistent shard count.
/// Changing it would cause existing vectors to be routed to wrong shards.
///
/// # Examples
///
/// ```rust
/// # #[cfg(feature = "semantic-search")]
/// # fn main() -> aletheiadb::core::error::Result<()> {
/// use aletheiadb::index::vector::sharded::{ShardedVectorIndex, ShardedVectorConfig, ShardingStrategy};
/// use aletheiadb::index::vector::{HnswConfig, DistanceMetric, VectorIndex};
/// use aletheiadb::core::id::NodeId;
///
/// let config = ShardedVectorConfig::new(4)
///     .with_hnsw_config(HnswConfig::new(384, DistanceMetric::Cosine));
///
/// let index = ShardedVectorIndex::new(config)?;
///
/// let node = NodeId::new(1).unwrap();
/// let embedding = vec![0.1f32; 384];
/// index.add(node, &embedding)?;
///
/// assert_eq!(index.len(), 1);
/// # Ok(())
/// # }
/// # #[cfg(not(feature = "semantic-search"))]
/// # fn main() {}
/// ```
pub struct ShardedVectorIndex {
    /// Configuration for this index.
    config: ShardedVectorConfig,
    /// The underlying HNSW shards.
    shards: Vec<Arc<HnswIndex>>,
}

impl ShardedVectorIndex {
    /// Creates a new sharded vector index.
    ///
    /// # Arguments
    ///
    /// * `config` - Configuration for the sharded index
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `num_shards` is 0 (will be clamped to 1)
    /// - HNSW configuration is invalid
    pub fn new(config: ShardedVectorConfig) -> Result<Self> {
        // Validate dimensions
        if config.hnsw_config.dimensions == 0 {
            return Err(Error::Vector(VectorError::InvalidVector {
                reason: "dimensions must be > 0".to_string(),
            }));
        }

        // Ensure num_shards is at least 1
        let num_shards = config.num_shards.max(1);

        // Create shards
        let mut shards = Vec::with_capacity(num_shards);
        for _ in 0..num_shards {
            let shard = HnswIndex::new(config.hnsw_config.clone())?;
            shards.push(Arc::new(shard));
        }

        Ok(Self { config, shards })
    }

    /// Creates a new sharded index with default configuration.
    ///
    /// # Arguments
    ///
    /// * `dimensions` - Vector dimensionality
    /// * `metric` - Distance metric
    /// * `num_shards` - Number of shards
    pub fn with_defaults(
        dimensions: usize,
        metric: DistanceMetric,
        num_shards: usize,
    ) -> Result<Self> {
        let hnsw_config = HnswConfig::new(dimensions, metric);
        let config = ShardedVectorConfig::new(num_shards).with_hnsw_config(hnsw_config);
        Self::new(config)
    }

    /// Returns the number of shards.
    pub fn num_shards(&self) -> usize {
        self.shards.len()
    }

    /// Returns the sharding strategy.
    pub fn strategy(&self) -> ShardingStrategy {
        self.config.strategy
    }

    /// Returns the configuration.
    pub fn config(&self) -> &ShardedVectorConfig {
        &self.config
    }

    /// Returns statistics about shard distribution.
    pub fn stats(&self) -> ShardStats {
        let shard_sizes: Vec<usize> = self.shards.iter().map(|s| s.len()).collect();
        let total_vectors: usize = shard_sizes.iter().sum();

        let min_size = shard_sizes.iter().min().copied().unwrap_or(0);
        let max_size = shard_sizes.iter().max().copied().unwrap_or(0);

        let imbalance_ratio = if min_size > 0 {
            max_size as f64 / min_size as f64
        } else if max_size > 0 {
            f64::INFINITY
        } else {
            1.0
        };

        ShardStats {
            shard_sizes,
            total_vectors,
            imbalance_ratio,
        }
    }

    /// Returns the shard index for a given NodeId.
    ///
    /// The routing is deterministic: the same NodeId always maps to the same shard.
    fn shard_for_id(&self, id: NodeId) -> usize {
        // num_shards is always >= 1 due to clamping in constructor
        debug_assert!(!self.shards.is_empty(), "shards cannot be empty");
        let num_shards = self.shards.len();

        match self.config.strategy {
            ShardingStrategy::HashBased => {
                let mut hasher = DefaultHasher::new();
                id.as_u64().hash(&mut hasher);
                (hasher.finish() as usize) % num_shards
            }
            ShardingStrategy::RangeBased => {
                // Divide the u64 ID space evenly across shards using u128 to avoid overflow
                // This maps [0, u64::MAX] proportionally to [0, num_shards)
                let num_shards_128 = num_shards as u128;
                let id_128 = id.as_u64() as u128;
                // We use (u64::MAX as u128 + 1) to represent the full range size
                let shard = ((id_128 * num_shards_128) / (u64::MAX as u128 + 1)) as usize;
                // Clamp to valid range to handle edge case where id=u64::MAX
                shard.min(num_shards - 1)
            }
        }
    }

    /// Get a reference to a specific shard.
    pub fn get_shard(&self, index: usize) -> Option<&Arc<HnswIndex>> {
        self.shards.get(index)
    }

    /// Check if rebalancing is needed based on current imbalance.
    pub fn needs_rebalancing(&self) -> bool {
        let stats = self.stats();
        stats.imbalance_ratio > self.config.rebalance_config.imbalance_threshold
    }

    /// Estimate the number of vectors that would need to move to rebalance shards.
    ///
    /// # Current Limitation
    ///
    /// This method only **estimates** how many vectors would need to move
    /// to achieve balance. It does **not** actually move any vectors because the
    /// underlying HNSW index doesn't support efficient iteration over stored vectors.
    ///
    /// A full rebalancing implementation would require:
    /// - Maintaining a separate vector storage (id -> vector mapping)
    /// - Using the index persistence format to extract vectors
    /// - Or implementing an iterator API in the HNSW index
    ///
    /// # Returns
    ///
    /// The estimated number of vectors that would need to move (capped by batch_size).
    /// Returns 0 if the index is already balanced below the threshold.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use aletheiadb::index::vector::sharded::ShardedVectorIndex;
    /// # use aletheiadb::index::vector::DistanceMetric;
    /// # fn example() -> aletheiadb::core::error::Result<()> {
    /// let index = ShardedVectorIndex::with_defaults(128, DistanceMetric::Cosine, 4)?;
    /// // ... add vectors ...
    /// let vectors_to_move = index.estimate_rebalance_cost()?;
    /// println!("Would need to move {} vectors to rebalance", vectors_to_move);
    /// # Ok(())
    /// # }
    /// ```
    pub fn estimate_rebalance_cost(&self) -> Result<usize> {
        // num_shards is always >= 1 due to clamping in constructor
        debug_assert!(!self.shards.is_empty(), "shards cannot be empty");

        let stats = self.stats();
        if stats.imbalance_ratio <= self.config.rebalance_config.imbalance_threshold {
            return Ok(0);
        }

        // Calculate target size for each shard
        let target_size = stats.total_vectors / self.shards.len();
        let mut vectors_to_move = 0;

        // Count how many vectors would need to move from overloaded shards
        for size in &stats.shard_sizes {
            if *size > target_size {
                vectors_to_move += size - target_size;
            }
        }

        // Cap at batch size
        vectors_to_move = vectors_to_move.min(self.config.rebalance_config.batch_size);

        Ok(vectors_to_move)
    }

    /// Returns the total memory usage across all shards.
    pub fn total_memory_usage(&self) -> usize {
        self.shards.iter().map(|s| s.memory_usage()).sum()
    }

    /// Load a sharded index from disk.
    ///
    /// # Arguments
    ///
    /// * `path` - Base path used when saving (shards are at path.shard_N.usearch)
    /// * `config` - Configuration matching the saved index
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Any shard file cannot be loaded
    /// - The configuration doesn't match the saved index
    /// - The path contains invalid characters or path traversal attempts
    pub fn load(path: &Path, config: ShardedVectorConfig) -> Result<Self> {
        // Validate path to prevent path traversal attacks
        Self::validate_path(path)?;

        let mut shards = Vec::with_capacity(config.num_shards);

        for i in 0..config.num_shards {
            let mut shard_path = Self::shard_path(path, i)?;
            // A release before 0.7 named the file with no `.usearch`.
            let old_path = shard_path.with_extension("");
            if !shard_path.exists() && old_path.exists() {
                shard_path = old_path;
            }
            let shard = HnswIndex::load(&shard_path, config.hnsw_config.clone())?;
            // The mappings of an old save can be those of another shard.
            shard.check_mapped()?;
            shards.push(Arc::new(shard));
        }

        Ok(Self { config, shards })
    }

    /// Validate a path for security concerns.
    fn validate_path(path: &Path) -> Result<()> {
        // Check for path traversal attempts
        let path_str = path.to_string_lossy();
        if path_str.contains("..") {
            return Err(Error::Vector(VectorError::IndexError(
                "Path contains invalid traversal characters (..)".to_string(),
            )));
        }

        // Ensure the path has a valid file name
        if path.file_name().is_none() {
            return Err(Error::Vector(VectorError::IndexError(
                "Path must have a valid file name".to_string(),
            )));
        }

        Ok(())
    }

    /// Generate the path for a specific shard.
    ///
    /// [`HnswIndex`] puts its mappings beside the file and replaces the
    /// extension. So the name ends in `.usearch`. With `.shard_N` as the
    /// extension, each shard wrote the same mappings file over the last one.
    fn shard_path(base_path: &Path, shard_index: usize) -> Result<std::path::PathBuf> {
        let file_name = base_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                Error::Vector(VectorError::IndexError(
                    "Path must have a valid UTF-8 file name".to_string(),
                ))
            })?;

        Ok(base_path.with_file_name(format!("{file_name}.shard_{shard_index}.usearch")))
    }

    /// Merge search results from multiple shards using a min-heap for efficiency.
    fn merge_results(shard_results: Vec<Vec<(NodeId, f32)>>, k: usize) -> Vec<(NodeId, f32)> {
        merge_top_k_results(shard_results, k)
    }
}

impl VectorIndex for ShardedVectorIndex {
    fn add(&self, id: NodeId, vector: &[f32]) -> Result<()> {
        // Validate vector
        validate_vector(vector)?;

        // Check dimensions match
        if vector.len() != self.config.hnsw_config.dimensions {
            return Err(Error::Vector(VectorError::DimensionMismatch {
                expected: self.config.hnsw_config.dimensions,
                actual: vector.len(),
            }));
        }

        // Route to appropriate shard
        let shard_idx = self.shard_for_id(id);
        self.shards[shard_idx].add(id, vector)
    }

    fn remove(&self, id: NodeId) -> Result<()> {
        // Route to appropriate shard
        let shard_idx = self.shard_for_id(id);
        self.shards[shard_idx].remove(id)
    }

    fn search(&self, query: &[f32], k: usize) -> Result<Vec<(NodeId, f32)>> {
        // Validate query vector
        validate_vector(query)?;

        // Check dimensions match
        if query.len() != self.config.hnsw_config.dimensions {
            return Err(Error::Vector(VectorError::DimensionMismatch {
                expected: self.config.hnsw_config.dimensions,
                actual: query.len(),
            }));
        }

        // Cap k to prevent DoS
        let k_capped = k.min(MAX_K);

        // Search all shards in parallel using rayon
        let shard_results: Result<Vec<Vec<(NodeId, f32)>>> = self
            .shards
            .par_iter()
            .filter(|shard| !shard.is_empty())
            .map(|shard| shard.search(query, k_capped))
            .collect();

        let shard_results = shard_results?;

        // Merge results using efficient heap-based algorithm
        Ok(Self::merge_results(shard_results, k_capped))
    }

    fn search_with_filter<F>(
        &self,
        query: &[f32],
        k: usize,
        predicate: F,
    ) -> Result<Vec<(NodeId, f32)>>
    where
        F: Fn(&NodeId) -> bool + Send + Sync,
    {
        // Validate query vector
        validate_vector(query)?;

        if query.len() != self.config.hnsw_config.dimensions {
            return Err(Error::Vector(VectorError::DimensionMismatch {
                expected: self.config.hnsw_config.dimensions,
                actual: query.len(),
            }));
        }

        let k_capped = k.min(MAX_K);

        // Search all shards in parallel with filter
        let shard_results: Result<Vec<Vec<(NodeId, f32)>>> = self
            .shards
            .par_iter()
            .filter(|shard| !shard.is_empty())
            .map(|shard| shard.search_with_filter(query, k_capped, &predicate))
            .collect();

        let shard_results = shard_results?;

        // Merge results using efficient heap-based algorithm
        Ok(Self::merge_results(shard_results, k_capped))
    }

    fn len(&self) -> usize {
        self.shards.iter().map(|s| s.len()).sum()
    }

    fn dimensions(&self) -> usize {
        self.config.hnsw_config.dimensions
    }

    fn distance_metric(&self) -> DistanceMetric {
        self.config.hnsw_config.metric
    }

    fn add_batch(&self, items: &[(NodeId, Vec<f32>)]) -> Result<()> {
        // Optimization: Use add_batch_ref to avoid cloning vectors
        // We create references to the vectors in the input items
        let refs: Vec<(NodeId, &[f32])> = items
            .iter()
            .map(|(id, vec)| (*id, vec.as_slice()))
            .collect();

        self.add_batch_ref(&refs)
    }

    fn add_batch_ref(&self, items: &[(NodeId, &[f32])]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }

        // Group item indices by shard first
        // Pre-allocate to avoid resizing: assume uniform distribution
        // Safety: constructor clamps num_shards >= 1, but checked_div protects against potential future bugs
        let capacity = items
            .len()
            .checked_div(self.shards.len())
            .unwrap_or(items.len())
            + 1;
        let mut shard_indices: Vec<Vec<usize>> = (0..self.shards.len())
            .map(|_| Vec::with_capacity(capacity))
            .collect();

        for (idx, (id, _)) in items.iter().enumerate() {
            let shard_idx = self.shard_for_id(*id);
            shard_indices[shard_idx].push(idx);
        }

        // Add to each shard
        for (shard_idx, indices) in shard_indices.into_iter().enumerate() {
            if !indices.is_empty() {
                let shard_items: Vec<(NodeId, &[f32])> = indices
                    .iter()
                    .map(|&idx| (items[idx].0, items[idx].1))
                    .collect();
                self.shards[shard_idx].add_batch_ref(&shard_items)?;
            }
        }

        Ok(())
    }

    fn remove_batch(&self, ids: &[NodeId]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }

        // Group IDs by shard
        // Pre-allocate to avoid resizing: assume uniform distribution
        // Safety: constructor clamps num_shards >= 1, but checked_div protects against potential future bugs
        let capacity = ids
            .len()
            .checked_div(self.shards.len())
            .unwrap_or(ids.len())
            + 1;
        let mut shard_ids: Vec<Vec<NodeId>> = (0..self.shards.len())
            .map(|_| Vec::with_capacity(capacity))
            .collect();

        for id in ids {
            let shard_idx = self.shard_for_id(*id);
            shard_ids[shard_idx].push(*id);
        }

        // Remove from each shard
        for (shard_idx, ids) in shard_ids.into_iter().enumerate() {
            if !ids.is_empty() {
                self.shards[shard_idx].remove_batch(&ids)?;
            }
        }

        Ok(())
    }

    fn save(&self, path: &Path) -> Result<()> {
        // Validate path for security
        Self::validate_path(path)?;

        // Save each shard to a separate file
        for (i, shard) in self.shards.iter().enumerate() {
            let shard_path = Self::shard_path(path, i)?;
            shard.save(&shard_path)?;
        }
        Ok(())
    }

    fn memory_usage(&self) -> usize {
        self.total_memory_usage()
    }

    fn quantization(&self) -> Quantization {
        self.config.hnsw_config.quantization
    }

    fn compact(&self) -> Result<()> {
        for shard in &self.shards {
            shard.compact()?;
        }
        Ok(())
    }
}

// Note: ShardedVectorIndex automatically implements Send + Sync because:
// - `config`: ShardedVectorConfig is Send + Sync (contains only Send + Sync types)
// - `shards`: Vec<Arc<HnswIndex>> - HnswIndex manually implements Send + Sync

#[cfg(test)]
mod tests;
