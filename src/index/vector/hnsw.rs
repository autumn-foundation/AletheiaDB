//! HNSW (Hierarchical Navigable Small World) vector index implementation.
//!
//! This module provides a wrapper around the `usearch` library's HNSW index,
//! implementing the `VectorIndex` trait for approximate k-nearest neighbor search.

// The real HNSW implementation wraps the `usearch` C++ library, which cannot be
// compiled to `wasm32-unknown-unknown`. On wasm the type is replaced by an inert
// stub (see the bottom of this module) so the query engine still type-checks with
// vector search disabled (Phase 1 wasm profile — vector search is OFF).
#[cfg(not(target_arch = "wasm32"))]
use crate::core::error::{Error, Result, VectorError};
#[cfg(not(target_arch = "wasm32"))]
use crate::core::id::NodeId;
#[cfg(not(target_arch = "wasm32"))]
use crate::core::property::MAX_VECTOR_DIMENSIONS;
#[cfg(not(target_arch = "wasm32"))]
use crate::core::vector::validate_vector;
#[cfg(not(target_arch = "wasm32"))]
use crate::index::vector::{DistanceMetric, Quantization, StorageMode, VectorIndex};
#[cfg(not(target_arch = "wasm32"))]
use dashmap::DashMap;
#[cfg(not(target_arch = "wasm32"))]
use parking_lot::{Mutex, RwLock};
#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
#[cfg(not(target_arch = "wasm32"))]
use std::io::BufWriter;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use usearch::{Index, IndexOptions, MetricKind, ScalarKind, ffi::Matches};

/// HNSW configuration and builder.
pub mod config;
/// Search among a known set of nodes.
pub(crate) mod members;
/// Persistence logic for HNSW index.
/// The real (usearch-backed) HNSW index is native-only, so its persistence is too.
#[cfg(not(target_arch = "wasm32"))]
pub mod persistence;
/// Statistics for HNSW index.
pub mod stats;

#[cfg(test)]
mod tests;

pub use config::{HnswConfig, HnswIndexBuilder};
pub(crate) use members::Members;
#[cfg(not(target_arch = "wasm32"))]
use persistence::{load_mappings_with_integrity, verify_index_header, write_mappings_to_writer};
#[cfg(not(target_arch = "wasm32"))]
use stats::{IndexStats, MAX_SEARCH_ATTEMPTS};

