//! Comprehensive index persistence layer for AletheiaDB.
//!
//! This module provides persistence for all index types:
//! - Vector indexes (HNSW via usearch)
//! - Graph indexes (CSR adjacency)
//! - Temporal indexes (version chains)
//! - String interner
//!
//! # Architecture
//!
//! ```text
//! indexes/
//! ├── manifest.idx          # Index registry
//! ├── replicated_constraints.idx  # Unique constraints of a replica
//! ├── strings/interner.idx  # String interning table
//! ├── graph/adjacency.idx   # CSR adjacency data
//! ├── temporal/versions.idx # Version chains
//! └── vector/{prop}/        # Per-property vector indexes
//! ```
//!
//! # Load Order
//!
//! 1. String interner (others depend on string indices)
//! 2. Manifest (tells us what indexes exist)
//! 3. Graph, Temporal, Vector (parallel)
//!
//! # Usage
//!
//! ```rust,no_run
//! use aletheiadb::storage::index_persistence::{
//!     IndexPersistenceManager, PersistenceConfig, IndexManifest
//! };
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // Use a valid path
//! let manager = IndexPersistenceManager::new("data");
//! manager.ensure_directories()?;
//!
//! // Save
//! manager.save_string_interner()?;
//! let manifest = IndexManifest::new(100);
//! manager.save_manifest(&manifest)?;
//!
//! // Load (respects load order)
//! if manager.indexes_exist() {
//!     let manifest = manager.load_manifest_and_strings()?;
//!     // String interner is now restored
//!     // Ready to load other indexes
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # Format Details
//!
//! All index files (except the native HNSW index) use [bitcode](https://github.com/llogiq/bitcode)
//! serialization with a consistent header format: `[MAGIC:4][VERSION:1][DATA...]`.
//!
//! | File Type | Magic Bytes | Rust Struct | Description |
//! |-----------|-------------|-------------|-------------|
//! | **Manifest** | `GIDX` | [`formats::IndexManifest`] | Registry of all indexes, LSN tracking, and timestamps. |
//! | **String Interner** | `GSTR` | [`formats::StringInternerData`] | Ordered list of interned strings for ID restoration. |
//! | **Graph Index** | `GGRP` | [`formats::GraphIndexData`] | Nodes, edges, CSR adjacency, and current properties. |
//! | **Graph Delta** | `GDLT` | [`formats::GraphIndexDelta`] | Incremental changes (added/modified/deleted) since base snapshot. |
//! | **Temporal Index** | `GTMP` | [`formats::TemporalIndexData`] | Version chains, anchors, and deltas for time-travel. |
//! | **Vector Meta** | `GVEC` | [`formats::VectorIndexMeta`] | Metadata for a vector index (dimensions, metric, etc.). |
//!
//! ## Vector Index Hybrid Format
//!
//! Vector indexes use a hybrid format for performance:
//! 1. **Metadata** (`meta.idx`): Bitcode-serialized [`formats::VectorIndexMeta`].
//! 2. **Mappings** (`mappings.idx`): Bitcode-serialized [`formats::VectorMappingsData`] mapping NodeIDs to usearch keys.
//! 3. **Index** (`current.usearch`): Native binary format produced by the `usearch` C++ library (HNSW graph).
//!
//! # Safety and Integrity
//!
//! - **Atomic Writes**: All files are written using a write-temp-then-rename strategy (`atomic_write`) to prevent corruption during crashes.
//! - **Checksums**: Many formats (Graph, Vector Meta/Mappings) include CRC32 checksums for integrity verification.
//! - **Magic Bytes**: All files start with 4 magic bytes to prevent parsing invalid file types.
//! - **Versioning**: All files include a version byte to support future schema evolution.

pub mod api;
pub(crate) mod common;
mod error;
pub mod formats;
pub mod graph;
pub mod loader;
pub mod manifest;
/// Persistence operations implementation.
#[cfg(not(target_arch = "wasm32"))]
pub mod operations;
/// Index-layer key-rotation re-encryption engine (Issue #488).
#[cfg(not(target_arch = "wasm32"))]
pub mod reencrypt;
pub(crate) mod replicated_constraints;
pub mod strings;
pub mod temporal;
pub mod temporal_adjacency;
/// Persistence mutation tracking.
pub mod tracker;
#[cfg(not(target_arch = "wasm32"))]
pub mod vector;
/// Background persistence worker thread.
#[cfg(not(target_arch = "wasm32"))]
pub mod worker;

#[cfg(test)]
mod dos_tests;
#[cfg(test)]
mod manifest_consistency_tests;

pub use api::{
    IndexStatus, PersistenceConfig, PersistenceStats, PersistenceStatus, VectorIndexStatus,
};
pub use error::{IndexPersistenceError, Result};
pub use formats::*;
pub use loader::IndexPersistenceManager;
#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
pub use reencrypt::{IndexKeyRotation, RotationError, RotationProgress, RotationStatus};

