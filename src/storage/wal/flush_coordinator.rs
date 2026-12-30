//! Flush coordinator for the concurrent WAL.
//!
//! The flush coordinator is responsible for:
//! - Draining entries from all stripes
//! - Sorting entries by LSN to restore global order
//! - Writing entries to segment files
//! - Performing fsync based on durability mode
//! - Notifying completion handles after durable writes
//!
//! # Architecture
//!
//! The coordinator runs as a background thread that periodically flushes
//! pending entries. It can also be triggered immediately for sync commits.
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────┐
//! │                  Flush Coordinator                       │
//! │  ┌─────────────────────────────────────────────────┐   │
//! │  │  1. Drain all stripes                            │   │
//! │  │  2. Sort by LSN                                  │   │
//! │  │  3. Write to segment file                        │   │
//! │  │  4. fsync (if required by durability mode)       │   │
//! │  │  5. Notify completion handles                    │   │
//! │  └─────────────────────────────────────────────────┘   │
//! └─────────────────────────────────────────────────────────┘
//! ```
//!
//! # Thread Safety
//!
//! The segment `writer` lock serializes all segment I/O. It is held during
//! fsync, so a hung volume can hold it for ever (Issue #3804):
//!
//! - The background flusher calls [`FlushCoordinator::flush`] with no bound.
//! - Foreground callers use `flush_drained` and `rotate_drained`. They wait
//!   at most `writer_acquire_timeout_ms` (from `acquire_timeout_ms`), then
//!   fail with an error that names
//!   the holder phase (`open`, `write`, `fsync`, `rotate`). They drain the
//!   ring buffer only after they hold the lock, so a timeout drains nothing.
//!
//! Lock order: `writer`, then ring-buffer stripes (foreground drain), then
//! `sync_handle`. No path holds a stripe lock and then takes `writer`.

use std::borrow::Cow;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::group_commit::DEFAULT_ACQUIRE_TIMEOUT_MS;
use super::retention::{Retention, SnapshotLsn};
use super::ring_buffer::PendingEntry;
#[cfg(not(target_arch = "wasm32"))]
use super::serialization::serialize_operation_into;
use super::serialization::{OP_DECLARE_UNIQUE_CONSTRAINT, OP_DROP_UNIQUE_CONSTRAINT};
use super::writer_lock::{WriterGuard, WriterLock, WriterPhase, WriterSite};
use super::{LSN, WalEntry, WalOperation};

use crate::core::error::{Error, Result, StorageError};

use super::segment_reader::{
    WAL_HEADER_SIZE, WAL_KEYVERSIONED_HEADER_SIZE, WAL_MAGIC, WAL_VERSION_CREATE_VERSION_ID,
    WAL_VERSION_ENCRYPTED_NEW_INDEX_FILES, WAL_VERSION_NEW_INDEX_FILES, is_keyversioned,
    parse_entry_at,
};
use crate::encryption::wal_encryption::WalKeyring;
use arc_swap::ArcSwapOption;

/// Size of the LSN, timestamp and checksum in front of each entry's operation.
const WAL_ENTRY_HEADER_SIZE: usize = 24;

/// Whether an entry of this type declares or drops a unique constraint.
fn is_constraint_record(op_type: u8) -> bool {
    matches!(
        op_type,
        OP_DECLARE_UNIQUE_CONSTRAINT | OP_DROP_UNIQUE_CONSTRAINT
    )
}

/// Metadata about a WAL segment's LSN range.
///
/// This is stored in a companion `.meta` file for each segment to enable
/// efficient LSN-based truncation without reading the entire segment.
#[derive(Debug, Clone)]
pub struct SegmentMetadata {
    /// Minimum LSN in this segment.
    pub min_lsn: LSN,
    /// Maximum LSN in this segment.
    pub max_lsn: LSN,
    /// Number of entries in this segment.
    pub entry_count: u64,
}

impl SegmentMetadata {
    /// Create new segment metadata.
    pub fn new(min_lsn: LSN, max_lsn: LSN, entry_count: u64) -> Self {
        Self {
            min_lsn,
            max_lsn,
            entry_count,
        }
    }

    /// Serialize to bytes.
    ///
    /// ⚡ Bolt Optimization: Return a fixed 24-byte stack array `[u8; 24]` instead of
    /// a heap-allocated `Vec<u8>` to eliminate memory allocation during WAL segment rotation.
    pub fn to_bytes(&self) -> [u8; 24] {
        let mut bytes = [0u8; 24];
        bytes[0..8].copy_from_slice(&self.min_lsn.0.to_le_bytes()[..]);
        bytes[8..16].copy_from_slice(&self.max_lsn.0.to_le_bytes()[..]);
        bytes[16..24].copy_from_slice(&self.entry_count.to_le_bytes()[..]);
        bytes
    }

    /// Deserialize from bytes.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 24 {
            return None;
        }
        let min_lsn = LSN(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]));
        let max_lsn = LSN(u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]));
        let entry_count = u64::from_le_bytes([
            bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
        ]);
        Some(Self {
            min_lsn,
            max_lsn,
            entry_count,
        })
    }
}

/// Configuration for the flush coordinator.
#[derive(Clone)]
pub struct FlushCoordinatorConfig {
    /// WAL directory path.
    pub wal_dir: PathBuf,
    /// Maximum segment size in bytes before rotation.
    pub segment_size: usize,
    /// The fewest sealed segments to keep. The log keeps more while recovery
    /// needs them.
    pub segments_to_retain: usize,
    /// Flush interval in milliseconds (for background thread).
    pub flush_interval_ms: u64,
    /// Whether to fsync after each flush.
    pub sync_on_flush: bool,
    /// Write buffer size for segment files.
    pub write_buffer_size: usize,
    /// Optional WAL DEK keyring for encrypting WAL entries before writing to
    /// disk, held in a runtime-swappable presence cell (Issues #3617, #3616).
    ///
    /// When the cell holds a keyring, entries are encrypted (4-byte
    /// length-prefixed) under its CURRENT generation and fresh segments use the
    /// keyversioned (v20) header stamping that generation's `key_version`; a
    /// full-MEK rotation advances the current generation so subsequent segments
    /// are written under the new DEK while legacy/old-DEK segments still replay
    /// under the retained old generation. When empty (`None`), segments use the
    /// plaintext (v13) format (backward compatible).
    ///
    /// This is the **same** `Arc<ArcSwapOption<..>>` cell shared with the owning
    /// [`ConcurrentWalSystem`](super::concurrent_system::ConcurrentWalSystem), so a
    /// runtime install (`None` → `Some`, Issue #3616 PR2) performed through the
    /// system is observed here on the write path immediately. All write-path reads
    /// happen under the coordinator `writer` mutex, and the install stores into the
    /// cell inside the seal→reopen hand-off, so the (segment header, encrypting
    /// cipher) pair is always consistent.
    pub wal_keyring: Arc<ArcSwapOption<WalKeyring>>,
    /// Bound (ms) on a foreground wait for the segment writer lock
    /// (Issue #3804). `0` means no bound. The background flusher has no bound.
    pub writer_acquire_timeout_ms: u64,
}

impl std::fmt::Debug for FlushCoordinatorConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlushCoordinatorConfig")
            .field("wal_dir", &self.wal_dir)
            .field("segment_size", &self.segment_size)
            .field("segments_to_retain", &self.segments_to_retain)
            .field("flush_interval_ms", &self.flush_interval_ms)
            .field("sync_on_flush", &self.sync_on_flush)
            .field("write_buffer_size", &self.write_buffer_size)
            .field("wal_keyring", &*self.wal_keyring.load())
            .field("writer_acquire_timeout_ms", &self.writer_acquire_timeout_ms)
            .finish()
    }
}

impl Default for FlushCoordinatorConfig {
    fn default() -> Self {
        Self {
            wal_dir: PathBuf::from("data/wal"),
            segment_size: 64 * 1024 * 1024, // 64 MB
            segments_to_retain: crate::config::DEFAULT_SEGMENTS_TO_RETAIN,
            flush_interval_ms: 10, // 10ms
            sync_on_flush: true,
            write_buffer_size: 64 * 1024, // 64 KB
            wal_keyring: Arc::new(ArcSwapOption::from(None)),
            writer_acquire_timeout_ms: DEFAULT_ACQUIRE_TIMEOUT_MS,
        }
    }
}

/// Test only: an fsync stall. Drop releases it.
#[cfg(test)]
pub(crate) struct FsyncStall<'a>(&'a FlushCoordinator);

#[cfg(test)]
impl Drop for FsyncStall<'_> {
    fn drop(&mut self) {
        self.0.test_stall_fsync.store(false, Ordering::Release);
    }
}

/// The active segment writer. `None` when no segment is open.
type SegmentWriter = Option<BufWriter<File>>;