// Thread-local flag to detect re-entrant modification attempts during filtered search.
#[cfg(not(target_arch = "wasm32"))]
std::thread_local! {
    pub(crate) static IN_FILTER_CALLBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
type TestRaceHook = fn(&HnswIndex, NodeId);

#[cfg(test)]
std::thread_local! {
    pub(crate) static TEST_RACE_HOOK: std::cell::Cell<Option<TestRaceHook>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) static TEST_SKIP_CAPACITY_CHECK: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// RAII guard that sets IN_FILTER_CALLBACK to true on creation and restores previous value on drop.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct FilterCallbackGuard {
    prev: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl FilterCallbackGuard {
    pub(crate) fn new() -> Self {
        let prev = IN_FILTER_CALLBACK.with(|flag| flag.replace(true));
        FilterCallbackGuard { prev }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for FilterCallbackGuard {
    fn drop(&mut self) {
        IN_FILTER_CALLBACK.with(|flag| flag.set(self.prev));
    }
}

/// Maximum number of results that can be requested in a search.
#[cfg(not(target_arch = "wasm32"))]
const MAX_K: usize = 100_000;

/// Maximum valid usearch key.
///
/// Keys above this cap are rejected both when allocating new keys (overflow
/// protection in `add`) and when restoring persisted mappings
/// (`restore_mapping`), so a corrupted `mappings.idx` containing a huge key
/// can never overflow `usearch_key + 1` or poison `next_key`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const MAX_VALID_KEY: u64 = u64::MAX - 1000;

/// Number of sharded locks for entry updates.
#[cfg(not(target_arch = "wasm32"))]
const NUM_ENTRY_LOCKS: usize = 64;

/// Convert our DistanceMetric to usearch's MetricKind
#[cfg(not(target_arch = "wasm32"))]
fn to_usearch_metric(metric: DistanceMetric) -> MetricKind {
    match metric {
        DistanceMetric::Cosine => MetricKind::Cos,
        DistanceMetric::Euclidean => MetricKind::L2sq,
        DistanceMetric::DotProduct => MetricKind::IP,
        DistanceMetric::Haversine => MetricKind::Haversine,
        DistanceMetric::Hamming => MetricKind::Hamming,
        DistanceMetric::Tanimoto => MetricKind::Tanimoto,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn to_usearch_index_metric(metric: DistanceMetric) -> MetricKind {
    match metric {
        DistanceMetric::Tanimoto => MetricKind::Cos,
        _ => to_usearch_metric(metric),
    }
}

/// Convert our Quantization to usearch's ScalarKind
#[cfg(not(target_arch = "wasm32"))]
fn to_usearch_scalar(quantization: Quantization) -> ScalarKind {
    match quantization {
        Quantization::F32 => ScalarKind::F32,
        Quantization::F16 => ScalarKind::F16,
        Quantization::I8 => ScalarKind::I8,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn validate_metric_quantization(config: &HnswConfig) -> Result<()> {
    if config.metric == DistanceMetric::Tanimoto && config.quantization != Quantization::F32 {
        return Err(Error::Vector(VectorError::InvalidVector {
            reason: format!(
                "Tanimoto metric requires F32 quantization because it uses an F32 callback \
                 distance (requested {:?})",
                config.quantization
            ),
        }));
    }

    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn tanimoto_distance(a: &[f32], b: &[f32]) -> f32 {
    let mut dot = 0.0f64;
    let mut norm_a = 0.0f64;
    let mut norm_b = 0.0f64;

    for (&left, &right) in a.iter().zip(b.iter()) {
        let left = f64::from(left);
        let right = f64::from(right);
        dot += left * right;
        norm_a += left * left;
        norm_b += right * right;
    }

    let denominator = norm_a + norm_b - dot;
    if denominator <= 0.0 {
        return 0.0;
    }

    let similarity = dot / denominator;
    if similarity.is_finite() {
        (1.0 - similarity.clamp(0.0, 1.0)) as f32
    } else {
        f32::MAX
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn install_runtime_metric(index: &mut Index, config: &HnswConfig) {
    if let Some(ref custom) = config.custom_metric {
        let dims = config.dimensions;
        let distance_fn = Arc::clone(&custom.distance_fn);
        let metric_wrapper = create_metric_wrapper(dims, distance_fn);
        index.change_metric(metric_wrapper);
    } else if config.metric == DistanceMetric::Tanimoto {
        let metric_wrapper = create_metric_wrapper(config.dimensions, Arc::new(tanimoto_distance));
        index.change_metric(metric_wrapper);
    }
}

/// Check if a usearch error is transient and should be retried.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn is_retryable_usearch_error(error_msg: &str) -> bool {
    error_msg.contains("No available threads to lock")
}

// Helper to create the metric wrapper
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn create_metric_wrapper<F>(
    dims: usize,
    distance_fn: Arc<F>,
) -> Box<dyn Fn(*const f32, *const f32) -> f32 + Send + Sync>
where
    F: Fn(&[f32], &[f32]) -> f32 + Send + Sync + 'static + ?Sized,
{
    Box::new(move |a: *const f32, b: *const f32| {
        if a.is_null() || b.is_null() {
            eprintln!("usearch passed null pointer to metric function - returning max distance");
            return f32::MAX;
        }

        let align_mask = std::mem::align_of::<f32>() - 1;
        if (a as usize) & align_mask != 0 || (b as usize) & align_mask != 0 {
            eprintln!(
                "usearch passed unaligned pointer to metric function (expected alignment {}) - returning max distance",
                std::mem::align_of::<f32>()
            );
            return f32::MAX;
        }

        // SAFETY: The code checks above that `a` and `b` are non-null and
        // aligned for `f32`. usearch guarantees that each points to `dims`
        // initialized `f32` values. These values stay valid for the whole call.
        let slice_a = unsafe { std::slice::from_raw_parts(a, dims) };
        // SAFETY: same as `slice_a`.
        let slice_b = unsafe { std::slice::from_raw_parts(b, dims) };

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            distance_fn(slice_a, slice_b)
        }));

        match result {
            Ok(val) => val,
            Err(_) => {
                eprintln!(
                    "Panic in custom metric function - returning max distance to avoid FFI UB"
                );
                f32::MAX
            }
        }
    })
}

/// HNSW vector index for approximate k-nearest neighbor search.
///
/// This struct wraps the `usearch` library's HNSW implementation, providing a thread-safe,
/// persistent, and highly optimized vector index. It manages the mapping between
/// AletheiaDB's `NodeId` and the internal integer keys used by HNSW.
///
/// # Concurrency
///
/// The index uses a hybrid locking strategy to maximize concurrency:
/// - **Read path (`search`)**: Uses shared read locks (`RwLock::read`) on the inner index.
///   Multiple threads can search concurrently.
/// - **Write path (`add`, `remove`)**: Uses fine-grained sharded locks (`entry_locks`) to
///   serialize updates to the same node, preventing race conditions. The inner index lock
///   is upgraded to write only when necessary (e.g., resizing capacity).
/// - **Persistence (`save`)**: Acquires a global `save_lock` to ensure a consistent snapshot
///   of both the index structure and the ID mappings.
///
/// # Persistence
///
/// The index supports two persistence modes:
/// 1. **In-Memory**: Fast, ephemeral updates. Can be saved to disk via `save()`.
/// 2. **Memory-Mapped**: Zero-copy loading from disk for instant startup. Read-only.
#[cfg(not(target_arch = "wasm32"))]
pub struct HnswIndex {
    /// Underlying usearch index (C++ wrapper).
    /// Protected by RwLock for thread safety.
    pub(crate) inner: Arc<RwLock<Index>>,
    /// Configuration used to create this index.
    pub(crate) config: HnswConfig,
    /// ID mapping: NodeId -> usearch key (u64).
    /// DashMap allows concurrent lock-free reads and sharded writes.
    pub(crate) id_mapping: Arc<DashMap<NodeId, u64>>,
    /// Reverse mapping: usearch key -> NodeId.
    /// Used to reconstruct NodeIds from search results.
    pub(crate) reverse_mapping: Arc<DashMap<u64, NodeId>>,
    /// Next available internal key.
    /// Monotonically increasing counter for assigning unique keys to new vectors.
    pub(crate) next_key: AtomicU64,
    /// Runtime statistics (searches, adds, retries).
    pub(crate) stats: Arc<IndexStats>,
    /// Maximum k allowed in search queries (DoS protection).
    max_k: usize,
    /// Whether this index is memory-mapped (read-only).
    is_mmap: bool,
    /// Global lock to ensure consistency between index and mapping during save operations.
    /// Acquired in WRITE mode during save, READ mode during add/remove.
    save_lock: Arc<RwLock<()>>,
    /// Sharded locks to serialize updates to the same key/node.
    /// Prevents "lost update" races where two threads try to update the same vector simultaneously.
    entry_locks: Vec<Mutex<()>>,
}

// SAFETY: HnswIndex is safe to send between and share across threads.
//
// Why these manual impls are needed:
// usearch::Index wraps a C++ `index_dense_gt` object via raw pointers, which causes
// the compiler to conservatively refuse auto-deriving Send/Sync. However, the
// underlying C++ implementation is thread-safe:
//
// - usearch internally protects graph modifications with a per-node lock
//   (see usearch C++ source: `index_dense_gt::add`, `search`).
// - The usearch documentation explicitly states that concurrent readers and
//   writers are supported: https://unum-cloud.github.io/usearch/cpp/index.html
//
// Our wrapper adds a second synchronization layer on top for Rust safety:
// 1. `inner: Arc<RwLock<Index>>` - Our RwLock ensures Rust's aliasing rules are
//    upheld. Writes get exclusive access, reads get shared access. This is
//    intentionally redundant with usearch's internal locks so that the Rust
//    borrow checker can verify correctness at our API boundary.
// 2. `id_mapping: Arc<DashMap<NodeId, u64>>` - DashMap is explicitly Send+Sync.
// 3. `reverse_mapping: Arc<DashMap<u64, NodeId>>` - DashMap is explicitly Send+Sync.
// 4. `next_key: AtomicU64` - All atomics are Send+Sync.
// 5. `stats: Arc<IndexStats>` - Contains only AtomicU64 fields.
// 6. `config: HnswConfig` - Contains only Copy/Clone primitive types.
// 7. `max_k: usize`, `is_mmap: bool` - Immutable after construction.
//
// In practice, all HnswIndex instances in AletheiaDB are accessed through
// `Arc<RwLock<HnswIndex>>` (see VectorIndexManager), providing an additional
// synchronization barrier before any field is touched.
//
// References:
// - usearch thread safety docs: https://unum-cloud.github.io/usearch/cpp/index.html
// - usearch C++ uses per-node locks for graph modifications
// - Rust crate: https://crates.io/crates/usearch (version pinned in Cargo.toml)
// SAFETY: See the rationale above. Every field is `Send + Sync` except the
// usearch `Index`. The code reaches it only through `inner: RwLock`, and
// writes use the write guard. Many threads can read the `Index` at once.
// This is sound because usearch search is thread-safe.
unsafe impl Send for HnswIndex {}
// SAFETY: same as `Send` above.
unsafe impl Sync for HnswIndex {}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for HnswIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HnswIndex")
            .field("config", &self.config)
            .field("is_mmap", &self.is_mmap)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl HnswIndex {
    /// Internal constructor used by `HnswIndexBuilder`.
    ///
    /// Validates configuration and initializes the underlying `usearch` index.
    ///
    /// # Arguments
    ///
    /// * `config` - Validated HNSW configuration.
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - Dimensions, M, or ef_construction are out of valid ranges.
    /// - Custom metric is used with non-F32 quantization.
    /// - Failed to initialize or reserve capacity in the underlying index.
    pub(crate) fn new_internal(config: HnswConfig) -> Result<Self> {
        // Validate dimensions
        if config.dimensions == 0 {
            return Err(Error::Vector(VectorError::InvalidVector {
                reason: "dimensions must be > 0".to_string(),
            }));
        }
        if config.dimensions > MAX_VECTOR_DIMENSIONS {
            return Err(Error::Vector(VectorError::InvalidVector {
                reason: format!(
                    "dimensions {} exceeds maximum allowed {}",
                    config.dimensions, MAX_VECTOR_DIMENSIONS
                ),
            }));
        }

        // Validate M
        if config.m == 0 || config.m > 64 {
            return Err(Error::Vector(VectorError::InvalidVector {
                reason: format!("M must be in range [1, 64], got {}", config.m),
            }));
        }

        // Validate ef_construction
        if config.ef_construction < 10 || config.ef_construction > 4096 {
            return Err(Error::Vector(VectorError::InvalidVector {
                reason: format!(
                    "ef_construction must be in range [10, 4096], got {}",
                    config.ef_construction
                ),
            }));
        }

        // Validate ef_search
        if config.ef_search < 1 || config.ef_search > 4096 {
            return Err(Error::Vector(VectorError::InvalidVector {
                reason: format!(
                    "ef_search must be in range [1, 4096], got {}",
                    config.ef_search
                ),
            }));
        }

        if config.custom_metric.is_some() && config.quantization != Quantization::F32 {
            return Err(Error::Vector(VectorError::InvalidVector {
                reason: format!(
                    "Custom metrics are only supported with F32 quantization (requested {:?}). \
                     Using other quantization levels with custom metrics causes memory safety issues.",
                    config.quantization
                ),
            }));
        }

        validate_metric_quantization(&config)?;

        let options = IndexOptions {
            dimensions: config.dimensions,
            metric: to_usearch_index_metric(config.metric),
            quantization: to_usearch_scalar(config.quantization),
            connectivity: config.m,
            expansion_add: config.ef_construction,
            expansion_search: config.ef_search,
            multi: false,
        };

        let mut index = Index::new(&options).map_err(|e| {
            Error::Vector(VectorError::IndexError(format!(
                "Failed to create usearch index: {e}"
            )))
        })?;

        let capacity_to_reserve = if config.capacity > 0 {
            config.capacity
        } else {
            1024
        };
        index.reserve(capacity_to_reserve).map_err(|e| {
            Error::Vector(VectorError::IndexError(format!(
                "Failed to reserve capacity: {e}"
            )))
        })?;

        install_runtime_metric(&mut index, &config);

        if let StorageMode::MemoryMapped { ref path } = config.storage {
            index
                .save(path.to_str().ok_or_else(|| {
                    Error::Vector(VectorError::IndexError(
                        "Path contains invalid UTF-8".to_string(),
                    ))
                })?)
                .map_err(|e| {
                    Error::Vector(VectorError::IndexError(format!(
                        "Failed to create memory-mapped index: {e}"
                    )))
                })?;
            index
                .view(path.to_str().ok_or_else(|| {
                    Error::Vector(VectorError::IndexError(
                        "Path contains invalid UTF-8".to_string(),
                    ))
                })?)
                .map_err(|e| {
                    Error::Vector(VectorError::IndexError(format!(
                        "Failed to memory-map index: {e}"
                    )))
                })?;
        }

        Ok(HnswIndex {
            inner: Arc::new(RwLock::new(index)),
            config,
            id_mapping: Arc::new(DashMap::new()),
            reverse_mapping: Arc::new(DashMap::new()),
            next_key: AtomicU64::new(0),
            stats: Arc::new(IndexStats::default()),
            max_k: MAX_K,
            is_mmap: false,
            save_lock: Arc::new(RwLock::new(())),
            entry_locks: (0..NUM_ENTRY_LOCKS).map(|_| Mutex::new(())).collect(),
        })
    }

    /// Creates a new in-memory HNSW index from a configuration.
    ///
    /// This is a convenience wrapper around `HnswIndexBuilder`.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use aletheiadb::index::vector::{HnswIndex, HnswConfig, DistanceMetric};
    ///
    /// let config = HnswConfig::new(384, DistanceMetric::Cosine);
    /// let index = HnswIndex::new(config).unwrap();
    /// ```
    pub fn new(config: HnswConfig) -> Result<Self> {
        HnswIndexBuilder::from_config(&config).build()
    }

    /// Set the `ef_search` parameter (query-time search quality).
    ///
    /// Higher values increase recall (quality) but decrease search speed.
    /// Typical values are between `M` and `ef_construction`.
    ///
    /// # Thread Safety
    ///
    /// This operation acquires a read lock on the inner index, so it can be called
    /// concurrently with other searches, but acts as a dynamic configuration change.
    pub fn set_ef_search(&self, ef_search: usize) {
        let index = self.inner.read();
        index.change_expansion_search(ef_search);
    }

    /// Get the current `ef_search` parameter.
    pub fn get_ef_search(&self) -> usize {
        self.inner.read().expansion_search()
    }

    /// Get the configuration used to create this index.
    pub fn config(&self) -> HnswConfig {
        self.config.clone()
    }

    /// Get the `M` parameter (max connections per node).
    pub fn m(&self) -> usize {
        self.config.m
    }

    pub(crate) fn get_id_mappings(&self) -> Vec<(u64, u64)> {
        self.id_mapping
            .iter()
            .map(|entry| (entry.key().as_u64(), *entry.value()))
            .collect()
    }

    /// Restore a persisted `NodeId` <-> usearch key mapping (Issue #451).
    ///
    /// # Errors
    ///
    /// Returns an error if `usearch_key` exceeds [`MAX_VALID_KEY`]: such a
    /// key can only come from a corrupted or malicious `mappings.idx` (the
    /// key allocator in `add` never hands them out), and accepting it would
    /// overflow `usearch_key + 1` or poison `next_key` so every later insert
    /// fails with key-overflow protection.
    pub(crate) fn restore_mapping(
        &self,
        node_id: crate::core::id::NodeId,
        usearch_key: u64,
    ) -> Result<()> {
        if usearch_key > MAX_VALID_KEY {
            return Err(Error::Vector(VectorError::IndexError(format!(
                "Refusing to restore mapping for node {}: usearch key {} exceeds maximum valid key {}",
                node_id.as_u64(),
                usearch_key,
                MAX_VALID_KEY
            ))));
        }
        self.id_mapping.insert(node_id, usearch_key);
        self.reverse_mapping.insert(usearch_key, node_id);
        self.next_key.fetch_max(usearch_key + 1, Ordering::SeqCst);
        Ok(())
    }

    /// Load a persisted index from disk into memory.
    ///
    /// This loads the HNSW graph structure and vector data into RAM.
    /// For large indexes where RAM is limited, consider `open_mmap` instead.
    ///
    /// # Arguments
    ///
    /// * `path` - Path to the index file (e.g., `index.usearch`).
    /// * `config` - Configuration must match the persisted index (dimensions, metric).
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - File does not exist or is corrupted.
    /// - Dimensions in config do not match the file.
    /// - Associated mapping file (`.usearch.mappings`) is missing or invalid.
    pub fn load(path: &Path, config: HnswConfig) -> Result<Self> {
        if config.dimensions > MAX_VECTOR_DIMENSIONS {
            return Err(Error::Vector(VectorError::InvalidVector {
                reason: format!(
                    "dimensions {} exceeds maximum allowed {}",
                    config.dimensions, MAX_VECTOR_DIMENSIONS
                ),
            }));
        }

        if config.custom_metric.is_some() && config.quantization != Quantization::F32 {
            return Err(Error::Vector(VectorError::InvalidVector {
                reason: format!(
                    "Custom metrics are only supported with F32 quantization (requested {:?}). \
                     Using other quantization levels with custom metrics causes memory safety issues.",
                    config.quantization
                ),
            }));
        }

        validate_metric_quantization(&config)?;

        verify_index_header(path, config.dimensions, config.quantization)?;

        let options = IndexOptions {
            dimensions: config.dimensions,
            metric: to_usearch_index_metric(config.metric),
            quantization: to_usearch_scalar(config.quantization),
            connectivity: config.m,
            expansion_add: config.ef_construction,
            expansion_search: config.ef_search,
            multi: false,
        };

        let mut index = Index::new(&options).map_err(|e| {
            Error::Vector(VectorError::IndexError(format!(
                "Failed to create index for loading: {e}"
            )))
        })?;

        index
            .load(path.to_str().ok_or_else(|| {
                Error::Vector(VectorError::IndexError(
                    "Path contains invalid UTF-8".to_string(),
                ))
            })?)
            .map_err(|e| {
                Error::Vector(VectorError::IndexError(format!(
                    "Failed to load index: {e}"
                )))
            })?;

        if index.dimensions() != config.dimensions {
            return Err(Error::Vector(VectorError::IndexError(format!(
                "Index dimension mismatch: usearch index has {}, config has {}",
                index.dimensions(),
                config.dimensions
            ))));
        }

        install_runtime_metric(&mut index, &config);

        let mappings_path = path.with_extension("usearch.mappings");
        let (id_mapping, reverse_mapping, max_key, metadata) =
            load_mappings_with_integrity(&mappings_path)?;

        persistence::validate_metadata(metadata, &config)?;

        Ok(HnswIndex {
            inner: Arc::new(RwLock::new(index)),
            config,
            id_mapping: Arc::new(id_mapping),
            reverse_mapping: Arc::new(reverse_mapping),
            next_key: AtomicU64::new(max_key + 1),
            stats: Arc::new(IndexStats::default()),
            max_k: MAX_K,
            is_mmap: false,
            save_lock: Arc::new(RwLock::new(())),
            entry_locks: (0..NUM_ENTRY_LOCKS).map(|_| Mutex::new(())).collect(),
        })
    }

    /// Checks that the mappings name each vector of a loaded index.
    ///
    /// A save writes the usearch file, then the mappings. A process that dies
    /// between the two leaves vectors that no mapping names. The next key is
    /// then one that usearch holds, and usearch refuses it, so each later
    /// `add` can fail. Reuse of the key is no repair: a slot that gets another
    /// vector keeps its old links, and searches then miss vectors. Only a
    /// rebuild from the nodes is right.
    ///
    /// # Errors
    ///
    /// Returns an error when the index holds a vector that no mapping names.
    pub(crate) fn check_mapped(&self) -> Result<()> {
        let held = self.inner.read().size();
        let named = self.id_mapping.len();
        if held > named {
            return Err(Error::Vector(VectorError::IndexError(format!(
                "The index holds {held} vectors but its mappings name {named}: the last save did \
                 not end. Rebuild the index from the nodes"
            ))));
        }
        Ok(())
    }

    /// Open a memory-mapped index from disk (read-only).
    ///
    /// Memory mapping allows accessing indexes larger than available RAM by relying
    /// on the OS page cache. This mode is read-only; attempts to add/remove vectors
    /// will return an error.
    ///
    /// # Performance Note
    ///
    /// Cold queries may trigger disk I/O, causing latency spikes. Warm queries
    /// are comparable to in-memory performance.
    ///
    /// # Arguments
    ///
    /// * `path` - Path to the index file.
    ///
    /// # Errors
    ///
    /// Returns error if:
    /// - OS fails to map the file.
    /// - Index metadata (header) is invalid.
    pub fn open_mmap(path: &Path) -> Result<Self> {
        let mut index = Index::new(&IndexOptions::default()).map_err(|e| {
            Error::Vector(VectorError::IndexError(format!(
                "Failed to create index: {e}"
            )))
        })?;

        index
            .view(path.to_str().ok_or_else(|| {
                Error::Vector(VectorError::IndexError(
                    "Path contains invalid UTF-8".to_string(),
                ))
            })?)
            .map_err(|e| {
                Error::Vector(VectorError::IndexError(format!(
                    "Failed to memory-map index: {e}"
                )))
            })?;

        let dimensions = index.dimensions();
        let connectivity = index.connectivity();

        if dimensions > MAX_VECTOR_DIMENSIONS {
            return Err(Error::Vector(VectorError::InvalidVector {
                reason: format!(
                    "Memory-mapped index dimensions {dimensions} exceeds maximum allowed {MAX_VECTOR_DIMENSIONS}"
                ),
            }));
        }

        let mappings_path = path.with_extension("usearch.mappings");
        let (id_mapping, reverse_mapping, max_key, metadata) =
            load_mappings_with_integrity(&mappings_path)?;

        let (quantization, metric) = if let Some(meta) = metadata {
            if meta.dimensions != dimensions {
                return Err(Error::Vector(VectorError::IndexError(format!(
                    "Index dimension mismatch: usearch reported {}, metadata says {}",
                    dimensions, meta.dimensions
                ))));
            }
            (meta.quantization, meta.metric)
        } else {
            (Quantization::default(), DistanceMetric::Cosine)
        };

        verify_index_header(path, dimensions, quantization)?;
        let config = HnswConfig {
            dimensions,
            m: connectivity,
            quantization,
            metric,
            storage: StorageMode::MemoryMapped {
                path: path.to_path_buf(),
            },
            ..Default::default()
        };
        validate_metric_quantization(&config)?;
        install_runtime_metric(&mut index, &config);

        Ok(HnswIndex {
            inner: Arc::new(RwLock::new(index)),
            config,
            id_mapping: Arc::new(id_mapping),
            reverse_mapping: Arc::new(reverse_mapping),
            next_key: AtomicU64::new(max_key + 1),
            stats: Arc::new(IndexStats::default()),
            max_k: MAX_K,
            is_mmap: true,
            save_lock: Arc::new(RwLock::new(())),
            entry_locks: (0..NUM_ENTRY_LOCKS).map(|_| Mutex::new(())).collect(),
        })
    }

    /// Helper to execute potentially blocking operations.
    ///
    /// If running within a Tokio multi-threaded runtime, this offloads the
    /// operation to a blocking thread to avoid starving the async reactor.
    pub(crate) fn maybe_block_in_place<F, R>(&self, f: F) -> R
    where
        F: FnOnce() -> R,
    {
        #[cfg(any(feature = "tokio", feature = "embeddings"))]
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            #[allow(clippy::collapsible_if)]
            if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
                return tokio::task::block_in_place(f);
            }
        }
        f()
    }

    /// Helper to retry usearch operations on transient errors.
    pub(crate) fn retry_usearch<F, T, E>(&self, mut op: F, context: &str) -> Result<T>
    where
        F: FnMut() -> std::result::Result<T, E>,
        E: std::fmt::Display,
    {
        for attempt in 0..MAX_SEARCH_ATTEMPTS {
            match op() {
                Ok(val) => return Ok(val),
                Err(e) => {
                    let error_msg = e.to_string();
                    if is_retryable_usearch_error(&error_msg) && attempt + 1 < MAX_SEARCH_ATTEMPTS {
                        self.stats.search_retries.fetch_add(1, Ordering::Relaxed);
                        let delay_ms = 1u64 << attempt;
                        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                        continue;
                    }
                    if attempt > 0 {
                        self.stats
                            .search_retry_failures
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    return Err(Error::Vector(VectorError::IndexError(format!(
                        "{context}: {e}"
                    ))));
                }
            }
        }
        unreachable!("Retry loop should always return")
    }

    pub(crate) fn check_and_expand_capacity(&self, vectors_to_add: usize) -> Result<()> {
        #[cfg(test)]
        if TEST_SKIP_CAPACITY_CHECK.load(Ordering::Relaxed) {
            return Ok(());
        }

        const CAPACITY_PADDING: usize = 1024;

        let index = self.inner.read();
        if index.size() + vectors_to_add + CAPACITY_PADDING <= index.capacity() {
            return Ok(());
        }
        drop(index);

        let index = self.inner.write();
        if index.size() + vectors_to_add + CAPACITY_PADDING <= index.capacity() {
            return Ok(());
        }

        let new_capacity = (index.capacity() * 2).max(1024);
        self.retry_usearch(|| index.reserve(new_capacity), "Failed to expand capacity")?;

        Ok(())
    }

    /// [`search_with_filter`](VectorIndex::search_with_filter) for a caller that
    /// can also list the nodes the predicate accepts.
    ///
    /// A widening search for the nodes of a small set reads most of the index.
    /// So before each search this function compares its cost with the cost of a
    /// score for each of `members`, and takes the cheaper way.
    pub(crate) fn search_among<F>(
        &self,
        query: &[f32],
        k: usize,
        predicate: F,
        members: Option<Members<'_>>,
    ) -> Result<Vec<(NodeId, f32)>>
    where
        F: Fn(&NodeId) -> bool + Send + Sync,
    {
        if IN_FILTER_CALLBACK.with(|flag| flag.get()) {
            return Err(Error::Vector(VectorError::IndexError(
                "Cannot perform search_with_filter from within a search_with_filter callback. \
                 This prevents deadlocks when concurrent writers are pending."
                    .to_string(),
            )));
        }

        validate_vector(query)?;

        if query.len() != self.config.dimensions {
            return Err(Error::Vector(VectorError::DimensionMismatch {
                expected: self.config.dimensions,
                actual: query.len(),
            }));
        }

        let k_capped = k.min(self.max_k);
        if k_capped == 0 {
            return Ok(Vec::new());
        }

        let max_candidates = self.len().min(self.max_k);
        if max_candidates == 0 {
            return Ok(Vec::new());
        }

        self.maybe_block_in_place(|| {
            let mut candidate_k = k_capped.min(max_candidates);
            loop {
                if let Some(members) = &members
                    && self.scoring_is_cheaper(members.count, candidate_k, max_candidates)
                {
                    self.stats
                        .searches_performed
                        .fetch_add(1, Ordering::Relaxed);
                    return self.score_members(query, k_capped, &(members.ids)(), &predicate);
                }
                let filtered = {
                    let matches = self.retry_usearch(
                        || {
                            let index = self.inner.read();
                            index.search(query, candidate_k)
                        },
                        "Filtered search failed",
                    )?;
                    self.convert_matches_internal(matches, k_capped, |id| {
                        let _guard = FilterCallbackGuard::new();
                        predicate(&id)
                    })
                };

                if filtered.len() >= k_capped || candidate_k == max_candidates {
                    self.stats
                        .searches_performed
                        .fetch_add(1, Ordering::Relaxed);
                    return Ok(filtered);
                }

                let next_candidate_k = (candidate_k.saturating_mul(2)).min(max_candidates);
                if next_candidate_k == candidate_k {
                    self.stats
                        .searches_performed
                        .fetch_add(1, Ordering::Relaxed);
                    return Ok(filtered);
                }
                candidate_k = next_candidate_k;
            }
        })
    }

    pub(crate) fn save_internal(&self, path: &Path) -> Result<()> {
        let _save_guard = self.save_lock.write();
        let index = self.inner.read();

        let mappings: Vec<(NodeId, u64)> = self
            .id_mapping
            .iter()
            .map(|e| (*e.key(), *e.value()))
            .collect();
        let count = mappings.len();

        index
            .save(path.to_str().ok_or_else(|| {
                Error::Vector(VectorError::IndexError(
                    "Path contains invalid UTF-8".to_string(),
                ))
            })?)
            .map_err(|e| {
                Error::Vector(VectorError::IndexError(format!(
                    "Failed to save index: {e}"
                )))
            })?;
        drop(index);
        drop(_save_guard);

        let mappings_path = path.with_extension("usearch.mappings");
        let file = File::create(&mappings_path).map_err(|e| {
            Error::Vector(VectorError::IndexError(format!(
                "Failed to create mappings file: {e}"
            )))
        })?;
        let mut writer = BufWriter::new(file);

        write_mappings_to_writer(&mut writer, mappings.into_iter(), count, &self.config)
    }

    pub(crate) fn convert_matches(&self, matches: Matches) -> Vec<(NodeId, f32)> {
        self.convert_matches_internal(matches, usize::MAX, |_| true)
    }

    fn convert_matches_internal<F>(
        &self,
        matches: Matches,
        limit: usize,
        predicate: F,
    ) -> Vec<(NodeId, f32)>
    where
        F: Fn(NodeId) -> bool,
    {
        let count = matches.keys.len();
        let mut results: Vec<(NodeId, f32)> = Vec::with_capacity(count.min(limit));

        match self.config.metric {
            DistanceMetric::Cosine => {
                for (key, distance) in matches.keys.iter().zip(matches.distances.iter()) {
                    let node_id = if let Some(node_id_ref) = self.reverse_mapping.get(key) {
                        *node_id_ref.value()
                    } else {
                        continue;
                    };

                    if predicate(node_id) {
                        let sim = 1.0 - distance;
                        let val = if sim.is_nan() {
                            0.0
                        } else {
                            sim.clamp(-1.0, 1.0)
                        };
                        results.push((node_id, val));
                        if results.len() >= limit {
                            break;
                        }
                    }
                }
            }
            DistanceMetric::Euclidean | DistanceMetric::Haversine | DistanceMetric::Hamming => {
                for (key, distance) in matches.keys.iter().zip(matches.distances.iter()) {
                    let node_id = if let Some(node_id_ref) = self.reverse_mapping.get(key) {
                        *node_id_ref.value()
                    } else {
                        continue;
                    };

                    if predicate(node_id) {
                        results.push((node_id, -distance));
                        if results.len() >= limit {
                            break;
                        }
                    }
                }
            }
            DistanceMetric::DotProduct | DistanceMetric::Tanimoto => {
                for (key, distance) in matches.keys.iter().zip(matches.distances.iter()) {
                    let node_id = if let Some(node_id_ref) = self.reverse_mapping.get(key) {
                        *node_id_ref.value()
                    } else {
                        continue;
                    };

                    if predicate(node_id) {
                        results.push((node_id, 1.0 - distance));
                        if results.len() >= limit {
                            break;
                        }
                    }
                }
            }
        }
        results
    }

    /// Get the number of mappings in the ID map.
    pub fn len_mappings(&self) -> usize {
        self.id_mapping.len()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl VectorIndex for HnswIndex {
    /// Adds a vector to the index.
    ///
    /// # Concurrency
    ///
    /// This method is thread-safe and supports high concurrency.
    /// - Uses sharded locking based on `id` to allow concurrent updates to different nodes.
    /// - Only blocks other writers to the *same* node (or colliding lock shard).
    /// - **Note**: Acquires a write lock on the underlying index, so it *will* block concurrent
    ///   searches for the duration of the insertion (typically microseconds).
    ///
    /// # Errors
    ///
    /// - `DimensionMismatch` if vector length doesn't match index configuration.
    /// - `IndexError` if called on a read-only memory-mapped index.
    /// - `IndexError` if called recursively from within a `search_with_filter` callback (deadlock prevention).
    fn add(&self, id: NodeId, vector: &[f32]) -> Result<()> {
        if IN_FILTER_CALLBACK.with(|flag| flag.get()) {
            return Err(Error::Vector(VectorError::IndexError(
                "Cannot modify index from within a search_with_filter callback. \
                 This would cause a deadlock due to lock re-entrancy. \
                 Consider collecting modifications and applying them after the search completes."
                    .to_string(),
            )));
        }

        if self.is_mmap {
            return Err(Error::Vector(VectorError::IndexError(
                "Cannot modify memory-mapped index (read-only)".to_string(),
            )));
        }

        validate_vector(vector)?;

        if vector.len() != self.config.dimensions {
            return Err(Error::Vector(VectorError::DimensionMismatch {
                expected: self.config.dimensions,
                actual: vector.len(),
            }));
        }

        self.maybe_block_in_place(|| {
            self.check_and_expand_capacity(1)?;

            let lock_idx = (id.as_u64() as usize) % self.entry_locks.len();
            let _key_guard = self.entry_locks[lock_idx].lock();
            let _save_guard = self.save_lock.read();

            match self.id_mapping.entry(id) {
                dashmap::mapref::entry::Entry::Occupied(entry) => {
                    let existing_key = *entry.get();
                    drop(entry);

                    #[cfg(test)]
                    {
                        if let Some(hook) = TEST_RACE_HOOK.with(|h| h.get()) {
                            hook(self, id);
                        }
                    }

                    let index = self.inner.write();

                    if let Some(current_entry) = self.id_mapping.get(&id) {
                        if *current_entry != existing_key {
                            return Err(Error::Vector(VectorError::IndexError(
                                "Concurrent modification detected during update (mapping changed)"
                                    .to_string(),
                            )));
                        }
                    } else {
                        return Err(Error::Vector(VectorError::IndexError(
                            "Concurrent modification detected during update (node removed)"
                                .to_string(),
                        )));
                    }

                    if index.contains(existing_key) {
                        self.retry_usearch(
                            || index.remove(existing_key),
                            "Failed to remove existing vector",
                        )?;
                    } else if index.size() >= index.capacity() {
                        let new_capacity = (index.capacity() * 2).max(1024);
                        self.retry_usearch(
                            || index.reserve(new_capacity),
                            "Failed to expand capacity (race recovery)",
                        )?;
                    }

                    if let Err(e) = self
                        .retry_usearch(|| index.add(existing_key, vector), "Failed to add vector")
                    {
                        if e.to_string().contains("Duplicate keys") {
                            self.retry_usearch(
                                || index.remove(existing_key),
                                "Failed to force remove existing vector",
                            )?;
                            self.retry_usearch(
                                || index.add(existing_key, vector),
                                "Failed to add vector after force remove",
                            )?;
                        } else {
                            return Err(e);
                        }
                    }

                    self.stats.vectors_added.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
                dashmap::mapref::entry::Entry::Vacant(entry) => {
                    drop(entry);

                    let key = loop {
                        let current = self.next_key.load(Ordering::SeqCst);
                        if current > MAX_VALID_KEY {
                            return Err(Error::Vector(VectorError::IndexError(
                                "Maximum number of vectors exceeded (key overflow protection)"
                                    .to_string(),
                            )));
                        }
                        match self.next_key.compare_exchange(
                            current,
                            current + 1,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        ) {
                            Ok(key) => break key,
                            Err(_) => continue,
                        }
                    };

                    let index = self.inner.write();

                    if index.size() >= index.capacity() {
                        let new_capacity = (index.capacity() * 2).max(1024);
                        self.retry_usearch(
                            || index.reserve(new_capacity),
                            "Failed to expand capacity (race recovery)",
                        )?;
                    }

                    self.retry_usearch(|| index.add(key, vector), "Failed to add vector")?;

                    #[cfg(test)]
                    {
                        if let Some(hook) = TEST_RACE_HOOK.with(|h| h.get()) {
                            hook(self, id);
                        }
                    }

                    let race_detected = match self.id_mapping.entry(id) {
                        dashmap::mapref::entry::Entry::Occupied(_) => true,
                        dashmap::mapref::entry::Entry::Vacant(e) => {
                            e.insert(key);
                            false
                        }
                    };

                    if race_detected {
                        self.retry_usearch(
                            || index.remove(key),
                            "Failed to rollback vector after concurrent add",
                        )?;
                        return Err(Error::Vector(VectorError::IndexError(
                            "Concurrent add detected for same NodeId, vector already exists"
                                .to_string(),
                        )));
                    }

                    self.reverse_mapping.insert(key, id);
                    self.stats.vectors_added.fetch_add(1, Ordering::Relaxed);
                    drop(index);
                    Ok(())
                }
            }
        })
    }

    /// Removes a vector from the index.
    ///
    /// # Concurrency
    ///
    /// Thread-safe. Uses the same sharded locking mechanism as `add`.
    ///
    /// # Errors
    ///
    /// - `IndexError` if called on a read-only memory-mapped index.
    /// - `IndexError` if called recursively from within a `search_with_filter` callback.
    fn remove(&self, id: NodeId) -> Result<()> {
        if IN_FILTER_CALLBACK.with(|flag| flag.get()) {
            return Err(Error::Vector(VectorError::IndexError(
                "Cannot modify index from within a search_with_filter callback. \
                 This would cause a deadlock due to lock re-entrancy. \
                 Consider collecting modifications and applying them after the search completes."
                    .to_string(),
            )));
        }

        if self.is_mmap {
            return Err(Error::Vector(VectorError::IndexError(
                "Cannot modify memory-mapped index (read-only)".to_string(),
            )));
        }

        self.maybe_block_in_place(|| {
            let lock_idx = (id.as_u64() as usize) % self.entry_locks.len();
            let _key_guard = self.entry_locks[lock_idx].lock();
            let _save_guard = self.save_lock.read();

            if let Some((_, key)) = self.id_mapping.remove(&id) {
                self.reverse_mapping.remove(&key);
                let index = self.inner.write();
                self.retry_usearch(|| index.remove(key), "Failed to remove vector")?;
                self.stats.vectors_removed.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        })
    }

    /// Searches for the k-nearest neighbors.
    ///
    /// # Concurrency
    ///
    /// Thread-safe and non-blocking. Multiple searches can proceed in parallel.
    /// Takes a read lock on the index structure.
    fn search(&self, query: &[f32], k: usize) -> Result<Vec<(NodeId, f32)>> {
        if IN_FILTER_CALLBACK.with(|flag| flag.get()) {
            return Err(Error::Vector(VectorError::IndexError(
                "Cannot perform search from within a search_with_filter callback. \
                 This prevents deadlocks when concurrent writers are pending."
                    .to_string(),
            )));
        }

        validate_vector(query)?;

        if query.len() != self.config.dimensions {
            return Err(Error::Vector(VectorError::DimensionMismatch {
                expected: self.config.dimensions,
                actual: query.len(),
            }));
        }

        let k_capped = k.min(self.max_k);

        self.maybe_block_in_place(|| {
            let matches = self.retry_usearch(
                || {
                    let index = self.inner.read();
                    index.search(query, k_capped)
                },
                "Search failed",
            )?;

            self.stats
                .searches_performed
                .fetch_add(1, Ordering::Relaxed);

            let results = self.convert_matches(matches);
            Ok(results)
        })
    }

    /// Searches for k-nearest neighbors that satisfy a predicate.
    ///
    /// # Implementation Details
    ///
    /// Uses an iterative expansion strategy:
    /// 1. Searches for `k` candidates.
    /// 2. Filters candidates using the predicate.
    /// 3. If fewer than `k` results remain, doubles the search radius and retries.
    /// 4. Repeats until `k` results are found or the index is exhausted.
    ///
    /// This ensures high recall even with restrictive filters, though performance
    /// degrades if the filter selectivity is very low (e.g., < 1%). A caller that
    /// can list the nodes it accepts uses `search_among`, which does not degrade.
    ///
    /// # Deadlock Prevention
    ///
    /// The predicate is executed while holding a lock on the index. To prevent deadlocks,
    /// the predicate **must not** attempt to modify the index (add/remove) or perform
    /// another search. This is enforced by a thread-local flag (`IN_FILTER_CALLBACK`).
    fn search_with_filter<F>(
        &self,
        query: &[f32],
        k: usize,
        predicate: F,
    ) -> Result<Vec<(NodeId, f32)>>
    where
        F: Fn(&NodeId) -> bool + Send + Sync,
    {
        self.search_among(query, k, predicate, None)
    }

    fn len(&self) -> usize {
        self.inner.read().size()
    }

    fn dimensions(&self) -> usize {
        self.config.dimensions
    }

    fn distance_metric(&self) -> DistanceMetric {
        self.config.metric
    }

    fn add_batch(&self, items: &[(NodeId, Vec<f32>)]) -> Result<()> {
        for (id, vec) in items {
            self.add(*id, vec)?;
        }
        Ok(())
    }

    fn remove_batch(&self, ids: &[NodeId]) -> Result<()> {
        for id in ids {
            self.remove(*id)?;
        }
        Ok(())
    }

    /// Persists the index to disk.
    ///
    /// Saves two files:
    /// 1. `{path}`: The HNSW graph structure (handled by usearch).
    /// 2. `{path}.usearch.mappings`: The NodeId <-> internal key mapping.
    ///
    /// # Consistency
    ///
    /// Acquires a global write lock (`save_lock`) to ensure the index and mappings
    /// are saved in a consistent state. Blocks concurrent `add`/`remove` operations.
    fn save(&self, path: &Path) -> Result<()> {
        if IN_FILTER_CALLBACK.with(|flag| flag.get()) {
            return Err(Error::Vector(VectorError::IndexError(
                "Cannot save index from within a search_with_filter callback. \
                 This would cause a deadlock due to lock re-entrancy. \
                 Consider saving after the search completes."
                    .to_string(),
            )));
        }

        #[cfg(any(feature = "tokio", feature = "embeddings"))]
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            #[allow(clippy::collapsible_if)]
            if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
                return tokio::task::block_in_place(|| self.save_internal(path));
            }
        }

        self.save_internal(path)
    }

    fn memory_usage(&self) -> usize {
        self.inner.read().memory_usage()
    }

    fn quantization(&self) -> Quantization {
        self.config.quantization
    }

    fn compact(&self) -> Result<()> {
        Ok(())
    }
}

// ============================================================================
// wasm32 stub implementation
// ============================================================================
//
// The real `HnswIndex` above wraps the `usearch` C++ library, which cannot be
// compiled to `wasm32-unknown-unknown`. The Phase 1 wasm profile ships with
// vector search **disabled** (see docs/plans/2026-07-20-aletheiadb-wasm.md), so
// on wasm we provide an inert stub with the same public surface. It lets the
// query engine and current-storage layer type-check unchanged while every
// vector operation returns a structured `NotImplemented` error at runtime.
#[cfg(target_arch = "wasm32")]
use crate::core::error::{Error, Result};
#[cfg(target_arch = "wasm32")]
use crate::core::id::NodeId;
#[cfg(target_arch = "wasm32")]
use crate::index::vector::{DistanceMetric, VectorIndex};

/// wasm32 stub for the usearch-backed HNSW index (vector search disabled).
#[cfg(target_arch = "wasm32")]
pub struct HnswIndex {
    config: HnswConfig,
}

#[cfg(target_arch = "wasm32")]
impl std::fmt::Debug for HnswIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HnswIndex")
            .field("wasm_stub", &true)
            .field("dimensions", &self.config.dimensions)
            .finish()
    }
}

#[cfg(target_arch = "wasm32")]
fn vector_search_unavailable() -> Error {
    Error::not_implemented(
        "vector_search",
        "vector search (HNSW/usearch) is not available on the wasm32 target",
    )
}

#[cfg(target_arch = "wasm32")]
impl HnswIndex {
    /// Create a stub index. Construction succeeds so index registration works,
    /// but every add/search operation returns `NotImplemented` on wasm.
    pub fn new(config: HnswConfig) -> Result<Self> {
        Ok(Self { config })
    }

    /// Stub mirror of the native builder entry point (`HnswIndexBuilder::build`).
    /// Construction succeeds; every add/search operation returns
    /// `NotImplemented` on wasm.
    pub(crate) fn new_internal(config: HnswConfig) -> Result<Self> {
        Ok(Self { config })
    }

    /// Return the configuration used to create this index.
    pub fn config(&self) -> HnswConfig {
        self.config.clone()
    }

    /// Stub mirror of the native search among known nodes.
    pub(crate) fn search_among<F>(
        &self,
        _query: &[f32],
        _k: usize,
        _predicate: F,
        _members: Option<Members<'_>>,
    ) -> Result<Vec<(NodeId, f32)>>
    where
        F: Fn(&NodeId) -> bool + Send + Sync,
    {
        Err(vector_search_unavailable())
    }
}

#[cfg(target_arch = "wasm32")]
impl VectorIndex for HnswIndex {
    fn add(&self, _id: NodeId, _vector: &[f32]) -> Result<()> {
        Err(vector_search_unavailable())
    }

    fn remove(&self, _id: NodeId) -> Result<()> {
        // Removal is idempotent/lenient in the real index; treat as no-op.
        Ok(())
    }

    fn search(&self, _query: &[f32], _k: usize) -> Result<Vec<(NodeId, f32)>> {
        Err(vector_search_unavailable())
    }

    fn search_with_filter<F>(
        &self,
        _query: &[f32],
        _k: usize,
        _predicate: F,
    ) -> Result<Vec<(NodeId, f32)>>
    where
        F: Fn(&NodeId) -> bool + Send + Sync,
    {
        Err(vector_search_unavailable())
    }

    fn len(&self) -> usize {
        0
    }

    fn dimensions(&self) -> usize {
        self.config.dimensions
    }

    fn distance_metric(&self) -> DistanceMetric {
        self.config.metric
    }
}