/// Current manifest format version.
///
/// Version history:
/// - **1 -> 2** (Issue #3224): `NodeVersionEntry`/`EdgeVersionEntry` gained an
///   optional `provenance` field.
/// - **2 -> 3** (Issue #3350): `PersistedProvenance` gained an optional
///   `principal` field (authenticated-principal provenance).
/// - **3 -> 4** (Issue #3387): `NodeVersionEntry`/`EdgeVersionEntry` gained
///   `tx_end`/`tx_end_logical` (transaction-time interval closure) and
///   `prev_version`/`next_version` (version chain links), so checkpoint
///   restore round-trips full bi-temporal state without WAL replay.
///
/// Since `bitcode` is positional, files written at older versions can no
/// longer decode directly as the current structs; see
/// `temporal::load_temporal_index` for the legacy fallbacks
/// (`formats::legacy_v1`, `formats::legacy_v2`, `formats::legacy_v3`).
pub const MANIFEST_VERSION: u16 = 4;

/// Magic bytes for manifest files.
pub const MANIFEST_MAGIC: [u8; 4] = *b"GIDX";

/// Magic bytes for string interner files.
pub const INTERNER_MAGIC: [u8; 4] = *b"GSTR";

/// Magic bytes for graph index files.
pub const GRAPH_MAGIC: [u8; 4] = *b"GGRP";

/// Magic bytes for graph delta files.
pub const DELTA_MAGIC: [u8; 4] = *b"GDLT";

/// Magic bytes for temporal index files.
pub const TEMPORAL_MAGIC: [u8; 4] = *b"GTMP";

/// Magic bytes for temporal adjacency index files.
pub const TEMPORAL_ADJACENCY_MAGIC: [u8; 4] = *b"GTAJ";

/// Magic bytes for vector metadata files.
pub const VECTOR_META_MAGIC: [u8; 4] = *b"GVEC";

/// Backstop floor for the number of strings allowed when loading a persisted
/// string interner (DoS protection).
///
/// Raised from 100_000 to 10_000_000 (Issue: configurable interner cap) to move
/// in lockstep with the runtime intern cap
/// ([`DEFAULT_MAX_INTERNED_STRINGS`](crate::core::interning::DEFAULT_MAX_INTERNED_STRINGS));
/// otherwise a database that interned more than the old default would save fine
/// but fail to reload. This constant is only a **floor**: the effective load
/// limit is `max(MAX_STRING_COUNT, GLOBAL_INTERNER.max_capacity())`, so a
/// deployment that raised `persistence.max_interned_strings` above this floor
/// can still reopen its data (see `strings::validate_string_interner`).
pub const MAX_STRING_COUNT: u64 = 10_000_000;

/// Maximum length of a single string in bytes (DoS protection).
/// Increased from 1MB to 10MB to support business scenarios:
/// - Document storage: Full articles and papers
/// - Base64 encoded data: Medium-sized images and files
/// - Large JSON objects: Complex configuration and metadata
///
///   Still provides DoS protection while enabling practical use cases.
pub const MAX_STRING_LENGTH: usize = 10_485_760; // 10MB

/// Maximum vector dimension (DoS protection).
/// 100K dimensions aligns with the documented maximum.
/// At 4 bytes per f32, this is 400KB per vector.
pub const MAX_VECTOR_DIMENSIONS: usize = 100_000;

/// Maximum size of a graph index file (DoS protection).
///
/// Limits the amount of memory allocated when loading graph indexes.
/// Increased from 4GB to 100GB to support enterprise-scale graphs:
/// - 4GB ≈ 100M-500M nodes (depending on density)
/// - Enterprise graphs can have billions of nodes
/// - Enables large-scale knowledge graphs and social networks
///
///   Default: 100GB in production, 10MB in tests.
pub const MAX_GRAPH_INDEX_FILE_SIZE: u64 = if cfg!(test) {
    10 * 1024 * 1024
} else {
    100 * 1024 * 1024 * 1024
};

/// Maximum allowed decompressed size for graph index files (DoS protection).
///
/// Prevents "zip bomb" attacks where a small compressed file expands to fill memory.
/// The compressed file size is already checked by `MAX_GRAPH_INDEX_FILE_SIZE`, but a
/// crafted file with extreme compression ratios could still expand to gigabytes.
///
/// Default: 16GB in production (64-bit), 2GB (32-bit), 100MB in tests.
#[cfg(target_pointer_width = "64")]
pub const MAX_GRAPH_DECOMPRESSED_SIZE: usize = if cfg!(test) {
    100 * 1024 * 1024
} else {
    16 * 1024 * 1024 * 1024
};