/// Held writer lock for the active segment.
type SegmentGuard<'a> = WriterGuard<'a, SegmentWriter>;

impl FlushCoordinatorConfig {
    /// Create a new config with the specified WAL directory.
    pub fn new(wal_dir: impl Into<PathBuf>) -> Self {
        Self {
            wal_dir: wal_dir.into(),
            ..Default::default()
        }
    }
}

/// Statistics from a single flush operation.
#[derive(Debug, Clone, Default)]
pub struct FlushStats {
    /// Number of entries flushed.
    pub entries_flushed: usize,
    /// Bytes written.
    pub bytes_written: usize,
    /// Time spent flushing (including fsync).
    pub flush_duration: Duration,
    /// Whether segment was rotated.
    pub segment_rotated: bool,
}

/// Flush coordinator for writing WAL entries to disk.
///
/// This struct manages segment files and coordinates flushing entries
/// from the concurrent WAL stripes to disk.
///
/// # LSN Tracking (ADR-0025)
///
/// The coordinator tracks min/max LSN for each segment to enable safe
/// WAL truncation. When a segment is closed, a companion `.meta` file is
/// written with the LSN range. This enables `truncate_to_lsn()` to determine
/// which segments can be safely removed.
///
/// # Mutex Poisoning Recovery
///
/// The `writer` lock is a `parking_lot` mutex and has no poisoning. The
/// coordinator uses `unwrap_or_else(|e| e.into_inner())` when acquiring
/// the `sync_handle` mutex. This pattern recovers from
/// poisoned mutexes because:
///
/// 1. **Single-threaded access**: The flush coordinator is accessed by only
///    one flush thread at a time. Mutex poisoning would only occur if the
///    flush thread itself panicked during a previous operation.
///
/// 2. **File handle recovery**: If a panic occurred while holding the writer
///    or sync_handle lock, the underlying file handles are still valid. The
///    OS will have either completed or rolled back any in-progress writes.
///
/// 3. **Idempotent operations**: Flush operations are designed to be safe
///    to retry. Re-acquiring a poisoned lock and continuing is preferable
///    to propagating a panic to the caller.
///
/// 4. **Crash consistency**: The WAL already handles crash recovery at the
///    entry level via checksums. A panic during flush is treated the same
///    as a crash - entries are either fully written or not.
pub struct FlushCoordinator {
    /// Configuration.
    config: FlushCoordinatorConfig,
    /// Current segment ID.
    current_segment_id: AtomicU64,
    /// Current segment size.
    current_segment_size: AtomicU64,
    /// Current segment writer. Held during all segment I/O, fsync included.
    writer: WriterLock<SegmentWriter>,
    /// Sync handle for fsync (separate from writer).
    sync_handle: Mutex<Option<File>>,
    /// Total entries flushed.
    total_entries_flushed: AtomicU64,
    /// Total bytes written.
    total_bytes_written: AtomicU64,
    /// Total flushes performed.
    total_flushes: AtomicU64,
    /// Minimum LSN in the current segment (for metadata tracking).
    current_segment_min_lsn: AtomicU64,
    /// Maximum LSN in the current segment (for metadata tracking).
    current_segment_max_lsn: AtomicU64,
    /// Entry count in the current segment.
    current_segment_entry_count: AtomicU64,
    /// Highest `max_lsn` among segments removed by [`Self::truncate_to_lsn`]
    /// this process lifetime (0 = never truncated). Sealed-segment metadata
    /// alone cannot answer "was anything truncated?" once truncation removes
    /// EVERY sealed segment (the active segment carries no metadata file), so
    /// the replication feed needs this watermark to distinguish "fresh WAL,
    /// everything available" from "history was truncated away" -- otherwise a
    /// lagging replica requesting a truncated LSN would get a gapped batch
    /// instead of `ResyncRequired` (Issue #3355 review). In-memory only: after
    /// a restart, surviving sealed segments repopulate `get_min_lsn`, and the
    /// feed's gap-withholding turns the residual all-sealed-truncated corner
    /// into an observable stall rather than silent skip.
    truncated_up_to_lsn: AtomicU64,
    /// What recovery still needs from the log.
    retention: Retention,
    /// The first sealed segment that may not be on disk yet: an async mode
    /// seals without a sync, and an earlier process may have done so too.
    /// [`Self::sync_all_segments`] moves it. Changed under `writer`.
    first_unsynced_segment: AtomicU64,
    /// Test only: while set, the holder stops at the fsync point, as on a
    /// hung volume.
    #[cfg(test)]
    test_stall_fsync: AtomicBool,
}

impl FlushCoordinator {
    /// Create a new flush coordinator.
    pub fn new(config: FlushCoordinatorConfig) -> Result<Self> {
        // Ensure WAL directory exists
        std::fs::create_dir_all(&config.wal_dir).map_err(|e| {
            Error::Storage(StorageError::IoError(format!(
                "Failed to create WAL directory: {e}"
            )))
        })?;

        let coordinator = Self {
            config,
            current_segment_id: AtomicU64::new(0),
            current_segment_size: AtomicU64::new(0),
            writer: WriterLock::new(None),
            sync_handle: Mutex::new(None),
            total_entries_flushed: AtomicU64::new(0),
            total_bytes_written: AtomicU64::new(0),
            total_flushes: AtomicU64::new(0),
            current_segment_min_lsn: AtomicU64::new(u64::MAX),
            current_segment_max_lsn: AtomicU64::new(0),
            current_segment_entry_count: AtomicU64::new(0),
            truncated_up_to_lsn: AtomicU64::new(0),
            retention: Retention::default(),
            first_unsynced_segment: AtomicU64::new(0),
            #[cfg(test)]
            test_stall_fsync: AtomicBool::new(false),
        };

        // Find the latest segment ID
        coordinator.initialize_from_existing()?;

        Ok(coordinator)
    }

    /// Initialize from existing WAL segments.
    ///
    /// # Failure semantics (Issue #3423)
    ///
    /// The maximum existing segment id determines where `ensure_segment_open`
    /// starts allocating. Under-reporting it (e.g. defaulting to 0 after a
    /// failed directory scan) can land the writer on a stale/existing segment
    /// and — combined with a payload-version bump — produce an unparseable
    /// mixed-version segment. We therefore distinguish two cases:
    ///
    /// - **Directory does not exist yet** (`NotFound`): a normal first run on
    ///   a fresh data dir. The scan yields no segments and we start at id 0.
    ///   This is not an error.
    /// - **Any other I/O error** (permission denied, not-a-directory, a
    ///   transient failure): we cannot trust that segment id 0 is unused, so
    ///   we **fail loud** and propagate the error rather than silently
    ///   defaulting to 0. The header-version check in `ensure_segment_open`
    ///   remains a second line of defense, but a swallowed scan error must not
    ///   be the reason we rely on it.
    fn initialize_from_existing(&self) -> Result<()> {
        let max_segment_id = match std::fs::read_dir(&self.config.wal_dir) {
            // Map each yielded entry to its path (a cheap, non-fallible op)
            // while preserving per-entry iteration errors as `Err`, then fold
            // to the max segment id. `scan_max_segment_id` propagates those
            // per-entry errors instead of swallowing them with `.flatten()`.
            Ok(entries) => Self::scan_max_segment_id(
                &self.config.wal_dir,
                entries.map(|entry| entry.map(|e| e.path())),
            )?,
            // First run: the WAL directory has not been created yet. Treat an
            // absent directory as "no existing segments" and start at id 0.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            // A genuine I/O error opening the directory: refuse to proceed
            // rather than under-report the max segment id and risk appending
            // to an existing segment.
            Err(e) => {
                return Err(Error::Storage(StorageError::IoError(format!(
                    "Failed to scan WAL directory {} for existing segments: {}; \
                     refusing to start segment allocation at 0 (Issue #3423)",
                    self.config.wal_dir.display(),
                    e
                ))));
            }
        };

        self.current_segment_id
            .store(max_segment_id, Ordering::Relaxed);
        Ok(())
    }

    /// Fold a WAL-directory listing into the maximum `NNNNNN.log` segment id.
    ///
    /// A per-entry iteration error (an `Err` yielded partway through the
    /// directory scan) is **propagated**, never swallowed: skipping an entry
    /// could let the returned max id under-report and default the writer
    /// toward segment id 0, exactly the fail-loud gap this hardening closes
    /// (Issue #3423). Extracted from `initialize_from_existing` so the
    /// per-entry error path is unit-testable without a filesystem mock.
    fn scan_max_segment_id(
        wal_dir: &Path,
        entries: impl Iterator<Item = std::io::Result<PathBuf>>,
    ) -> Result<u64> {
        let mut max_segment_id = 0u64;
        for entry in entries {
            let path = entry.map_err(|e| {
                Error::Storage(StorageError::IoError(format!(
                    "Failed to read a WAL directory entry in {}: {}; \
                     refusing to start segment allocation at 0 (Issue #3423)",
                    wal_dir.display(),
                    e
                )))
            })?;
            if let Some(id) = path
                .extension()
                .filter(|ext| *ext == "log")
                .and_then(|_| path.file_stem())
                .and_then(|s| s.to_string_lossy().parse::<u64>().ok())
            {
                max_segment_id = max_segment_id.max(id);
            }
        }
        Ok(max_segment_id)
    }

    /// Get the path for a segment file.
    fn segment_path(&self, segment_id: u64) -> PathBuf {
        self.config.wal_dir.join(format!("{segment_id:06}.log"))
    }

    /// Get the path for a segment's metadata file.
    fn segment_meta_path(&self, segment_id: u64) -> PathBuf {
        self.config
            .wal_dir
            .join(format!("{segment_id:06}.log.meta"))
    }

    /// Write segment metadata to a companion file.
    fn write_segment_metadata(
        &self,
        segment_id: u64,
        min_lsn: u64,
        max_lsn: u64,
        entry_count: u64,
    ) -> Result<()> {
        // Only write metadata if we have valid LSN range
        if min_lsn <= max_lsn && entry_count > 0 {
            let metadata = SegmentMetadata::new(LSN(min_lsn), LSN(max_lsn), entry_count);
            let meta_path = self.segment_meta_path(segment_id);
            let bytes = metadata.to_bytes();

            std::fs::write(&meta_path, bytes).map_err(|e| {
                Error::Storage(StorageError::IoError(format!(
                    "Failed to write segment metadata: {e}"
                )))
            })?;
        }

        Ok(())
    }

    /// Read segment metadata from a companion file.
    ///
    /// ⚡ Bolt Optimization: Replace Vec::new() heap allocation with a fixed 24-byte stack array when reading metadata.
    pub fn read_segment_metadata(&self, segment_id: u64) -> Option<SegmentMetadata> {
        let meta_path = self.segment_meta_path(segment_id);
        let mut bytes = [0u8; 24];
        File::open(&meta_path).ok()?.read_exact(&mut bytes).ok()?;
        // The file is not synced, so a power loss can leave only zeros in it.
        SegmentMetadata::from_bytes(&bytes).filter(|metadata| metadata.entry_count > 0)
    }

    /// Read the format version byte + optional `key_version` from an existing
    /// segment's header (Issue #3617).
    ///
    /// Returns `None` when the file cannot be read, is shorter than a full
    /// header, or does not start with the WAL magic bytes. For a keyversioned
    /// (v16, v18 or v20) segment the second element carries the stamped `key_version`; every
    /// legacy (5-byte header) segment yields `None` there.
    fn read_segment_header_id(path: &Path) -> Option<(u8, Option<u32>)> {
        let mut header = [0u8; WAL_KEYVERSIONED_HEADER_SIZE];
        let mut file = File::open(path).ok()?;
        // Read at least the 5-byte legacy header; the extra 4 bytes are only
        // meaningful (and required) for a keyversioned segment.
        file.read_exact(&mut header[..WAL_HEADER_SIZE]).ok()?;
        if header[0..4] != WAL_MAGIC {
            return None;
        }
        let version = header[WAL_HEADER_SIZE - 1];
        if is_keyversioned(version) {
            file.read_exact(&mut header[WAL_HEADER_SIZE..WAL_KEYVERSIONED_HEADER_SIZE])
                .ok()?;
            let kv = u32::from_le_bytes([header[5], header[6], header[7], header[8]]);
            Some((version, Some(kv)))
        } else {
            Some((version, None))
        }
    }

    /// The (version, key_version) a freshly created segment is stamped with,
    /// derived from the configured WAL keyring's CURRENT generation (Issue
    /// #3617). Encrypted → keyversioned (v20) header stamping the current
    /// generation's `key_version`; plaintext → the v19 header.
    ///
    /// Reading the keyring here (rather than caching a version) is what lets a
    /// force-roll pick up the NEW generation the moment the rotation driver
    /// advances it — all serialized under the coordinator `writer` mutex so the
    /// (segment header, encrypting cipher) pair is always consistent.
    fn current_write_format(&self) -> (u8, Option<u32>) {
        match self.config.wal_keyring.load().as_ref() {
            Some(keyring) => (
                WAL_VERSION_ENCRYPTED_NEW_INDEX_FILES,
                Some(keyring.current_version()),
            ),
            None => (WAL_VERSION_NEW_INDEX_FILES, None),
        }
    }

    /// Open or create the current segment file.
    ///
    /// # Version safety (Issue #3423)
    ///
    /// Appending to an existing non-empty segment is only safe when its
    /// header version matches the version this writer emits: at replay the
    /// parse version comes solely from the file header (entries carry no
    /// per-entry format tag), so appending newer-format entries to an
    /// older-version segment produces a mixed-version file whose appended
    /// entries fail CRC/parsing. If the allocated id points at a non-empty
    /// segment with a different (or unreadable/partial) header, the file is
    /// left untouched and the id rolls forward until a fresh or
    /// version-matching segment is found.
    fn ensure_segment_open(&self, writer_guard: &mut SegmentGuard<'_>) -> Result<()> {
        if writer_guard.is_some() {
            return Ok(());
        }
        writer_guard.set_phase(WriterPhase::Open);

        // New segments use the newest payload format (v19). For an
        // ENCRYPTED WAL they are additionally wrapped in the keyversioned (v20)
        // container (Issue #3617), whose 9-byte header stamps the WAL DEK
        // generation (`key_version`) the frames are encrypted under, so a
        // full-MEK rotation can advance the write generation while legacy/old-DEK
        // segments still replay under the retained old generation. Plaintext WALs
        // keep the 5-byte header. The version bump signals the new header so
        // an older reader rejects the segment cleanly rather than misparsing it.
        let (write_version, write_key_version) = self.current_write_format();
        let header_size = if write_key_version.is_some() {
            WAL_KEYVERSIONED_HEADER_SIZE
        } else {
            WAL_HEADER_SIZE
        };

        // Allocate the next segment id, rolling past any existing non-empty
        // segment whose header (version AND key_version) differs from what this
        // writer emits — appending new-format frames to an old-format segment
        // would produce a mixed, unparseable file.
        let (segment_id, path, current_len) = loop {
            let segment_id = self.current_segment_id.fetch_add(1, Ordering::Relaxed) + 1;
            let path = self.segment_path(segment_id);
            let current_len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if current_len == 0 {
                break (segment_id, path, current_len);
            }
            match Self::read_segment_header_id(&path) {
                Some((version, kv)) if version == write_version && kv == write_key_version => {
                    break (segment_id, path, current_len);
                }
                _ => {
                    super::log_wal_diagnostic(&format!(
                        "WAL: not appending to existing segment {} (header version/key_version \
                         differs from writer version {} or is unreadable); rolling to next segment",
                        path.display(),
                        write_version
                    ));
                }
            }
        };

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| {
                Error::Storage(StorageError::IoError(format!(
                    "Failed to open WAL segment {}: {}",
                    path.display(),
                    e
                )))
            })?;
        // Commits fsync only the file. Without its directory entry, a power
        // loss can drop the whole segment, and acknowledged commits with it.
        if current_len == 0 {
            crate::core::durable_fs::fsync_parent_dir(&path);
        }

        // Clone handle for sync
        let sync_file = file.try_clone().map_err(|e| {
            Error::Storage(StorageError::IoError(format!(
                "Failed to clone WAL file handle: {e}"
            )))
        })?;

        let mut writer = BufWriter::with_capacity(self.config.write_buffer_size, file);

        // Write header for new segment
        if current_len == 0 {
            writer.write_all(&WAL_MAGIC).map_err(|e| {
                Error::Storage(StorageError::IoError(format!(
                    "Failed to write WAL header: {e}"
                )))
            })?;
            writer.write_all(&[write_version]).map_err(|e| {
                Error::Storage(StorageError::IoError(format!(
                    "Failed to write WAL version: {e}"
                )))
            })?;
            // Keyversioned segments carry the 4-byte key_version (LE) after
            // the version byte (Issue #3617). Only the integer version is
            // written — never any key material.
            if let Some(kv) = write_key_version {
                writer.write_all(&kv.to_le_bytes()).map_err(|e| {
                    Error::Storage(StorageError::IoError(format!(
                        "Failed to write WAL key_version: {e}"
                    )))
                })?;
            }
            self.current_segment_size
                .store(header_size as u64, Ordering::Relaxed);
        } else {
            // For existing (version-matching) segments, we must initialize
            // the size correctly
            self.current_segment_size
                .store(current_len, Ordering::Relaxed);
        }

        **writer_guard = Some(writer);

        let mut sync_guard = self.sync_handle.lock().unwrap_or_else(|e| e.into_inner());
        *sync_guard = Some(sync_file);