/// See 64-bit variant for documentation.
#[cfg(not(target_pointer_width = "64"))]
pub const MAX_GRAPH_DECOMPRESSED_SIZE: usize = if cfg!(test) {
    100 * 1024 * 1024
} else {
    2 * 1024 * 1024 * 1024
};

/// Maximum size of a vector index metadata/mappings file (DoS protection).
///
/// Limits the amount of memory allocated when loading vector index metadata.
/// Default: 1GB in production, 5MB in tests.
pub const MAX_VECTOR_INDEX_FILE_SIZE: u64 = if cfg!(test) {
    5 * 1024 * 1024
} else {
    1024 * 1024 * 1024
};

/// Maximum size of a temporal index file (DoS protection).
///
/// Limits the amount of memory allocated when loading temporal indexes.
/// Default: 2GB in production, 10MB in tests.
pub const MAX_TEMPORAL_INDEX_FILE_SIZE: u64 = if cfg!(test) {
    10 * 1024 * 1024
} else {
    2 * 1024 * 1024 * 1024
};

/// Maximum size of a string interner file (DoS protection).
///
/// Limits the amount of memory allocated when loading the string interner.
/// Test limit increased to 20MB to allow testing string length validation
/// (MAX_STRING_LENGTH is 10MB, need buffer for encoding overhead).
/// Default: 256MB in production, 20MB in tests.
pub const MAX_STRING_INTERNER_FILE_SIZE: u64 = if cfg!(test) {
    20 * 1024 * 1024
} else {
    256 * 1024 * 1024
};

/// Maximum size of a manifest file (DoS protection).
///
/// Limits the amount of memory allocated when loading the manifest.
/// Default: 1MB in production, 100KB in tests.
pub const MAX_MANIFEST_FILE_SIZE: u64 = if cfg!(test) { 100 * 1024 } else { 1024 * 1024 };

/// Maximum allowed file size for memory-mapped files (Sanity Check).
///
/// Prevents attempting to map ridiculously large or sparse files that could cause issues.
/// Default: 100GB in production, 100MB in tests.
pub const MAX_MMAP_FILE_SIZE: u64 = if cfg!(test) {
    100 * 1024 * 1024
} else {
    100 * 1024 * 1024 * 1024
};

/// Atomically write data to a file using write-temp-then-rename pattern.
///
/// This prevents corruption if the process crashes mid-write:
/// 1. Write to `{path}.tmp.{random_suffix}`
/// 2. Sync to disk
/// 3. Rename temp → target (atomic on POSIX, nearly-atomic on Windows)
///
/// # Thread Safety
///
/// Uses a random suffix for the temporary file to allow multiple threads to attempt
/// atomic writes to the same target concurrently (though last writer wins).
/// This prevents race conditions where one thread truncates another thread's
/// temporary file.
///
/// # Errors
///
/// Returns an error if:
/// - Failed to write temp file
/// - Failed to sync to disk
/// - Failed to rename temp to target
pub(crate) fn atomic_write(path: &std::path::Path, data: &[u8]) -> Result<()> {
    use rand::Rng;
    use std::fs;
    use std::io::Write;

    // Generate a random suffix to prevent collisions between concurrent writers
    let suffix: u32 = rand::rng().random();
    let extension = match path.extension() {
        Some(ext) => format!("{}.{}.tmp", ext.to_string_lossy(), suffix),
        None => format!("{suffix}.tmp"),
    };

    // Write to temporary file with unique name
    let temp_path = path.with_extension(extension);
    let mut file = fs::File::create(&temp_path)?;
    file.write_all(data)?;
    file.sync_all()?; // Ensure data is on disk

    // Atomically replace target with temp
    fs::rename(&temp_path, path)?;

    // Durably persist the rename itself: without an fsync of the containing
    // directory, a crash after the rename can lose the new directory entry even
    // though the file's data was fsync'd, resurrecting the old target or leaving
    // no target at all (Issue #488 P0.2). Best-effort: a directory that cannot
    // be fsync'd (e.g. some network filesystems) must not fail the write.
    if let Some(parent) = path.parent() {
        fsync_dir(parent);
    }

    Ok(())
}

/// Best-effort fsync of a directory so a preceding `rename`/`create` in it is
/// durable across a crash. Errors are swallowed: not every filesystem supports
/// directory fsync, and a failed dir-sync must never fail the enclosing write.
pub(crate) fn fsync_dir(dir: &std::path::Path) {
    if let Ok(handle) = std::fs::File::open(dir) {
        let _ = handle.sync_all();
    }
}