        self.current_segment_id.store(segment_id, Ordering::Relaxed);

        Ok(())
    }

    /// Make sure that a segment with the version of this build is on disk, so
    /// that an older build refuses the directory (ADR-0095).
    ///
    /// Call it before the first write of an index file. A commit alone also
    /// starts such a segment, but a save can come without one: after an open
    /// that replayed the log of an older build. With `skip_empty`, a directory
    /// with no segment stays empty: there is nothing that a build can lose.
    ///
    /// # Errors
    ///
    /// Fails when the segment cannot be written and synced.
    pub(crate) fn refuse_older_builds(&self, skip_empty: bool) -> Result<()> {
        let segments = super::segment_reader::sorted_segment_paths(&self.config.wal_dir);
        if segments.is_empty() && skip_empty {
            return Ok(());
        }
        let marked = |path: &Path| {
            Self::read_segment_header_id(path)
                .is_some_and(|(version, _)| version >= WAL_VERSION_NEW_INDEX_FILES)
        };
        if segments.iter().rev().any(|(_, path)| marked(path)) {
            return Ok(());
        }
        let write_failed = |e| {
            Error::Storage(StorageError::IoError(format!(
                "Failed to start a WAL segment: {e}"
            )))
        };
        let mut writer_guard = self.lock_writer_bounded(WriterSite::Flush)?;
        self.ensure_segment_open(&mut writer_guard)?;
        if let Some(writer) = writer_guard.as_mut() {
            writer.flush().map_err(write_failed)?;
            writer.get_ref().sync_data().map_err(write_failed)?;
        }
        Ok(())
    }

    /// Rotate to a new segment if current exceeds size limit.
    ///
    /// # Thread Safety
    ///
    /// This method is called while holding the `writer` lock from `flush()`.
    /// This ensures that segment rotation is atomic with respect to other
    /// flush operations.
    fn maybe_rotate_segment(&self, writer_guard: &mut SegmentGuard<'_>) -> Result<bool> {
        let current_size = self.current_segment_size.load(Ordering::Relaxed);
        if current_size >= self.config.segment_size as u64 {
            self.seal_current(writer_guard)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Seal the current active segment: flush its buffer, capture and durably
    /// write its `.meta` LSN range, fsync, drop the writer, and reset the
    /// per-segment counters so the next [`ensure_segment_open`](Self::ensure_segment_open)
    /// starts a fresh segment. Extracted from [`maybe_rotate_segment`](Self::maybe_rotate_segment)
    /// so a force-roll (Issue #3617) can reuse the exact same seal/flush/meta
    /// path without the size predicate.
    ///
    /// # Thread Safety
    ///
    /// The caller MUST hold the `writer` lock (`writer_guard`), so sealing is
    /// atomic with respect to concurrent flushes. On any I/O error the writer is
    /// already closed and counters reset, so the next flush opens a fresh
    /// segment rather than smearing LSN ranges.
    fn seal_current(&self, writer_guard: &mut SegmentGuard<'_>) -> Result<()> {
        writer_guard.set_phase(WriterPhase::Rotate);
        let closing_segment_id = self.current_segment_id.load(Ordering::Relaxed);

        // 1. Flush current segment first.
        // If this fails, we return error and DO NOT reset state or close the writer.
        // This allows the next flush attempt to retry.
        if let Some(writer) = writer_guard.as_mut() {
            writer.flush().map_err(|e| {
                Error::Storage(StorageError::IoError(format!(
                    "Failed to flush WAL segment: {e}"
                )))
            })?;
        }

        // 2. Capture state for metadata/cleanup before resetting
        let min_lsn = self.current_segment_min_lsn.load(Ordering::Relaxed);
        let max_lsn = self.current_segment_max_lsn.load(Ordering::Relaxed);
        let entry_count = self.current_segment_entry_count.load(Ordering::Relaxed);

        // 3. Close writer (drops BufWriter) - effectively "committing" to rotation
        **writer_guard = None;

        // 4. Reset size and LSN tracking for new segment immediately.
        // We do this BEFORE sync/metadata write. This ensures that even if those subsequent
        // steps fail, the internal state is clean for the next segment (which will be a NEW segment
        // because writer is None). This prevents "smearing" LSN ranges.
        self.current_segment_size.store(0, Ordering::Relaxed);
        self.current_segment_min_lsn
            .store(u64::MAX, Ordering::Relaxed);
        self.current_segment_max_lsn.store(0, Ordering::Relaxed);
        self.current_segment_entry_count.store(0, Ordering::Relaxed);

        // 5. Sync before closing (using separate handle)
        // If this fails, we return error, but state is already reset and writer closed.
        if self.config.sync_on_flush {
            writer_guard.set_phase(WriterPhase::Fsync);
            #[cfg(test)]
            self.test_stall_point();
            let sync_guard = self.sync_handle.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref sync_file) = *sync_guard {
                sync_file.sync_data().map_err(|e| {
                    Error::Storage(StorageError::IoError(format!(
                        "Failed to sync WAL segment: {e}"
                    )))
                })?;
            }
            writer_guard.set_phase(WriterPhase::Rotate);
        }

        // 6. Write segment metadata (ADR-0025) using captured state
        // If this fails, we return error, but state is already reset.
        self.write_segment_metadata(closing_segment_id, min_lsn, max_lsn, entry_count)?;

        // Clear sync handle
        {
            let mut sync_guard = self.sync_handle.lock().unwrap_or_else(|e| e.into_inner());
            *sync_guard = None;
        }

        // Clean up old segments
        self.cleanup_old_segments()?;

        Ok(())
    }

    /// Force-seal the active segment and reopen a fresh one, running `advance`
    /// under the segment writer lock BETWEEN the seal and the reopen
    /// (Issue #3617 WAL key rotation).
    ///
    /// This is the WAL force-roll primitive. The whole seal → `advance` →
    /// reopen sequence is one critical section holding the segment writer lock, so it
    /// is serialized against every concurrent [`flush`](Self::flush) (which also
    /// reads the write cipher AND writes the segment header under the same lock).
    /// A rotation passes an `advance` closure that flips the WAL keyring to the
    /// new generation; because the flip happens strictly between sealing the old
    /// segment and opening the new one, the freshly opened segment's header
    /// (`ensure_segment_open` re-reads the keyring) and every frame written into
    /// it use the NEW generation, while the just-sealed segment and all its
    /// frames stay on the OLD generation — never a split.
    ///
    /// The reopened segment's id is `> ` the sealed segment's id, so a subsequent
    /// [`truncate_to_lsn`](Self::truncate_to_lsn) can drop the just-sealed
    /// (old-generation) segment. `advance` must NOT acquire any lock ordered
    /// after `wal` (e.g. it must not trigger a cold flush) — it only mutates the
    /// in-memory keyring.
    ///
    /// # Errors
    ///
    /// Fails when the segment writer lock is not free within
    /// `writer_acquire_timeout_ms` (Issue #3804). Then `advance` does not run.
    pub fn seal_active_segment_and_reopen<F: FnOnce()>(&self, advance: F) -> Result<()> {
        self.rotate_drained(Vec::new, advance)
    }

    /// Flush the entries that `drain` returns, then seal, `advance`, and
    /// reopen, all in one bounded acquisition of the segment writer lock
    /// (Issues #3617, #3804).
    ///
    /// `drain` runs only after the lock is held. If the lock times out,
    /// `drain` does not run, so no entry leaves the ring buffer.
    pub(crate) fn rotate_drained<D, F>(&self, drain: D, advance: F) -> Result<()>
    where
        D: FnOnce() -> Vec<PendingEntry>,
        F: FnOnce(),
    {
        let start = Instant::now();
        let mut writer_guard = self.lock_writer_bounded(WriterSite::KeyRotation)?;
        let entries = drain();
        if !entries.is_empty() {
            let result = self.write_batch_locked(&mut writer_guard, &entries, true, start);
            Self::complete_entries(entries, result)?;
        }
        // Ensure there IS an active segment to seal (idempotent: a no-op reopen
        // if nothing has been written yet still advances the id so the roll
        // boundary is well-defined).
        self.ensure_segment_open(&mut writer_guard)?;
        self.seal_current(&mut writer_guard)?;
        // Flip the write generation while the old segment is sealed and no new
        // one is open — the atomic hand-off point.
        advance();
        // Open the fresh segment under the (possibly advanced) current generation.
        self.ensure_segment_open(&mut writer_guard)?;
        Ok(())
    }

    /// Take the segment writer lock for a foreground caller, with the
    /// configured bound.
    ///
    /// On failure the error says that this call drained no entries.
    fn lock_writer_bounded(&self, site: WriterSite) -> Result<SegmentGuard<'_>> {
        self.writer
            .lock_bounded(site, self.config.writer_acquire_timeout_ms)
            .map_err(|e| {
                let reason = format!(
                    "{e} This call drained no entries. Entries that are still in the ring \
                     buffer can become durable in a later flush. The durability status of \
                     this call's entries is UNKNOWN."
                );
                super::log_wal_diagnostic(&reason);
                Error::Storage(StorageError::WalError { reason })
            })
    }

    /// Phase of the current segment writer lock holder (Issue #3804).
    #[cfg(test)]
    pub(crate) fn writer_phase(&self) -> WriterPhase {
        self.writer.phase()
    }

    /// Foreground segment writer lock acquisitions that timed out (Issue #3804).
    ///
    /// Non-zero means a holder kept the lock longer than
    /// `writer_acquire_timeout_ms`: a hung disk or a deadlock.
    pub fn writer_acquire_timeouts(&self) -> u64 {
        self.writer.acquire_timeouts()
    }

    /// Test only: stop holders at the fsync point until the guard drops.
    ///
    /// The guard releases the stall on drop, also when a test panics, so a
    /// stalled thread cannot block a later `Drop` that joins it.
    #[cfg(test)]
    pub(crate) fn stall_fsync(&self) -> FsyncStall<'_> {
        self.test_stall_fsync.store(true, Ordering::Release);
        FsyncStall(self)
    }

    /// Test only: make every later fsync fail (Issue #3908).
    ///
    /// Opens the segment first, because opening it installs the sync handle.
    /// Then swaps that handle for a socket. `fsync` on a socket returns
    /// `EINVAL`.
    #[cfg(all(test, unix))]
    pub(crate) fn break_fsync(&self) {
        use std::os::unix::io::{FromRawFd, IntoRawFd};
        {
            let mut guard = self.writer.lock(WriterSite::Flush).expect("writer lock");
            self.ensure_segment_open(&mut guard).expect("open segment");
        }
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().expect("socket pair");
        // SAFETY: the raw fd is owned by `socket`; `into_raw_fd` gives up that
        // ownership, so the `File` is the only owner.
        let bad_file = unsafe { File::from_raw_fd(socket.into_raw_fd()) };
        *self.sync_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(bad_file);
    }

    /// Test only: wait here while the fsync stall is set.
    #[cfg(test)]
    fn test_stall_point(&self) {
        while self.test_stall_fsync.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Delete the sealed segments that are past `segments_to_retain` and that
    /// recovery does not need (see [`retention`](super::retention)).
    ///
    /// Runs when a segment is sealed and after each save of the index manifest.
    /// The second caller does not hold the segment writer lock, so no commit
    /// waits for the deletion of a file.
    pub(crate) fn cleanup_old_segments(&self) -> Result<()> {
        let free = self.free_segments();
        if free.is_empty() {
            return Ok(());
        }
        // A segment can be free because a newer constraint record replaced the
        // one in it. That record must be on disk before the segment goes.
        self.sync_active_segment()?;
        for (id, metadata) in free {
            if std::fs::remove_file(self.segment_path(id)).is_ok() {
                let _ = std::fs::remove_file(self.segment_meta_path(id));
                if let Some(metadata) = metadata {
                    self.truncated_up_to_lsn
                        .fetch_max(metadata.max_lsn.0, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }

    /// The segments that [`Self::cleanup_old_segments`] deletes.
    fn free_segments(&self) -> Vec<(u64, Option<SegmentMetadata>)> {
        if !self.retention.has_snapshot() {
            return Vec::new();
        }
        let current_id = self.current_segment_id.load(Ordering::Relaxed);
        let retain_from = current_id.saturating_sub(self.config.segments_to_retain as u64);
        super::segment_reader::sorted_segment_paths(&self.config.wal_dir)
            .into_iter()
            .take_while(|(id, _)| *id < retain_from)
            .filter_map(|(id, path)| {
                let metadata = self.read_segment_metadata(id);
                let free = match &metadata {
                    Some(metadata) => self.retention.frees(id, metadata),
                    // No range is known. Only a segment with no entry is free.
                    None => path
                        .metadata()
                        .is_ok_and(|file| file.len() <= WAL_KEYVERSIONED_HEADER_SIZE as u64),
                };
                free.then_some((id, metadata))
            })
            .collect()
    }

    /// Sync the active segment without the segment writer lock, so commits
    /// continue. Does nothing when the durability mode has no sync.
    ///
    /// The file is opened again. The system reports a failed write one time to
    /// each open file, and the writer must still see it: a commit whose write
    /// failed must not be acknowledged.
    fn sync_active_segment(&self) -> Result<()> {
        if !self.config.sync_on_flush {
            return Ok(());
        }
        let path = self.segment_path(self.current_segment_id.load(Ordering::Relaxed));
        match OpenOptions::new().append(true).open(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            opened => opened.and_then(|file| file.sync_data()),
        }
        .map_err(|e| {
            Error::Storage(StorageError::IoError(format!(
                "Failed to sync WAL segment {}: {e}",
                path.display()
            )))
        })
    }

    /// Take over a segment of an earlier process that startup has read.
    ///
    /// The last segment of a process has no metadata file, because nothing
    /// sealed it. Without one the log could never delete the segment.
    pub(crate) fn adopt_segment(&self, segment_id: u64, entries: &[WalEntry]) -> Result<()> {
        for entry in entries {
            self.retention.note(entry, segment_id);
        }
        if entries.is_empty() || self.read_segment_metadata(segment_id).is_some() {
            return Ok(());
        }
        let lsns = || entries.iter().map(|entry| entry.lsn.0);
        // A constraint record can be a copy with an LSN from long before.
        let min = entries
            .iter()
            .filter(|entry| {
                !matches!(
                    entry.operation,
                    WalOperation::DeclareUniqueConstraint { .. }
                        | WalOperation::DropUniqueConstraint { .. }
                )
            })
            .map(|entry| entry.lsn.0)
            .min();
        let (Some(first), Some(max)) = (lsns().min(), lsns().max()) else {
            return Ok(());
        };
        self.write_segment_metadata(segment_id, min.unwrap_or(first), max, entries.len() as u64)
    }

    /// Record the unique-constraint records among `entries`, which are on disk
    /// in the active segment.
    fn note_constraint_records(&self, entries: &[PendingEntry]) {
        for entry in entries {
            // The operation type follows the fixed-size entry header.
            let op_type = entry.data.get(WAL_ENTRY_HEADER_SIZE);
            if op_type.is_some_and(|op_type| is_constraint_record(*op_type))
                && let Ok((parsed, _)) =
                    parse_entry_at(&entry.data, 0, WAL_VERSION_CREATE_VERSION_ID)
            {
                let segment_id = self.current_segment_id.load(Ordering::Relaxed);
                self.retention.note(&parsed, segment_id);
            }
        }
    }

    /// Copy the constraint records that recovery needs from `segment_ids` to the
    /// active segment, and sync it.
    ///
    /// A copy keeps its LSN, so its place among later records does not change.
    #[cfg(not(target_arch = "wasm32"))]
    fn copy_constraint_records(&self, segment_ids: &[u64]) -> Result<()> {
        {
            let mut writer_guard = self.lock_writer_bounded(WriterSite::KeyRotation)?;
            let records = self.retention.constraint_records_in(segment_ids);
            if records.is_empty() {
                return Ok(());
            }
            let copies = records
                .iter()
                .map(|record| {
                    let mut data = Vec::new();
                    serialize_operation_into(
                        record.lsn,
                        record.timestamp,
                        &record.operation,
                        &mut data,
                    )?;
                    Ok(PendingEntry::new_async(record.lsn, data))
                })
                .collect::<Result<Vec<_>>>()?;
            self.ensure_segment_open(&mut writer_guard)?;
            // The segment does not hold the history around a copy, so the copies
            // do not count in its LSN range.
            let min = self.current_segment_min_lsn.load(Ordering::Relaxed);
            let stats =
                self.write_batch_locked(&mut writer_guard, &copies, true, Instant::now())?;
            if !stats.segment_rotated {
                self.current_segment_min_lsn.store(min, Ordering::Relaxed);
            }
        }
        self.sync_all_segments()
    }

    /// The manifest LSN that decides which segments the log can delete.
    pub(crate) fn snapshot_lsn(&self) -> &Arc<SnapshotLsn> {
        self.retention.snapshot_lsn()
    }

    /// Truncate WAL segments up to the specified LSN.
    ///
    /// This removes all segments where `max_lsn < truncate_lsn`. The current
    /// active segment is never removed.
    ///
    /// # Arguments
    ///
    /// * `truncate_lsn` - Remove segments with max_lsn strictly less than this
    ///
    /// # Returns
    ///
    /// The number of segments removed.
    ///
    /// # Safety
    ///
    /// This method should only be called after confirming that all operations
    /// up to `truncate_lsn` have been durably persisted to cold storage.
    /// The key invariant is: `truncate_lsn <= cold_storage.get_flushed_lsn()`
    pub fn truncate_to_lsn(&self, truncate_lsn: LSN) -> Result<usize> {
        let current_id = self.current_segment_id.load(Ordering::Relaxed);
        let mut removed_count = 0;

        // Remove old segments in a single pass without allocating an intermediate vector
        if let Ok(entries) = std::fs::read_dir(&self.config.wal_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "log")
                    && let Some(segment_id) = path
                        .file_stem()
                        .and_then(|s| s.to_string_lossy().parse::<u64>().ok())
                    && segment_id < current_id
                {
                    // Remove if all entries in segment are before the
                    // truncate point. No metadata file: be conservative and
                    // don't remove.
                    let removable_max_lsn = self
                        .read_segment_metadata(segment_id)
                        .map(|m| m.max_lsn.0)
                        .filter(|max| *max < truncate_lsn.0);

                    if let Some(max_lsn) = removable_max_lsn {
                        // Remove segment file
                        if std::fs::remove_file(&path).is_ok() {
                            removed_count += 1;
                            // Record the truncation watermark so
                            // `get_replication_min_lsn` keeps answering
                            // correctly even once no sealed segment (and
                            // hence no metadata file) remains.
                            self.truncated_up_to_lsn
                                .fetch_max(max_lsn, Ordering::Relaxed);
                        }
                        // Remove metadata file
                        let meta_path = self.segment_meta_path(segment_id);
                        let _ = std::fs::remove_file(&meta_path);
                    }
                }
            }
        }

        Ok(removed_count)
    }

    /// Get information about all WAL segments.
    ///
    /// Returns a list of (segment_id, metadata) for all segments that have
    /// metadata files. Segments without metadata are not included.
    pub fn list_segments_with_metadata(&self) -> Vec<(u64, SegmentMetadata)> {
        let mut segments = Vec::with_capacity(16); // ⚡ Bolt Optimization: Pre-allocate space for WAL segment metadata to prevent small heap reallocations when reading directories.

        if let Ok(entries) = std::fs::read_dir(&self.config.wal_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "log")
                    && let Some(segment_id) = path
                        .file_stem()
                        .and_then(|s| s.to_string_lossy().parse::<u64>().ok())
                    && let Some(metadata) = self.read_segment_metadata(segment_id)
                {
                    segments.push((segment_id, metadata));
                }
            }
        }

        segments.sort_by_key(|(id, _)| *id);
        segments
    }

    /// Get the minimum LSN that is still in the WAL.
    ///
    /// This can be used to determine what LSN to start recovery from.
    /// Returns `None` if no segments exist or no segments have metadata.
    pub fn get_min_lsn(&self) -> Option<LSN> {
        self.list_segments_with_metadata()
            .into_iter()
            .map(|(_, meta)| meta.min_lsn)
            .min()
    }

    /// The minimum LSN still available to the replication feed (Issue #3355
    /// review): like [`Self::get_min_lsn`], but truncation-aware. Once
    /// [`Self::truncate_to_lsn`] has removed EVERY sealed segment,
    /// `get_min_lsn` returns `None` -- indistinguishable from a fresh WAL --
    /// while history genuinely is gone; this method answers
    /// `truncated_up_to + 1` in that case so the feed reports
    /// `ResyncRequired` instead of handing a lagging replica a silently
    /// gapped batch. `None` still means "nothing ever truncated, no sealed
    /// metadata": every LSN is satisfiable (modulo the active segment, which
    /// the feed's gap-withholding covers).
    ///
    /// A segment that stays for its constraint record can have a gap after it.
    /// The feed cannot serve across that gap, so only the segments after the
    /// last gap count.
    pub fn get_replication_min_lsn(&self) -> Option<LSN> {
        let truncated = self.truncated_up_to_lsn.load(Ordering::Relaxed);
        let first = self.first_segment_after_gaps();
        let min = self
            .list_segments_with_metadata()
            .into_iter()
            .filter(|(id, _)| *id >= first)
            .map(|(_, metadata)| metadata.min_lsn)
            .min();
        match min {
            Some(min) => Some(min),
            None if truncated > 0 => Some(LSN(truncated.saturating_add(1))),
            None => None,
        }
    }

    /// The first segment of the unbroken run of ids that ends at the newest one.
    fn first_segment_after_gaps(&self) -> u64 {
        let mut ids: Vec<u64> = super::segment_reader::sorted_segment_paths(&self.config.wal_dir)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        ids.reverse();
        let run = ids.windows(2).take_while(|pair| pair[1] + 1 == pair[0]);
        let last = run.count();
        ids.get(last).copied().unwrap_or(0)
    }

    /// Best-known maximum LSN actually written to disk (Issue #3355
    /// replication observability): the max of every sealed segment's
    /// recorded `max_lsn` and the currently-active segment's in-progress
    /// high-water mark (`current_segment_max_lsn`, updated after each flush
    /// writes/fsyncs a batch — see [`Self::flush`]).
    ///
    /// This is an approximation for telemetry (`entries_behind`/lag
    /// reporting), not a durability guarantee: under a non-synchronous
    /// durability mode the active segment's tracked max can be updated
    /// slightly ahead of an fsync. Callers needing the durability-guaranteed
    /// view should rely on [`Self::read_from`] instead, which only ever
    /// returns entries actually decodable from segment files.
    pub fn get_max_flushed_lsn(&self) -> Option<LSN> {
        let current_max = self.current_segment_max_lsn.load(Ordering::Relaxed);
        let mut best = if current_max > 0 {
            Some(LSN(current_max))
        } else {
            None
        };
        for (_, meta) in self.list_segments_with_metadata() {
            best = Some(match best {
                Some(b) if b.0 >= meta.max_lsn.0 => b,
                _ => meta.max_lsn,
            });
        }
        best
    }

    /// Flush a batch of entries to disk.
    ///
    /// Entries should already be sorted by LSN.
    ///
    /// The caller drained `entries` before this call, outside the writer
    /// lock. A concurrent `flush_drained` cannot see them until this call
    /// writes them. Code that drains a shared ring buffer uses
    /// `flush_drained` or `flush_drained_background`, which drain under the
    /// lock.
    ///
    /// # Arguments
    ///
    /// * `entries` - Entries to flush (will be consumed)
    /// * `sync` - Whether to fsync after writing
    ///
    /// # Returns
    ///
    /// Statistics about the flush operation.
    pub fn flush(&self, entries: Vec<PendingEntry>, sync: bool) -> Result<FlushStats> {
        if entries.is_empty() {
            return Ok(FlushStats::default());
        }

        let start = Instant::now();
        // Waits with no bound, like the background flusher (Issue #3798).
        // Foreground callers that drain the ring use `flush_drained`.
        let result = match self.writer.lock(WriterSite::BackgroundFlush) {
            Ok(mut writer_guard) => {
                self.write_batch_locked(&mut writer_guard, &entries, sync, start)
            }
            Err(e) => Err(Error::Storage(StorageError::WalError { reason: e.0 })),
        };
        Self::complete_entries(entries, result)
    }

    /// Take the segment writer lock with a bound, then flush what `drain`
    /// returns (Issue #3804).
    ///
    /// For foreground callers. `drain` runs only after the lock is held. If
    /// the lock times out, `drain` does not run and no entry leaves the ring
    /// buffer. An empty drain returns empty stats.
    pub(crate) fn flush_drained<D>(
        &self,
        site: WriterSite,
        sync: bool,
        drain: D,
    ) -> Result<FlushStats>
    where
        D: FnOnce() -> Vec<PendingEntry>,
    {
        let start = Instant::now();
        let writer_guard = self.lock_writer_bounded(site)?;
        self.drain_and_write_locked(writer_guard, sync, drain, start)
    }

    /// Sync every segment that may not be on disk, whatever `sync_on_flush` says.
    ///
    /// # Errors
    ///
    /// Fails when the segment writer lock is not free within the bound, or when
    /// a sync fails. The next call then syncs the same segments again.
    pub(crate) fn sync_all_segments(&self) -> Result<()> {
        let sync_failed =
            |e| Error::Storage(StorageError::IoError(format!("Failed to sync WAL: {e}")));
        let writer_guard = self.lock_writer_bounded(WriterSite::Flush)?;
        writer_guard.set_phase(WriterPhase::Fsync);
        let active = self.current_segment_id.load(Ordering::Relaxed);
        let first = self.first_unsynced_segment.load(Ordering::Relaxed);
        for segment_id in first..active {
            match OpenOptions::new()
                .write(true)
                .open(self.segment_path(segment_id))
            {
                Ok(segment) => segment.sync_data().map_err(sync_failed)?,
                // Truncation or retention removed it.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(sync_failed(e)),
            }
        }
        let sync_guard = self.sync_handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = sync_guard.as_ref() {
            file.sync_data().map_err(sync_failed)?;
        }
        // The active segment can get entries after this, so it is not done.
        self.first_unsynced_segment.store(active, Ordering::Relaxed);
        Ok(())
    }

    /// Take the segment writer lock with no bound, then flush what `drain`
    /// returns.
    ///
    /// For the background flusher, which waits with no bound because it is
    /// the thread that does the I/O (Issue #3798).
    ///
    /// Every drainer must drain under the writer lock and hold it until the
    /// drained entries are written. A drained entry is in neither the ring
    /// nor the segment until then. `flush()` takes the writer lock before it
    /// drains, so if a background cycle drained outside the lock, `flush()`
    /// could find the ring empty and return before an earlier append was on
    /// disk (`tests/havoc_loom_wal_flush_durability.rs`).
    pub(crate) fn flush_drained_background<D>(&self, sync: bool, drain: D) -> Result<FlushStats>
    where
        D: FnOnce() -> Vec<PendingEntry>,
    {
        let start = Instant::now();
        let writer_guard = self
            .writer
            .lock(WriterSite::BackgroundFlush)
            .map_err(|e| Error::Storage(StorageError::WalError { reason: e.0 }))?;
        self.drain_and_write_locked(writer_guard, sync, drain, start)
    }

    /// Run `drain` and write its entries under a held segment writer lock.
    /// An empty drain returns empty stats.
    fn drain_and_write_locked<D>(
        &self,
        mut writer_guard: SegmentGuard<'_>,
        sync: bool,
        drain: D,
        start: Instant,
    ) -> Result<FlushStats>
    where
        D: FnOnce() -> Vec<PendingEntry>,
    {
        let entries = drain();
        if entries.is_empty() {
            return Ok(FlushStats::default());
        }
        let result = self.write_batch_locked(&mut writer_guard, &entries, sync, start);
        drop(writer_guard);
        Self::complete_entries(entries, result)
    }

    /// Notify every entry of the flush result.
    ///
    /// An error goes to every entry. Without it, threads that wait on these
    /// entries would hang forever.
    fn complete_entries(
        entries: Vec<PendingEntry>,
        result: Result<FlushStats>,
    ) -> Result<FlushStats> {
        match result {
            Ok(stats) => {
                for entry in entries {
                    entry.notify_completion();
                }
                Ok(stats)
            }
            Err(e) => {
                let error_msg = e.to_string();
                for entry in entries {
                    entry.notify_error(&error_msg);
                }
                Err(e)
            }
        }
    }

    /// Write `entries` to the active segment under a held segment writer lock.
    fn write_batch_locked(
        &self,
        writer_guard: &mut SegmentGuard<'_>,
        entries: &[PendingEntry],
        sync: bool,
        start: Instant,
    ) -> Result<FlushStats> {
        // Ensure segment is open
        self.ensure_segment_open(writer_guard)?;

        // Capture start size for rollback on sync failure (Phantom Commit Prevention)
        let start_size = self.current_segment_size.load(Ordering::Relaxed);

        let mut bytes_written = 0usize;

        // Track LSN range for this batch (ADR-0025)
        let mut batch_min_lsn = u64::MAX;
        let mut batch_max_lsn = 0u64;

        // Resolve the CURRENT WAL DEK cipher once, under the writer lock, so
        // every entry in this batch is encrypted under the same generation as
        // the segment header stamped by `ensure_segment_open` above (Issue
        // #3617). A force-roll advances the keyring's current generation only
        // while holding this same lock, so a batch can never be split across
        // two generations.
        let batch_cipher = self
            .config
            .wal_keyring
            .load()
            .as_ref()
            .and_then(|k| k.current())
            .map(|(cipher, _version)| cipher);

        // Write all entries
        writer_guard.set_phase(WriterPhase::Write);
        {
            let writer = writer_guard.as_mut().ok_or_else(|| {
                Error::Storage(StorageError::WalError {
                    reason: "WAL writer not initialized".to_string(),
                })
            })?;

            for entry in entries {
                // Track LSN range
                batch_min_lsn = batch_min_lsn.min(entry.lsn.0);
                batch_max_lsn = batch_max_lsn.max(entry.lsn.0);

                // When a cipher is present, encrypt the entry and prepend a
                // 4-byte LE length prefix so the reader knows how many bytes
                // each encrypted entry occupies. Without a cipher, write the
                // raw entry data directly (no allocation, zero overhead).
                let write_data: Cow<'_, [u8]> = if let Some(ref cipher) = batch_cipher {
                    let encrypted =
                        crate::encryption::wal_encryption::encrypt_wal_payload(&entry.data, cipher)
                            .map_err(|e| Error::Storage(StorageError::Encryption(e.to_string())))?;
                    // Prepend 4-byte LE length of the encrypted block
                    let len_bytes = (encrypted.len() as u32).to_le_bytes();
                    let mut framed = Vec::with_capacity(4 + encrypted.len());
                    framed.extend_from_slice(&len_bytes);
                    framed.extend_from_slice(&encrypted);
                    Cow::Owned(framed)
                } else {
                    Cow::Borrowed(&entry.data)
                };

                writer.write_all(&write_data).map_err(|e| {
                    Error::Storage(StorageError::IoError(format!(
                        "Failed to write WAL entry: {e}"
                    )))
                })?;
                bytes_written += write_data.len();
            }

            // Flush buffer to OS
            writer.flush().map_err(|e| {
                Error::Storage(StorageError::IoError(format!(
                    "Failed to flush WAL buffer: {e}"
                )))
            })?;
        }

        // Update segment LSN tracking (ADR-0025)
        // Use fetch_min/fetch_max for atomic updates
        self.current_segment_min_lsn
            .fetch_min(batch_min_lsn, Ordering::Relaxed);
        self.current_segment_max_lsn
            .fetch_max(batch_max_lsn, Ordering::Relaxed);
        self.current_segment_entry_count
            .fetch_add(entries.len() as u64, Ordering::Relaxed);

        // Sync to disk if requested
        if sync && self.config.sync_on_flush {
            writer_guard.set_phase(WriterPhase::Fsync);
            #[cfg(test)]
            self.test_stall_point();
            let sync_guard = self.sync_handle.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref sync_file) = *sync_guard
                && let Err(e) = sync_file.sync_data()
            {
                // 🛡️ CRITICAL: If sync fails, we MUST truncate the file back to start_size.
                // Otherwise, the data we just wrote to the OS cache remains in the file
                // but we return an error to the client. If the system restarts, this "failed"
                // transaction would be replayed (Phantom Commit).
                //
                // We use the writer_guard to access the underlying file since it is still locked.
                if let Some(writer) = writer_guard.as_mut() {
                    // writer.flush() was already called above, so data is in the file (OS cache).
                    // We get the mutable reference to the inner File to truncate it.
                    let file = writer.get_mut();

                    // Attempt truncation. If this fails, we are in a very bad state (likely disk failure),
                    // but we must try to rollback the phantom data.
                    if let Err(trunc_err) = file.set_len(start_size) {
                        // We can't do much if truncation fails, but we log it critically.
                        super::log_wal_diagnostic(&format!(
                            "CRITICAL: Failed to truncate WAL segment after sync failure. \
                             Data consistency may be compromised. Error: {trunc_err}"
                        ));
                    } else {
                        // Truncation succeeded. We successfully prevented a phantom commit.
                        // The file size is now restored to start_size.

                        // 🛡️ CRITICAL: We must also reset the file cursor (seek) back to start_size.
                        // set_len() truncates the file but leaves the cursor at the end of the failed write.
                        // If we don't seek, the next write will start after the hole, creating a sparse file.
                        if let Err(seek_err) = file.seek(SeekFrom::Start(start_size)) {
                            super::log_wal_diagnostic(&format!(
                                "CRITICAL: Failed to seek WAL segment after sync failure. \
                                 Data consistency may be compromised. Error: {seek_err}"
                            ));
                        }

                        // Reset in-memory size to match file state (defensive, though flush updates it later)
                        self.current_segment_size
                            .store(start_size, Ordering::Relaxed);
                    }
                }

                return Err(Error::Storage(StorageError::IoError(format!(
                    "Failed to sync WAL: {e}"
                ))));
            }
        }

        // Update size
        self.current_segment_size
            .fetch_add(bytes_written as u64, Ordering::Relaxed);

        self.note_constraint_records(entries);

        // Check for rotation
        let segment_rotated = self.maybe_rotate_segment(writer_guard)?;

        // Update metrics
        self.total_entries_flushed
            .fetch_add(entries.len() as u64, Ordering::Relaxed);
        self.total_bytes_written
            .fetch_add(bytes_written as u64, Ordering::Relaxed);
        self.total_flushes.fetch_add(1, Ordering::Relaxed);

        Ok(FlushStats {
            entries_flushed: entries.len(),
            bytes_written,
            flush_duration: start.elapsed(),
            segment_rotated,
        })
    }

    /// Get total entries flushed.
    #[inline]
    pub fn total_entries_flushed(&self) -> u64 {
        self.total_entries_flushed.load(Ordering::Relaxed)
    }

    /// Get total bytes written.
    #[inline]
    pub fn total_bytes_written(&self) -> u64 {
        self.total_bytes_written.load(Ordering::Relaxed)
    }

    /// Get total flushes performed.
    #[inline]
    pub fn total_flushes(&self) -> u64 {
        self.total_flushes.load(Ordering::Relaxed)
    }

    /// Get current segment ID.
    #[inline]
    pub fn current_segment_id(&self) -> u64 {
        self.current_segment_id.load(Ordering::Relaxed)
    }

    /// Get current segment size.
    #[inline]
    pub fn current_segment_size(&self) -> u64 {
        self.current_segment_size.load(Ordering::Relaxed)
    }

    /// Get the WAL directory.
    pub fn wal_dir(&self) -> &Path {
        &self.config.wal_dir
    }

    /// Delete every sealed old-generation WAL segment during a key rotation
    /// (Issue #3617), identified by HEADER — a legacy header (no key_version) or
    /// a keyversioned header whose `key_version != keep_key_version`.
    ///
    /// Returns the number of `.log` files removed. The active segment
    /// (`current_segment_id`) is never removed. Unlike
    /// [`truncate_to_lsn`](Self::truncate_to_lsn), this does NOT require a
    /// companion `.meta` file (an un-rotated active segment closed by a prior
    /// shutdown has none), so it can retire the pre-rotation tail that
    /// `truncate_to_lsn` would conservatively keep.
    ///
    /// # Safety
    ///
    /// The caller MUST have already captured every old-generation entry in a
    /// durable snapshot outside the WAL (the index manifest, persisted BEFORE
    /// the rotation ledger was written), so deleting these segments loses
    /// nothing. A snapshot does not hold the unique constraints, so this copies
    /// their records to the active segment first. The forward driver and crash-resume both guarantee this.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn retire_old_generation_segments(&self, keep_key_version: u32) -> Result<usize> {
        let current_id = self.current_segment_id.load(Ordering::Relaxed);
        let old: Vec<(u64, PathBuf)> =
            super::segment_reader::sorted_segment_paths(&self.config.wal_dir)
                .into_iter()
                // Never remove the active segment.
                .filter(|(segment_id, _)| *segment_id < current_id)
                .filter(|(_, path)| match Self::read_segment_header_id(path) {
                    Some((_, Some(kv))) => kv != keep_key_version,
                    // Legacy header (pre-#3617) = old generation.
                    Some((_, None)) => true,
                    // Unreadable/empty header: leave it (defensive).
                    None => false,
                })
                .collect();
        let old_ids: Vec<u64> = old.iter().map(|(segment_id, _)| *segment_id).collect();
        self.copy_constraint_records(&old_ids)?;

        let mut removed = 0usize;
        for (segment_id, path) in old {
            // DEFECT #3617-PR2: a `remove_file` failure MUST propagate, not
            // be swallowed. Swallowing it let the rotation driver report
            // success (and clear the ledger) while a stranded old-DEK
            // segment remained on disk — after the operator dropped the old
            // MEK it could no longer be decrypted, wedging startup and
            // leaving the DB permanently unopenable. A NotFound race (the
            // file was already removed) is benign and treated as removed;
            // any other error propagates so the caller leaves the ledger
            // pending for a later resume.
            match std::fs::remove_file(&path) {
                Ok(()) => removed += 1,
                // Already gone (benign race): treat as retired.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(StorageError::IoError(format!(
                        "Failed to retire old-generation WAL segment {path:?}: {e}"
                    ))
                    .into());
                }
            }
            let _ = std::fs::remove_file(self.segment_meta_path(segment_id));
        }
        Ok(removed)
    }

    /// Whether EVERY on-disk `.log` segment is a keyversioned segment
    /// stamped with `key_version` (Issue #3617).
    ///
    /// The rotation driver's "old generation fully retired" signal: it returns
    /// `false` if any segment carries a legacy header (no key_version — a
    /// pre-#3617 segment) or a different key_version (an old generation). A file
    /// whose header cannot be read yet (a freshly created segment whose buffered
    /// header has not been flushed to disk) is skipped, not treated as old — so
    /// the just-opened new-generation segment never blocks completion. An empty
    /// directory trivially satisfies the check.
    pub fn all_segments_use_key_version(&self, key_version: u32) -> bool {
        if let Ok(entries) = std::fs::read_dir(&self.config.wal_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|ext| ext != "log") {
                    continue;
                }
                match Self::read_segment_header_id(&path) {
                    // A keyversioned segment: old generation iff its version differs.
                    Some((_, Some(kv))) if kv != key_version => {
                        return false;
                    }
                    // A legacy header (no key_version) is a pre-rotation generation.
                    Some((_, None)) => return false,
                    // New-generation segment, or an unreadable/not-yet-flushed
                    // fresh segment header — neither blocks completion.
                    _ => {}
                }
            }
        }
        true
    }
}

/// Signal for requesting immediate flush.
pub struct FlushSignal {
    /// Flag indicating flush is requested.
    requested: AtomicBool,
    /// Mutex for condvar.
    mutex: Mutex<()>,
    /// Condition variable for waiting.
    condvar: Condvar,
}

impl FlushSignal {
    /// Create a new flush signal.
    pub fn new() -> Self {
        Self {
            requested: AtomicBool::new(false),
            mutex: Mutex::new(()),
            condvar: Condvar::new(),
        }
    }

    /// Request an immediate flush.
    pub fn request_flush(&self) {
        // 👺 HAVOC FIX: Must acquire the mutex before notifying condvar
        // to prevent a "lost wakeup" race condition where a waiter checks
        // the flag just before we set it, and we notify before they sleep.
        let _guard = self.mutex.lock().unwrap_or_else(|e| e.into_inner());
        self.requested.store(true, Ordering::Release);
        self.condvar.notify_all();
    }

    /// Check if flush was requested and clear the flag.
    pub fn take_request(&self) -> bool {
        self.requested.swap(false, Ordering::AcqRel)
    }

    /// Wait for flush request with timeout.
    ///
    /// Returns true if a flush was requested, false if timeout occurred.
    /// Handles spurious wakeups by checking the actual requested flag.
    pub fn wait_for_request(&self, timeout: Duration) -> bool {
        let guard = self.mutex.lock().unwrap_or_else(|e| e.into_inner());

        if self.requested.load(Ordering::Acquire) {
            return true;
        }

        let (_guard, _result) = self
            .condvar
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|e| e.into_inner());