/// Load graph, temporal, and vector indexes in parallel for faster startup.
///
/// This function spawns threads to load all three index types concurrently,
/// reducing startup time for databases with large indexes.
///
/// # Arguments
///
/// * `graph_path` - Path to the graph index file
/// * `temporal_path` - Optional path to the temporal index file
/// * `vector_paths` - Optional vector of vector index paths (meta, mappings, snapshots)
///
/// # Returns
///
/// A tuple of (graph_data, temporal_data_option, vector_data_vec)
///
/// # ⚠️ Interner remap required (Issue #3490)
///
/// This function returns **raw, un-remapped** `GraphIndexData` /
/// `TemporalIndexData`: every embedded `u32` interner id (labels, property
/// keys, string values, delta `removed_keys`) is still in the saved file's
/// id space. It does **not** restore the string interner. Any caller that goes
/// on to resolve those ids MUST first restore the interner (via
/// [`strings::restore_string_interner`], obtaining an
/// [`InternerRemap`](strings::InternerRemap)) and then translate the returned
/// data through [`InternerRemap::remap_graph_index_data`] /
/// [`InternerRemap::remap_temporal_index_data`] before resolving — otherwise
/// persisted ids silently resolve to the wrong strings when the live interner
/// order diverges from the saved file (the #3490 corruption). This is a latent
/// trap: there are currently no production callers, and the startup path
/// (`load_indexes_startup`) deliberately loads sequentially with the remap
/// applied instead of using this helper.
///
/// # Errors
///
/// Returns an error if any of the index files fail to load.
///
/// # Examples
///
/// ```ignore
/// use aletheiadb::storage::index_persistence::load_indexes_parallel;
///
/// let (graph, temporal, vector) = load_indexes_parallel(
///     &graph_path,
///     Some(&temporal_path),
///     vec![],
/// )?;
/// ```
#[cfg(not(target_arch = "wasm32"))]
pub fn load_indexes_parallel(
    graph_path: &std::path::Path,
    temporal_path: Option<&std::path::Path>,
    vector_paths: Vec<&std::path::Path>,
) -> Result<(
    formats::GraphIndexData,
    Option<formats::TemporalIndexData>,
    Vec<formats::VectorIndexData>,
)> {
    load_indexes_parallel_with_cipher(graph_path, temporal_path, vector_paths, None)
}

/// Like [`load_indexes_parallel`], but transparently decrypts any index file
/// written encrypted at rest (Issue #481). Passing `cipher == None` is
/// byte-for-byte equivalent to [`load_indexes_parallel`] (header sniffing means
/// a plaintext file still loads with a cipher present, and a plaintext-only
/// directory is unaffected). Kept in lockstep with the cipher-aware loaders so
/// this alternate parallel entry point never fails closed on an encrypted
/// directory.
#[cfg(not(target_arch = "wasm32"))]
pub fn load_indexes_parallel_with_cipher(
    graph_path: &std::path::Path,
    temporal_path: Option<&std::path::Path>,
    vector_paths: Vec<&std::path::Path>,
    cipher: Option<&std::sync::Arc<dyn crate::encryption::cipher::Cipher>>,
) -> Result<(
    formats::GraphIndexData,
    Option<formats::TemporalIndexData>,
    Vec<formats::VectorIndexData>,
)> {
    use std::thread;

    // Convert paths to owned PathBufs for thread safety
    let graph_path = graph_path.to_path_buf();
    let temporal_path_opt = temporal_path.map(|p| p.to_path_buf());
    let vector_paths: Vec<_> = vector_paths.into_iter().map(|p| p.to_path_buf()).collect();

    // Clone the cipher Arc into owned Options so each thread/closure can decrypt
    // independently (a `&Arc` cannot cross the thread boundary).
    let graph_cipher = cipher.cloned();
    let temporal_cipher = cipher.cloned();
    let vector_cipher = cipher.cloned();

    // Spawn thread for graph loading
    let graph_handle = thread::spawn(move || {
        graph::load_graph_index_with_cipher(&graph_path, graph_cipher.as_ref())
    });

    // Spawn thread for temporal loading if path provided
    let temporal_handle = temporal_path_opt.map(|path| {
        thread::spawn(move || {
            temporal::load_temporal_index_with_cipher(&path, temporal_cipher.as_ref())
        })
    });

    // Load vector indexes in parallel using Rayon (blocks current thread)
    // We do this while graph and temporal indexes are loading in background threads
    let vector_data: Result<Vec<_>> = vector_paths
        .par_iter()
        .map(|path| vector::load_vector_index_with_cipher(path, vector_cipher.as_ref()))
        .collect();
    let vector_data = vector_data?;

    // Join threads and collect results
    let graph_data = graph_handle
        .join()
        .expect("Graph loading thread panicked")?;

    let temporal_data = if let Some(handle) = temporal_handle {
        Some(handle.join().expect("Temporal loading thread panicked")?)
    } else {
        None
    };

    Ok((graph_data, temporal_data, vector_data))
}