        // Only return true if actually requested, regardless of spurious wakeups
        // or timeout status. This is the source of truth.
        self.requested.load(Ordering::Acquire)
    }
}

impl Default for FlushSignal {
    fn default() -> Self {
        Self::new()
    }
}

/// Background flush thread handle.
pub struct FlushThread {
    /// Thread handle.
    handle: Option<JoinHandle<()>>,
    /// Shutdown signal.
    shutdown: Arc<AtomicBool>,
    /// Flush signal.
    flush_signal: Arc<FlushSignal>,
}

impl FlushThread {
    /// Start a new background flush thread.
    ///
    /// The thread will periodically drain entries from the provided drain
    /// function and flush them to the coordinator.
    pub fn start<F>(
        coordinator: Arc<FlushCoordinator>,
        drain_fn: F,
        flush_interval: Duration,
    ) -> Self
    where
        F: Fn() -> Vec<PendingEntry> + Send + 'static,
    {
        let shutdown = Arc::new(AtomicBool::new(false));
        let flush_signal = Arc::new(FlushSignal::new());

        let shutdown_clone = Arc::clone(&shutdown);
        let signal_clone = Arc::clone(&flush_signal);

        let handle = thread::spawn(move || {
            while !shutdown_clone.load(Ordering::Acquire) {
                // Wait for flush interval or signal
                let _ = signal_clone.wait_for_request(flush_interval);

                // Clear any pending request
                signal_clone.take_request();

                // Drain and flush under the writer lock, so a concurrent
                // flush cannot miss entries this thread has drained.
                if let Err(e) = coordinator.flush_drained_background(true, &drain_fn) {
                    super::log_wal_diagnostic(&format!("WAL flush error: {e:?}"));
                }
            }

            // Final flush on shutdown
            let _ = coordinator.flush_drained_background(true, &drain_fn);
        });

        Self {
            handle: Some(handle),
            shutdown,
            flush_signal,
        }
    }

    /// Request an immediate flush.
    pub fn request_flush(&self) {
        self.flush_signal.request_flush();
    }

    /// Shutdown the flush thread.
    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.flush_signal.request_flush(); // Wake up the thread

        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for FlushThread {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests;
