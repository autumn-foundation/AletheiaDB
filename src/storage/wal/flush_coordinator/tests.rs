use super::super::LSN;
use super::*;
use tempfile::tempdir;

fn create_test_entry(lsn: u64, data: &[u8]) -> PendingEntry {
    PendingEntry::new_async(LSN(lsn), data.to_vec())
}

/// Regression test for Issue #3423: the coordinator must never append
/// to an existing segment whose header version differs from the version
/// this writer emits (mixed-version segments fail CRC/parsing on replay
/// because the parse version comes solely from the file header).
#[test]
fn test_ensure_segment_open_rolls_past_mismatched_version_segment() {
    use crate::core::id::NodeId;
    use crate::core::interning::GLOBAL_INTERNER;
    use crate::core::property::PropertyMap;
    use crate::core::provenance::Provenance;
    use crate::core::temporal::time;
    use crate::storage::wal::segment_reader::{WAL_VERSION_PROVENANCE, read_entries_from_dir};
    use crate::storage::wal::serialization::{OP_CREATE_NODE, serialize_entry_into};
    use crate::storage::wal::{WalEntry, WalOperation};

    let dir = tempdir().unwrap();

    // Hand-write a genuine v3-header segment at id 1 containing one valid,
    // provenance-less CreateNode with a RAW 4-byte interner-id label (the
    // pre-#3506 label encoding). We build it by hand rather than via the
    // modern serializer, which now writes string labels at v13 — a v13 body
    // under a v3 header would not replay. A provenance-less entry's other
    // bytes are identical across the v3/v5 payload formats, so this file
    // replays cleanly as v3.
    let legacy_label = GLOBAL_INTERNER.intern("Legacy").unwrap();
    let legacy_ts = time::now();
    let mut old_bytes = Vec::new();
    old_bytes.extend_from_slice(&LSN(1).0.to_le_bytes());
    legacy_ts.serialize_into(&mut old_bytes);
    let cs = old_bytes.len();
    old_bytes.extend_from_slice(&[0u8; 4]);
    old_bytes.push(OP_CREATE_NODE);
    old_bytes.extend_from_slice(&NodeId::new(1).unwrap().as_u64().to_le_bytes());
    old_bytes.extend_from_slice(&legacy_label.as_u32().to_le_bytes()); // raw id label
    PropertyMap::new().serialize_into(&mut old_bytes).unwrap();
    legacy_ts.serialize_into(&mut old_bytes);
    old_bytes.push(0u8); // provenance: absent
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&old_bytes[0..20]);
    hasher.update(&old_bytes[cs + 4..]);
    old_bytes[cs..cs + 4].copy_from_slice(&hasher.finalize().to_le_bytes());
    let mut v3_segment = Vec::new();
    v3_segment.extend_from_slice(&WAL_MAGIC);
    v3_segment.push(WAL_VERSION_PROVENANCE);
    v3_segment.extend_from_slice(&old_bytes);
    let old_path = dir.path().join("000001.log");
    std::fs::write(&old_path, &v3_segment).unwrap();

    let config = FlushCoordinatorConfig::new(dir.path());
    let coordinator = FlushCoordinator::new(config).unwrap();

    // Simulate under-reported segment-id allocation (Issue #3423): a
    // failed directory scan (or an externally placed / partially
    // restored segment) leaves the counter below an existing file, so
    // the next allocation collides with the v3 segment. Without the
    // header-version check this would take the append-to-existing path.
    coordinator.current_segment_id.store(0, Ordering::Relaxed);

    // Flush an entry whose provenance carries an authenticated
    // principal (bytes only parseable under the v5 payload format).
    let new_entry = WalEntry::new(
        LSN(2),
        WalOperation::CreateNode {
            version_id: None,
            node_id: NodeId::new(2).unwrap(),
            label: GLOBAL_INTERNER.intern("Modern").unwrap(),
            properties: PropertyMap::new(),
            valid_from: time::now(),
            provenance: Some(
                Provenance::builder()
                    .source("test")
                    .principal("alice")
                    .build()
                    .unwrap(),
            ),
        },
    );
    let mut new_bytes = Vec::new();
    serialize_entry_into(&new_entry, &mut new_bytes).unwrap();
    coordinator
        .flush(vec![PendingEntry::new_async(LSN(2), new_bytes)], true)
        .unwrap();

    // The v3 segment must be byte-for-byte untouched...
    assert_eq!(
        std::fs::read(&old_path).unwrap(),
        v3_segment,
        "existing v3 segment must not be appended to"
    );

    // ...the write must have rolled forward to a fresh segment with the
    // current writer (v13 string-labels) header...
    assert_eq!(coordinator.current_segment_id(), 2);
    let new_segment = std::fs::read(dir.path().join("000002.log")).unwrap();
    assert_eq!(&new_segment[0..4], &WAL_MAGIC);
    assert_eq!(new_segment[4], WAL_VERSION_CREATE_VERSION_ID);

    // ...and a full-directory replay succeeds, with the new entry's
    // principal intact.
    let replayed = read_entries_from_dir(dir.path(), LSN(0)).unwrap();
    assert_eq!(replayed.len(), 2, "both segments must replay");
    match &replayed[1].operation {
        WalOperation::CreateNode { provenance, .. } => {
            let p = provenance.as_ref().expect("provenance must survive replay");
            assert_eq!(p.principal(), Some("alice"));
            assert_eq!(p.source(), Some("test"));
        }
        other => panic!("unexpected replayed operation: {other:?}"),
    }
}

/// A version-matching existing segment IS appended to (the roll-forward
/// must not trigger for same-version segments).
#[test]
fn test_ensure_segment_open_appends_to_version_matching_segment() {
    let dir = tempdir().unwrap();
    let config = FlushCoordinatorConfig::new(dir.path());

    // First coordinator writes a v5 segment at id 1.
    {
        let coordinator = FlushCoordinator::new(config.clone()).unwrap();
        coordinator
            .flush(vec![create_test_entry(1, b"first")], true)
            .unwrap();
    }
    let path = dir.path().join("000001.log");
    let len_before = std::fs::metadata(&path).unwrap().len();

    // Second coordinator with an under-reported counter must reuse it:
    // the header version matches what this writer emits.
    let coordinator = FlushCoordinator::new(config).unwrap();
    coordinator.current_segment_id.store(0, Ordering::Relaxed);
    coordinator
        .flush(vec![create_test_entry(2, b"second")], true)
        .unwrap();

    assert_eq!(coordinator.current_segment_id(), 1);
    let len_after = std::fs::metadata(&path).unwrap().len();
    assert!(
        len_after > len_before,
        "version-matching segment must be appended to in place"
    );
    assert!(
        !dir.path().join("000002.log").exists(),
        "no roll-forward for a version-matching segment"
    );
}

/// Regression test for Issue #3423 (secondary hardening): a genuine I/O
/// failure while scanning the WAL directory for existing segments must
/// **propagate** rather than being swallowed and silently defaulting the
/// segment-id counter to 0. Defaulting to 0 after a failed scan is one of
/// the ways the writer can land on a stale/existing segment; failing loud
/// lets the operator see the problem instead of risking a poisoned
/// mixed-version segment.
#[test]
fn test_initialize_from_existing_propagates_real_io_error() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    let config = FlushCoordinatorConfig::new(&wal_dir);

    // `new()` creates the directory and scans it successfully.
    let coordinator = FlushCoordinator::new(config).unwrap();

    // Now replace the WAL directory with a regular FILE at the same path.
    // `read_dir` on a non-directory fails with a real I/O error (NOT
    // `NotFound`), which the scan must surface rather than swallow.
    std::fs::remove_dir_all(&wal_dir).unwrap();
    std::fs::write(&wal_dir, b"not a directory").unwrap();

    let result = coordinator.initialize_from_existing();
    assert!(
        result.is_err(),
        "a real read_dir I/O error must propagate, not silently default to segment id 0"
    );
}

/// The first-run case -- the WAL directory does not exist yet -- must NOT
/// be treated as an error: a missing directory is normal on a fresh data
/// dir and must still succeed with segment id 0.
#[test]
fn test_initialize_from_existing_missing_dir_is_ok() {
    let dir = tempdir().unwrap();
    let wal_dir = dir.path().join("wal");
    let config = FlushCoordinatorConfig::new(&wal_dir);

    // `new()` creates the directory; remove it entirely so the scan hits
    // a genuinely absent directory (`NotFound`).
    let coordinator = FlushCoordinator::new(config).unwrap();
    std::fs::remove_dir_all(&wal_dir).unwrap();
    assert!(!wal_dir.exists());

    let result = coordinator.initialize_from_existing();
    assert!(
        result.is_ok(),
        "a missing WAL directory (first run) must succeed, not error"
    );
    assert_eq!(
        coordinator.current_segment_id.load(Ordering::Relaxed),
        0,
        "an absent WAL directory yields segment id 0"
    );
}

/// Regression test for Issue #3423 (secondary hardening): a per-entry
/// iteration error yielded partway through the WAL-directory scan must
/// **propagate**, not be swallowed by `.flatten()`. Swallowing it could
/// skip an existing segment, under-report the max id, and default the
/// writer toward segment id 0. Exercised directly on the extracted
/// `scan_max_segment_id` helper with a synthetic mid-iteration I/O error,
/// since a genuine `ReadDir::next()` error is not portably injectable.
#[test]
fn test_scan_max_segment_id_propagates_per_entry_error() {
    let wal_dir = Path::new("/some/wal");

    // A well-formed listing with an I/O error yielded between valid
    // entries must surface the error, not skip past it.
    let entries: Vec<std::io::Result<PathBuf>> = vec![
        Ok(wal_dir.join("000001.log")),
        Err(std::io::Error::other("simulated readdir failure")),
        Ok(wal_dir.join("000009.log")),
    ];
    let result = FlushCoordinator::scan_max_segment_id(wal_dir, entries.into_iter());
    assert!(
        result.is_err(),
        "a per-entry iteration error must propagate, not be swallowed"
    );

    // Sanity: an all-Ok listing folds to the max id.
    let ok_entries: Vec<std::io::Result<PathBuf>> = vec![
        Ok(wal_dir.join("000003.log")),
        Ok(wal_dir.join("notes.txt")), // ignored (wrong extension)
        Ok(wal_dir.join("000007.log")),
    ];
    let max = FlushCoordinator::scan_max_segment_id(wal_dir, ok_entries.into_iter()).unwrap();
    assert_eq!(max, 7, "max id folds over well-formed .log entries");
}

// ============================================================
// TDD Tests - Written FIRST to define expected behavior
// ============================================================

#[test]
fn test_flush_coordinator_creation() {
    let dir = tempdir().unwrap();
    let config = FlushCoordinatorConfig::new(dir.path());
    let coordinator = FlushCoordinator::new(config).unwrap();

    assert_eq!(coordinator.total_entries_flushed(), 0);
    assert_eq!(coordinator.total_bytes_written(), 0);
    assert_eq!(coordinator.total_flushes(), 0);
}

#[test]
fn test_flush_empty_entries() {
    let dir = tempdir().unwrap();
    let config = FlushCoordinatorConfig::new(dir.path());
    let coordinator = FlushCoordinator::new(config).unwrap();

    let stats = coordinator.flush(vec![], true).unwrap();

    assert_eq!(stats.entries_flushed, 0);
    assert_eq!(stats.bytes_written, 0);
    assert!(!stats.segment_rotated);
}

#[test]
fn test_flush_single_entry() {
    let dir = tempdir().unwrap();
    let config = FlushCoordinatorConfig::new(dir.path());
    let coordinator = FlushCoordinator::new(config).unwrap();

    let entry = create_test_entry(1, b"test data");
    let data_len = entry.data.len();

    let stats = coordinator.flush(vec![entry], true).unwrap();

    assert_eq!(stats.entries_flushed, 1);
    assert_eq!(stats.bytes_written, data_len);
    assert_eq!(coordinator.total_entries_flushed(), 1);
}

#[test]
fn test_flush_multiple_entries() {
    let dir = tempdir().unwrap();
    let config = FlushCoordinatorConfig::new(dir.path());
    let coordinator = FlushCoordinator::new(config).unwrap();

    let entries: Vec<_> = (1..=10)
        .map(|i| create_test_entry(i, &[i as u8; 100]))
        .collect();
    let total_bytes: usize = entries.iter().map(|e| e.data.len()).sum();

    let stats = coordinator.flush(entries, true).unwrap();

    assert_eq!(stats.entries_flushed, 10);
    assert_eq!(stats.bytes_written, total_bytes);
}

#[test]
fn test_segment_rotation() {
    let dir = tempdir().unwrap();
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.segment_size = 100; // Very small for testing

    let coordinator = FlushCoordinator::new(config).unwrap();

    // 1. Boundary Test: EXACTLY 100 bytes (header + data)
    // WAL Header is 5 bytes. So we need 95 bytes of data.
    // Actually, `current_segment_size` includes header.
    // When we open segment, we write 5 bytes. Size = 5.
    // We want to reach exactly 100.
    // PendingEntry wrapper overhead is NOT written to disk in raw `write_all`.
    // So if we write 95 bytes, total size = 5 + 95 = 100.
    // 100 >= 100 -> Should Rotate.

    let entry1 = create_test_entry(1, &[0u8; 95]);
    let stats1 = coordinator.flush(vec![entry1], true).unwrap();

    // Should rotate because 5 (header) + 95 (data) = 100 >= 100
    assert!(
        stats1.segment_rotated,
        "Should rotate at exactly segment_size (100). Size was {}",
        coordinator.current_segment_size() // This will be 0 if rotated, or 100 if not
    );
    assert_eq!(coordinator.current_segment_size(), 0); // Reset after rotation

    // 2. Boundary Test: 99 bytes (header + data)
    // Size = 5 (new header) + 94 (data) = 99.
    // 99 < 100 -> Should NOT Rotate.
    let entry2 = create_test_entry(2, &[0u8; 94]);
    let stats2 = coordinator.flush(vec![entry2], true).unwrap();

    assert!(
        !stats2.segment_rotated,
        "Should NOT rotate at segment_size - 1 (99)"
    );
    assert_eq!(coordinator.current_segment_size(), 99);
}

#[test]
fn test_completion_notification() {
    let dir = tempdir().unwrap();
    let config = FlushCoordinatorConfig::new(dir.path());
    let coordinator = FlushCoordinator::new(config).unwrap();

    let (entry, handle) = PendingEntry::new_sync(LSN(1), vec![1, 2, 3]);

    assert!(!handle.is_complete());

    coordinator.flush(vec![entry], true).unwrap();

    assert!(handle.is_complete());
    assert!(handle.wait().is_ok());
}

#[test]
fn test_flush_signal() {
    let signal = FlushSignal::new();

    assert!(!signal.take_request());

    signal.request_flush();
    assert!(signal.take_request());
    assert!(!signal.take_request()); // Should be cleared
}

#[test]
fn test_flush_signal_wait_timeout() {
    let signal = FlushSignal::new();

    // Should timeout
    let result = signal.wait_for_request(Duration::from_millis(10));
    assert!(!result);
}

#[test]
fn test_flush_signal_wait_immediate() {
    let signal = FlushSignal::new();
    signal.request_flush();

    // Should return immediately
    let result = signal.wait_for_request(Duration::from_secs(10));
    assert!(result);
}

#[test]
fn test_segment_file_creation() {
    let dir = tempdir().unwrap();
    let config = FlushCoordinatorConfig::new(dir.path());
    let coordinator = FlushCoordinator::new(config).unwrap();

    let entry = create_test_entry(1, b"test");
    coordinator.flush(vec![entry], true).unwrap();

    // Check segment file exists
    let segment_path = coordinator.segment_path(coordinator.current_segment_id());
    assert!(segment_path.exists());
}

#[test]
fn test_wal_header() {
    let dir = tempdir().unwrap();
    let config = FlushCoordinatorConfig::new(dir.path());
    let coordinator = FlushCoordinator::new(config).unwrap();

    let entry = create_test_entry(1, b"test");
    coordinator.flush(vec![entry], true).unwrap();

    // Read segment file and verify header
    let segment_path = coordinator.segment_path(coordinator.current_segment_id());
    let data = std::fs::read(&segment_path).unwrap();

    assert!(data.len() >= WAL_HEADER_SIZE);
    assert_eq!(&data[0..4], &WAL_MAGIC);
    assert_eq!(data[4], WAL_VERSION_CREATE_VERSION_ID);
}

#[test]
fn test_flush_thread_basic() {
    let dir = tempdir().unwrap();
    let config = FlushCoordinatorConfig::new(dir.path());
    let coordinator = Arc::new(FlushCoordinator::new(config).unwrap());

    let entries = Arc::new(Mutex::new(vec![
        create_test_entry(1, b"one"),
        create_test_entry(2, b"two"),
    ]));

    let entries_clone = Arc::clone(&entries);
    let mut thread = FlushThread::start(
        Arc::clone(&coordinator),
        move || {
            let mut guard = entries_clone.lock().unwrap();
            std::mem::take(&mut *guard)
        },
        Duration::from_millis(10),
    );

    // Request flush
    thread.request_flush();

    // Poll with timeout for flush to complete (more reliable than fixed sleep)
    let start = std::time::Instant::now();
    let timeout = Duration::from_secs(5);
    while coordinator.total_entries_flushed() < 2 {
        if start.elapsed() > timeout {
            panic!(
                "Timeout waiting for flush: only {} entries flushed",
                coordinator.total_entries_flushed()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // Should have flushed
    assert!(coordinator.total_entries_flushed() >= 2);

    thread.shutdown();
}

#[test]
fn test_cleanup_old_segments() {
    let dir = tempdir().unwrap();
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.segment_size = 50; // Very small
    config.segments_to_retain = 2; // Retain 2 previous + 1 current = 3 total

    let coordinator = FlushCoordinator::new(config).unwrap();
    coordinator.snapshot_lsn().set(LSN(u64::MAX));

    // Create segments 1..10
    // Each flush creates a new segment because data (100) > size (50)
    for i in 1..=10 {
        let entry = create_test_entry(i, &[i as u8; 100]);
        coordinator.flush(vec![entry], true).unwrap();
    }

    // We expect segments 8, 9, 10 to remain.
    // 10 is current. 9 and 8 are retained.
    // 1..7 should be deleted.

    let mut segments: Vec<u64> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let path = e.path();
            if path.extension().is_some_and(|ext| ext == "log") {
                path.file_stem()
                    .and_then(|s| s.to_string_lossy().parse::<u64>().ok())
            } else {
                None
            }
        })
        .collect();
    segments.sort_unstable();

    // Strict assertion: We must have exactly 3 segments.
    assert_eq!(
        segments.len(),
        3,
        "Should retain exactly 3 segments (2 + current). Found: {segments:?}"
    );

    // Strict assertion: Verify exact IDs
    // Current ID is 10 (created by 10th flush).
    // cleanup retains `current_id` and `segments_to_retain` previous ones.
    // retain_from = 10 - 2 = 8.
    // Keeps ID >= 8: 8, 9, 10.
    assert_eq!(segments, vec![8, 9, 10]);
}

/// Segments 1 to 5 on disk, and no snapshot that covers them yet.
fn coordinator_with_five_segments(dir: &std::path::Path) -> FlushCoordinator {
    let mut config = FlushCoordinatorConfig::new(dir);
    config.segment_size = 50;
    config.segments_to_retain = 1;
    let coordinator = FlushCoordinator::new(config).unwrap();
    for i in 1..=5 {
        let entry = create_test_entry(i, &[i as u8; 100]);
        coordinator.flush(vec![entry], true).unwrap();
    }
    coordinator
}

#[test]
fn a_cleanup_does_not_wait_for_the_segment_writer() {
    let dir = tempdir().unwrap();
    let coordinator = coordinator_with_five_segments(dir.path());
    coordinator.snapshot_lsn().set(LSN(4));

    let writer = coordinator.writer.lock(WriterSite::Flush).unwrap();
    coordinator.cleanup_old_segments().unwrap();
    drop(writer);

    // The snapshot does not cover segment 4, and 5 is the active one.
    assert_eq!(segment_ids(&coordinator), [4, 5]);
}

/// The active segment can hold the constraint record that made a segment free.
#[test]
fn a_cleanup_deletes_nothing_when_the_active_segment_does_not_sync() {
    let dir = tempdir().unwrap();
    let coordinator = coordinator_with_five_segments(dir.path());
    coordinator.snapshot_lsn().set(LSN(u64::MAX));
    // A directory in place of the segment cannot be opened as a file.
    std::fs::remove_file(coordinator.segment_path(5)).unwrap();
    std::fs::create_dir(coordinator.segment_path(5)).unwrap();

    coordinator.cleanup_old_segments().unwrap_err();

    assert_eq!(segment_ids(&coordinator)[..4], [1, 2, 3, 4]);
}

// ============================================================
// TDD Tests for LSN-based truncation (ADR-0025)
// ============================================================

#[test]
fn test_segment_metadata_serialization() {
    let metadata = SegmentMetadata::new(LSN(100), LSN(200), 50);

    let bytes = metadata.to_bytes();
    assert_eq!(bytes.len(), 24);

    let restored = SegmentMetadata::from_bytes(&bytes).unwrap();
    assert_eq!(restored.min_lsn, LSN(100));
    assert_eq!(restored.max_lsn, LSN(200));
    assert_eq!(restored.entry_count, 50);
}

#[test]
fn test_segment_metadata_from_bytes_too_short() {
    let bytes = vec![0u8; 10]; // Too short
    assert!(SegmentMetadata::from_bytes(&bytes).is_none());
}

#[test]
fn test_flush_tracks_lsn_range() {
    let dir = tempdir().unwrap();
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.segment_size = 50; // Very small to force rotation

    let coordinator = FlushCoordinator::new(config).unwrap();

    // Flush entries with various LSNs
    let entries = vec![
        create_test_entry(10, &[1u8; 20]),
        create_test_entry(20, &[2u8; 20]),
        create_test_entry(15, &[3u8; 20]),
    ];
    coordinator.flush(entries, true).unwrap();

    // Force rotation to write metadata
    let entry = create_test_entry(100, &[4u8; 100]);
    coordinator.flush(vec![entry], true).unwrap();

    // Check segments have metadata
    let segments = coordinator.list_segments_with_metadata();
    assert!(!segments.is_empty());

    // First segment should have min_lsn=10, max_lsn=20
    if let Some((_, meta)) = segments.first() {
        assert_eq!(meta.min_lsn, LSN(10));
        assert_eq!(meta.max_lsn, LSN(20));
        assert_eq!(meta.entry_count, 3);
    }
}

#[test]
fn test_truncate_to_lsn_removes_old_segments() {
    let dir = tempdir().unwrap();

    // Use segment size 200.
    // 10 entries of 20 bytes = 200 bytes.
    // + Header (5 bytes) = 205 bytes.
    // 205 >= 200 -> Rotates immediately after the batch.
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.segment_size = 200;
    config.segments_to_retain = 100; // Don't auto-cleanup

    let coordinator = FlushCoordinator::new(config).unwrap();

    // Segment 1: LSN 1-10
    let entries1: Vec<_> = (1..=10)
        .map(|i| create_test_entry(i, &[i as u8; 20]))
        .collect();
    coordinator.flush(entries1, true).unwrap();

    // Segment 2: LSN 11-20
    let entries2: Vec<_> = (11..=20)
        .map(|i| create_test_entry(i, &[i as u8; 20]))
        .collect();
    coordinator.flush(entries2, true).unwrap();

    // Segment 3: LSN 21-30
    let entries3: Vec<_> = (21..=30)
        .map(|i| create_test_entry(i, &[i as u8; 20]))
        .collect();
    coordinator.flush(entries3, true).unwrap();

    // We expect 3 segments.
    // Seg 1 (LSN 1-10) -> Rotated
    // Seg 2 (LSN 11-20) -> Rotated
    // Seg 3 (LSN 21-30) -> Rotated

    // Truncate to LSN 15.
    // Should remove Seg 1 (Max 10 < 15).
    // Should KEEP Seg 2 (Max 20 >= 15).
    // Should KEEP Seg 3 (Max 30 >= 15).

    let removed = coordinator.truncate_to_lsn(LSN(15)).unwrap();

    assert_eq!(removed, 1, "Should remove exactly 1 segment (LSN 1-10)");

    // Verify Seg 1 is PHYSICALLY gone from disk.
    // We use fs::read_dir directly to avoid relying on list_segments_with_metadata
    // which might filter out files if metadata is missing (false negative).
    let segment_ids: Vec<u64> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let path = e.path();
            if path.extension().is_some_and(|ext| ext == "log") {
                path.file_stem()
                    .and_then(|s| s.to_string_lossy().parse::<u64>().ok())
            } else {
                None
            }
        })
        .collect();

    assert!(
        !segment_ids.contains(&1),
        "Segment 1 should be physically deleted"
    );
    assert!(segment_ids.contains(&2), "Segment 2 should remain");
    assert!(segment_ids.contains(&3), "Segment 3 should remain");
}

#[test]
fn test_truncate_to_lsn_keeps_needed_segments() {
    let dir = tempdir().unwrap();
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.segment_size = 30; // Very small
    config.segments_to_retain = 100; // Don't auto-cleanup

    let coordinator = FlushCoordinator::new(config).unwrap();

    // Create a segment with LSN 100-110
    for i in 100..=110 {
        coordinator
            .flush(vec![create_test_entry(i, &[i as u8; 20])], true)
            .unwrap();
    }

    // Force rotation
    coordinator
        .flush(vec![create_test_entry(200, &[200u8; 100])], true)
        .unwrap();

    // Truncate to LSN 50 - should not remove the segment with LSN 100-110
    let removed = coordinator.truncate_to_lsn(LSN(50)).unwrap();
    assert_eq!(removed, 0);

    // Verify segment still exists
    let segments = coordinator.list_segments_with_metadata();
    assert!(!segments.is_empty());
}

#[test]
fn test_truncate_to_lsn_never_removes_active_segment() {
    let dir = tempdir().unwrap();
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.segments_to_retain = 100;

    let coordinator = FlushCoordinator::new(config).unwrap();

    // Create a single active segment
    coordinator
        .flush(vec![create_test_entry(1, b"test")], true)
        .unwrap();

    let current_id = coordinator.current_segment_id();

    // Try to truncate everything
    let removed = coordinator.truncate_to_lsn(LSN(1000)).unwrap();
    assert_eq!(removed, 0);

    // Active segment should still exist
    let segment_path = coordinator.segment_path(current_id);
    assert!(segment_path.exists());
}

#[test]
fn test_get_min_lsn() {
    let dir = tempdir().unwrap();
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.segment_size = 30;
    config.segments_to_retain = 100;

    let coordinator = FlushCoordinator::new(config).unwrap();

    // Initially no segments with metadata
    assert!(coordinator.get_min_lsn().is_none());

    // Create segment with LSN 50-60
    for i in 50..=60 {
        coordinator
            .flush(vec![create_test_entry(i, &[i as u8; 20])], true)
            .unwrap();
    }

    // Force rotation to write metadata
    coordinator
        .flush(vec![create_test_entry(100, &[100u8; 100])], true)
        .unwrap();

    // min_lsn should be 50
    let min_lsn = coordinator.get_min_lsn();
    assert!(min_lsn.is_some());
    assert_eq!(min_lsn.unwrap(), LSN(50));
}

#[test]
fn test_cleanup_removes_meta_files() {
    let dir = tempdir().unwrap();
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.segment_size = 30;
    config.segments_to_retain = 1;

    let coordinator = FlushCoordinator::new(config).unwrap();
    coordinator.snapshot_lsn().set(LSN(u64::MAX));

    // Create multiple segments to trigger cleanup
    for i in 1..=50 {
        coordinator
            .flush(vec![create_test_entry(i, &[i as u8; 30])], true)
            .unwrap();
    }

    // Count .meta files - should be limited due to cleanup
    let meta_count = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.path()
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.ends_with(".log.meta"))
        })
        .count();

    // Should have at most segments_to_retain + 1 meta files
    assert!(meta_count <= 3);
}

#[test]
#[cfg(unix)]
fn test_phantom_commit_prevention() {
    // 🛡️ Sentry Test: Verify that if sync fails, the data flushed to OS cache is rolled back.
    // This prevents "Phantom Commits" where a client gets an error but the data persists
    // and reappears after restart/recovery.

    use tempfile::tempdir;

    // 1. Setup coordinator with sync_on_flush = true
    let dir = tempdir().unwrap();
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.sync_on_flush = true;
    let coordinator = FlushCoordinator::new(config).unwrap();

    // 2. Write initial valid entry
    let entry1 = create_test_entry(1, b"valid_data");
    coordinator.flush(vec![entry1], true).unwrap();

    // Get file size after valid write
    let segment_path = coordinator.segment_path(coordinator.current_segment_id());
    let valid_size = std::fs::metadata(&segment_path).unwrap().len();

    // 3. Sabotage the sync handle (replace with a File wrapping a UnixStream)
    // fsync on a socket returns EINVAL on Linux, guaranteeing failure.
    // We use IntoRawFd to transfer ownership to the File, preventing double-close.
    {
        use std::os::unix::io::{FromRawFd, IntoRawFd};
        use std::os::unix::net::UnixStream;

        let (s1, _s2) = UnixStream::pair().expect("Failed to create socket pair");
        let fd = s1.into_raw_fd();
        // SAFETY: We own the FD (transferred from UnixStream).
        let bad_file = unsafe { File::from_raw_fd(fd) };

        let mut guard = coordinator.sync_handle.lock().unwrap();
        *guard = Some(bad_file);
    }

    // 4. Attempt to write phantom entry
    let entry2 = create_test_entry(2, b"phantom_data");
    let result = coordinator.flush(vec![entry2], true);

    // 5. Assertions
    assert!(
        result.is_err(),
        "Flush should fail due to broken sync handle"
    );

    // CRITICAL CHECK: The file size must NOT have increased.
    // If it increased, the phantom data is in the file (OS cache) and will persist.
    let new_size = std::fs::metadata(&segment_path).unwrap().len();

    assert_eq!(
        new_size, valid_size,
        "File size increased despite sync failure! Phantom commit detected. \
             Expected {valid_size} bytes (valid only), got {new_size} bytes (valid + phantom)."
    );
}

#[test]
#[cfg(unix)]
fn test_sync_logic_correctness() {
    use tempfile::tempdir;

    // 1. Setup coordinator with sync_on_flush = true
    let dir = tempdir().unwrap();
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.sync_on_flush = true;
    let coordinator = FlushCoordinator::new(config).unwrap();

    // 2. Open segment to get sync handle
    {
        let mut writer_guard = coordinator.writer.lock(WriterSite::Flush).unwrap();
        coordinator.ensure_segment_open(&mut writer_guard).unwrap();
    }

    // 3. Replace sync_handle with a File opening /dev/null
    // fsync on /dev/null returns EINVAL on Linux, which causes sync_data to fail.
    // This avoids unsafe libc::close and double-close issues.
    {
        let dev_null = File::open("/dev/null").expect("Failed to open /dev/null");
        let mut guard = coordinator.sync_handle.lock().unwrap();
        *guard = Some(dev_null);
    }

    // 4. Create dummy entry
    let entry = create_test_entry(1, &[1, 2, 3]);

    // 5. Test Case 1: sync=false.
    // Correct Logic: sync (false) && sync_on_flush (true) -> false. No sync -> Success.
    // Mutant Logic (||): sync (false) || sync_on_flush (true) -> true. Sync -> Fail (EINVAL).
    // This assertion KILLS the mutant.
    let result = coordinator.flush(vec![entry], false);
    assert!(
        result.is_ok(),
        "flush(false) should NOT sync, so it should succeed even if sync handle is broken"
    );

    // 6. Test Case 2: sync=true.
    // Correct Logic: sync (true) && sync_on_flush (true) -> true. Sync -> Fail.
    // This confirms our test setup works (broken sync handle actually causes failure).
    let entry2 = create_test_entry(2, &[4, 5, 6]);
    let result = coordinator.flush(vec![entry2], true);
    assert!(
        result.is_err(),
        "flush(true) SHOULD sync, so it should fail due to broken sync handle"
    );

    let err_msg = format!("{}", result.unwrap_err());
    assert!(
        err_msg.contains("Failed to sync WAL"),
        "Error should be about syncing, got: {err_msg}"
    );
}

#[test]
fn test_truncate_safe_defaults_on_missing_metadata() {
    // 💣 Risk: If .meta file is missing, truncation logic should be conservative
    // and NOT delete the segment, to prevent accidental data loss.

    let dir = tempdir().unwrap();
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.segment_size = 50; // Small size to force rotation
    config.segments_to_retain = 100; // Don't auto-cleanup

    let coordinator = FlushCoordinator::new(config).unwrap();

    // 1. Create a segment with LSN 1-10
    // Entries: 10 * ~20 bytes = 200 bytes > 50 bytes, so it will rotate
    let entries: Vec<_> = (1..=10)
        .map(|i| create_test_entry(i, &[i as u8; 10]))
        .collect();

    coordinator.flush(entries, true).unwrap();

    // Force rotation by writing more entries
    let entries2: Vec<_> = (11..=20)
        .map(|i| create_test_entry(i, &[i as u8; 10]))
        .collect();
    coordinator.flush(entries2, true).unwrap();

    // 2. Identify the first segment
    let segments = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "log"))
        .collect::<Vec<_>>();

    // Should have at least 2 segments (one closed, one active)
    assert!(segments.len() >= 2, "Expected at least 2 segments");

    // Find the oldest segment (lowest number)
    let oldest_segment_path = segments.iter().min_by_key(|e| e.path()).unwrap().path();

    // Find its metadata file
    // Note: FlushCoordinator naming is {:06}.log and {:06}.log.meta
    // We handle path extension carefully
    let mut meta_path = oldest_segment_path.clone();
    if let Some(name) = meta_path.file_name() {
        let mut name = name.to_os_string();
        name.push(".meta");
        meta_path.set_file_name(name);
    }

    assert!(
        meta_path.exists(),
        "Metadata file should exist: {meta_path:?}"
    );

    // 3. Delete the metadata file
    std::fs::remove_file(&meta_path).unwrap();
    assert!(!meta_path.exists());

    // 4. Try to truncate up to LSN 100 (which is > max LSN of 10)
    // If metadata were present, this would delete the segment.
    // Without metadata, it should be CONSERVATIVE and keep it.
    let removed = coordinator.truncate_to_lsn(LSN(100)).unwrap();

    // 5. Verify conservative behavior
    assert_eq!(
        removed, 0,
        "Should not remove segment if metadata is missing"
    );
    assert!(
        oldest_segment_path.exists(),
        "Segment log file should still exist"
    );
}

#[test]
fn test_truncate_to_lsn_boundary_exact_match() {
    // 🤖 Sentinel: This test kills the mutant where `max_lsn < truncate_lsn` is replaced with `max_lsn <= truncate_lsn`.
    let dir = tempdir().unwrap();
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.segment_size = 50; // Small size
    config.segments_to_retain = 100; // Manual control

    let coordinator = FlushCoordinator::new(config).unwrap();

    // 1. Create a segment with LSN range [10, 20]
    // 20 bytes * 11 entries = 220 bytes.
    let entries: Vec<_> = (10..=20)
        .map(|i| create_test_entry(i, &[i as u8; 20]))
        .collect();
    coordinator.flush(entries, true).unwrap();

    // 2. Force rotation by flushing a new batch
    let entries2: Vec<_> = (21..=30)
        .map(|i| create_test_entry(i, &[i as u8; 20]))
        .collect();
    coordinator.flush(entries2, true).unwrap();

    // Verify we have the historical segment (LSN 10-20)
    let segments = coordinator.list_segments_with_metadata();
    // The first segment should be the one ending at 20.
    // There should be at least one segment (the active one) and one historical one.
    assert!(segments.len() >= 2);
    let historical = segments
        .iter()
        .find(|(_, m)| m.max_lsn == LSN(20))
        .expect("Historical segment should exist");

    // 3. Truncate to LSN 20.
    // The segment ends at 20. It contains entry 20.
    // It should NOT be removed.
    let removed = coordinator.truncate_to_lsn(LSN(20)).unwrap();

    assert_eq!(
        removed, 0,
        "Should NOT remove segment ending at LSN 20 when truncating to 20"
    );

    // Verify it still exists
    let segments_after = coordinator.list_segments_with_metadata();
    assert!(segments_after.iter().any(|(id, _)| *id == historical.0));
}

#[test]
fn test_get_min_lsn_with_multiple_segments() {
    // 🤖 Sentinel: This test kills the mutant where `.min()` is replaced with `.max()` in `get_min_lsn`.
    let dir = tempdir().unwrap();
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.segment_size = 30;
    config.segments_to_retain = 100;

    let coordinator = FlushCoordinator::new(config).unwrap();

    // Create Segment 1: LSN 10-20
    let entries1: Vec<_> = (10..=20)
        .map(|i| create_test_entry(i, &[i as u8; 20]))
        .collect();
    coordinator.flush(entries1, true).unwrap();

    // Create Segment 2: LSN 30-40
    let entries2: Vec<_> = (30..=40)
        .map(|i| create_test_entry(i, &[i as u8; 20]))
        .collect();
    coordinator.flush(entries2, true).unwrap();

    // Create Segment 3: LSN 50-60
    let entries3: Vec<_> = (50..=60)
        .map(|i| create_test_entry(i, &[i as u8; 20]))
        .collect();
    coordinator.flush(entries3, true).unwrap();

    // Force rotation to ensure all previous segments have metadata written
    coordinator
        .flush(vec![create_test_entry(100, &[100u8; 100])], true)
        .unwrap();

    // Check min LSN
    // We have segments starting at 10, 30, 50.
    // min() should be 10.
    // max() would be 50.
    let min_lsn = coordinator.get_min_lsn();
    assert_eq!(min_lsn, Some(LSN(10)));
}

/// DEFECT #3617-PR2: a real `remove_file` failure during old-generation
/// retirement MUST propagate, not be swallowed. Previously a swallowed error
/// let the rotation driver report success (and clear the ledger) while a
/// stranded old-DEK segment remained on disk — after the old MEK was dropped
/// it could no longer be decrypted, wedging startup permanently.
#[cfg(unix)]
#[test]
fn retire_old_generation_propagates_remove_file_errors() {
    use std::os::unix::fs::PermissionsExt;

    // The read-only-directory injection below relies on DAC permission
    // checks, which the root user bypasses (unlink still succeeds for uid 0).
    // Skip under root — the same propagation is exercised end-to-end under any
    // uid by the rotation-level completion-gating test
    // (`incomplete_wal_retirement_leaves_ledger_pending_and_no_success`).
    // SAFETY: `geteuid` is an always-safe libc call with no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    let dir = tempdir().unwrap();
    let wal_dir = dir.path();

    // Coordinator over an (initially empty) dir — no active segment is created
    // eagerly, so no file collides with our planted old-generation segment.
    let config = FlushCoordinatorConfig::new(wal_dir);
    let coordinator = FlushCoordinator::new(config).unwrap();
    // Make the active id high, so id 0 below is treated as OLD (id < active).
    coordinator.current_segment_id.store(5, Ordering::Relaxed);

    // Plant a legacy (old-generation) segment header at id 0.
    let mut hdr = Vec::new();
    hdr.extend_from_slice(&WAL_MAGIC);
    hdr.push(crate::storage::wal::segment_reader::WAL_VERSION_STRING_LABELS); // legacy header (no key_version)
    std::fs::write(wal_dir.join("000000.log"), &hdr).unwrap();

    // Make the directory read-only so `remove_file` fails with PermissionDenied
    // (removal needs write permission on the parent directory, not the file).
    let original = std::fs::metadata(wal_dir).unwrap().permissions();
    let mut ro = original.clone();
    ro.set_mode(0o500);
    std::fs::set_permissions(wal_dir, ro).unwrap();

    let result = coordinator.retire_old_generation_segments(2);

    // Restore permissions BEFORE asserting so tempdir cleanup succeeds.
    std::fs::set_permissions(wal_dir, original).unwrap();

    assert!(
        result.is_err(),
        "a real remove_file failure must propagate as Err, not be swallowed"
    );
}

/// Issue #3355 review finding: once `truncate_to_lsn` removes EVERY
/// sealed segment, `get_min_lsn` returns `None` (no metadata left) --
/// indistinguishable from a fresh WAL -- so the replication feed would
/// hand a lagging replica a gapped batch instead of `ResyncRequired`.
/// `get_replication_min_lsn` must keep answering from the truncation
/// watermark in that state.
#[test]
fn test_replication_min_lsn_survives_full_sealed_truncation() {
    let dir = tempdir().unwrap();
    let mut config = FlushCoordinatorConfig::new(dir.path());
    config.segment_size = 50;
    config.segments_to_retain = 100;

    let coordinator = FlushCoordinator::new(config).unwrap();

    // Seal a segment spanning LSN 10..=20, then start a new active one.
    let entries: Vec<_> = (10..=20)
        .map(|i| create_test_entry(i, &[i as u8; 20]))
        .collect();
    coordinator.flush(entries, true).unwrap();
    coordinator
        .flush(vec![create_test_entry(21, &[21u8; 20])], true)
        .unwrap();

    // Fresh coordinator, nothing truncated: both answers agree.
    assert!(coordinator.get_replication_min_lsn().is_some());

    // Truncate away every sealed segment.
    let removed = coordinator.truncate_to_lsn(LSN(21)).unwrap();
    assert!(removed >= 1, "the sealed segment must be removed");

    // Plain get_min_lsn may now be None (only the active segment, which
    // has no metadata file, remains) -- but the replication view must
    // still report that history up to LSN 20 is gone.
    let min = coordinator
        .get_replication_min_lsn()
        .expect("watermark must survive full sealed truncation");
    assert_eq!(
        min,
        LSN(21),
        "min available after truncating [10, 20] must be 21"
    );
}

/// No stderr `print` macro may remain in this module's production code.
///
/// The deepest error paths here -- a segment header mismatch, a failed
/// post-sync truncate, a failed post-sync seek, and the legacy
/// [`FlushThread`] drain loop -- all execute on a background flush/drain
/// thread. The `std` print macros PANIC when the write fails, and a
/// daemonized process whose stderr pipe has been closed hits exactly that
/// (EPIPE), so a panic fires precisely while the never-drop-an-outcome
/// machinery is handling a flush failure: the flusher dies mid-recovery
/// and nothing drains the ring buffers afterwards, which IS the #3798
/// stall (Issue #3798 review round 3).
///
/// Unlike the marker-scoped scan in `concurrent_system`, this one is
/// file-wide up to the test module declaration: every production path in this file is
/// either the flush thread's own or background maintenance sharing its
/// hazard, so there is no region here where a print macro would be safe.
/// Route diagnostics through `super::log_wal_diagnostic` instead.
#[test]
fn test_no_panicking_print_macros_in_flush_coordinator() {
    const SOURCE: &str = include_str!("../flush_coordinator.rs");

    // The boundary and the needles are assembled at runtime so this
    // test's own source can never match itself.
    // The tests live in `flush_coordinator/tests.rs`; the parent ends its
    // production code at the `mod tests;` declaration.
    let boundary = format!("{}{}", "mod te", "sts;");
    let production = match SOURCE.find(boundary.as_str()) {
        Some(at) => &SOURCE[..at],
        None => panic!("the test module declaration moved; this guard scans the wrong range"),
    };

    // Coverage anchor: a boundary that slid to the top of the file would
    // keep the scan green while guarding no code at all.
    assert!(
        production.contains("pub fn flush(&self"),
        "the scanned range no longer covers `FlushCoordinator::flush`: the guard is \
             watching the wrong code"
    );

    for needle in [
        format!("{}{}", "eprint", "ln!"),
        format!("{}{}", "print", "ln!"),
    ] {
        let hits = production.matches(needle.as_str()).count();
        assert_eq!(
            hits, 0,
            "found {hits} `{needle}` in flush-coordinator production code: logging on the flush \
                 thread must go through the non-panicking `super::log_wal_diagnostic` helper \
                 (the print macros panic on EPIPE, killing the only drainer)"
        );
    }
}

// ── Issue #3804: bounded foreground writer lock ──────────────────────

/// Upper limit for a call that must not hang.
const HANG: Duration = Duration::from_secs(10);

/// Poll until the writer-lock holder is in `phase`.
fn wait_for_phase(coordinator: &FlushCoordinator, phase: WriterPhase) {
    let deadline = Instant::now() + HANG;
    while coordinator.writer_phase() != phase {
        assert!(Instant::now() < deadline, "holder never reached {phase:?}");
        thread::sleep(Duration::from_millis(1));
    }
}

/// A coordinator with a short foreground bound.
fn short_bound_coordinator(dir: &Path) -> Arc<FlushCoordinator> {
    let mut config = FlushCoordinatorConfig::new(dir);
    config.writer_acquire_timeout_ms = 100;
    Arc::new(FlushCoordinator::new(config).unwrap())
}

/// Start a background flush that stops at the fsync point. The caller
/// must hold a [`FlushCoordinator::stall_fsync`] guard.
fn stalled_holder(coordinator: &Arc<FlushCoordinator>) -> JoinHandle<Result<FlushStats>> {
    let holder = {
        let c = Arc::clone(coordinator);
        thread::spawn(move || c.flush(vec![create_test_entry(1, b"held")], true))
    };
    wait_for_phase(coordinator, WriterPhase::Fsync);
    holder
}

/// The `N` in "phase '<phase>' for N ms".
fn ms_in_phase(text: &str, phase: &str) -> u64 {
    let marker = format!("phase '{phase}' for ");
    let at = text.find(&marker).expect("phase marker") + marker.len();
    text[at..]
        .split(' ')
        .next()
        .and_then(|n| n.parse().ok())
        .expect("number of ms")
}

/// Run `f` on a thread. Fail if it does not finish within [`HANG`].
fn finishes<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(HANG)
        .expect("foreground call hung behind a stalled fsync")
}

#[test]
fn test_flush_drained_times_out_behind_stalled_fsync() {
    let dir = tempdir().unwrap();
    let coordinator = short_bound_coordinator(dir.path());
    let stall = coordinator.stall_fsync();
    let holder = stalled_holder(&coordinator);

    let drained = Arc::new(AtomicBool::new(false));
    let result = {
        let c = Arc::clone(&coordinator);
        let d = Arc::clone(&drained);
        finishes(move || {
            c.flush_drained(WriterSite::Flush, true, || {
                d.store(true, Ordering::SeqCst);
                vec![create_test_entry(2, b"fg")]
            })
        })
    };

    let text = result.expect_err("must time out").to_string();
    for needle in [
        "'flush'",
        "'background_flush'",
        "'fsync'",
        "drained no entries",
        "UNKNOWN",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in: {text}");
    }
    assert!(
        !drained.load(Ordering::SeqCst),
        "a timed-out call must not drain"
    );
    assert_eq!(coordinator.writer_acquire_timeouts(), 1);
    // The holder was in fsync before the waiter started.
    assert!(ms_in_phase(&text, "fsync") >= 100, "{text}");

    drop(stall);
    holder.join().unwrap().expect("held flush completes");
    assert_eq!(coordinator.writer_phase(), WriterPhase::Idle);

    // The lock is free again: the foreground path works.
    let stats = coordinator
        .flush_drained(WriterSite::Flush, true, || {
            vec![create_test_entry(2, b"fg")]
        })
        .unwrap();
    assert_eq!(stats.entries_flushed, 1);
}

#[test]
fn test_rotate_drained_times_out_without_drain_or_advance() {
    let dir = tempdir().unwrap();
    let coordinator = short_bound_coordinator(dir.path());
    let stall = coordinator.stall_fsync();
    let holder = stalled_holder(&coordinator);
    let segment_before = coordinator.current_segment_id();

    let touched = Arc::new(AtomicU64::new(0));
    let result = {
        let c = Arc::clone(&coordinator);
        let (t1, t2) = (Arc::clone(&touched), Arc::clone(&touched));
        finishes(move || {
            c.rotate_drained(
                move || {
                    t1.fetch_add(1, Ordering::SeqCst);
                    Vec::new()
                },
                move || {
                    t2.fetch_add(10, Ordering::SeqCst);
                },
            )
        })
    };

    let text = result.expect_err("must time out").to_string();
    assert!(text.contains("'key_rotation'"), "{text}");
    assert!(text.contains("'fsync'"), "{text}");
    assert_eq!(touched.load(Ordering::SeqCst), 0, "no drain, no advance");

    drop(stall);
    holder.join().unwrap().expect("held flush completes");
    assert_eq!(coordinator.current_segment_id(), segment_before);
}

#[test]
fn test_rotation_holder_is_named_in_its_seal_fsync() {
    // A rotation that stops in the seal fsync names 'key_rotation'.
    let dir = tempdir().unwrap();
    let coordinator = short_bound_coordinator(dir.path());
    coordinator
        .flush(vec![create_test_entry(1, b"a")], true)
        .unwrap();
    let stall = coordinator.stall_fsync();
    let holder = {
        let c = Arc::clone(&coordinator);
        thread::spawn(move || c.seal_active_segment_and_reopen(|| {}))
    };
    wait_for_phase(&coordinator, WriterPhase::Fsync);

    let c = Arc::clone(&coordinator);
    let text = finishes(move || c.flush_drained(WriterSite::Flush, true, Vec::new))
        .expect_err("must time out")
        .to_string();
    assert!(text.contains("site 'key_rotation'"), "{text}");
    assert!(text.contains("'fsync'"), "{text}");

    drop(stall);
    holder.join().unwrap().expect("rotation completes");
    assert_eq!(coordinator.writer_phase(), WriterPhase::Idle);
}

#[test]
fn test_reentry_from_rotation_closure_fails_without_deadlock() {
    let dir = tempdir().unwrap();
    let coordinator = short_bound_coordinator(dir.path());
    let c = Arc::clone(&coordinator);
    let (outer_ok, inner) = finishes(move || {
        let mut inner = None;
        let outer = c.rotate_drained(Vec::new, || {
            inner = Some(
                c.flush_drained(WriterSite::Flush, true, Vec::new)
                    .map(|_| ()),
            );
        });
        (outer.is_ok(), inner)
    });
    assert!(outer_ok, "the rotation itself completes");
    let text = inner
        .expect("advance ran")
        .expect_err("re-entry must fail")
        .to_string();
    assert!(text.contains("re-entrant"), "{text}");
    assert_eq!(coordinator.writer_acquire_timeouts(), 0);
}

#[test]
fn test_flush_drained_empty_drain_is_noop() {
    let dir = tempdir().unwrap();
    let coordinator = FlushCoordinator::new(FlushCoordinatorConfig::new(dir.path())).unwrap();
    let stats = coordinator
        .flush_drained(WriterSite::Commit, true, Vec::new)
        .unwrap();
    assert_eq!(stats.entries_flushed, 0);
    assert_eq!(coordinator.total_flushes(), 0);
    assert_eq!(coordinator.writer_phase(), WriterPhase::Idle);
}

#[test]
fn test_writer_phase_is_idle_after_failed_sync() {
    // An error path must not leave a stale phase behind.
    let dir = tempdir().unwrap();
    let coordinator = FlushCoordinator::new(FlushCoordinatorConfig::new(dir.path())).unwrap();
    coordinator
        .flush(vec![create_test_entry(1, b"a")], true)
        .unwrap();
    #[cfg(unix)]
    {
        let dev_null = File::open("/dev/null").expect("open /dev/null");
        *coordinator.sync_handle.lock().unwrap() = Some(dev_null);
        assert!(
            coordinator
                .flush(vec![create_test_entry(2, b"b")], true)
                .is_err()
        );
    }
    assert_eq!(coordinator.writer_phase(), WriterPhase::Idle);
}

/// A commit in a new segment is durable only when the segment's directory
/// entry is (Issue #4055).
#[cfg(unix)]
#[test]
fn a_new_segment_fsyncs_the_wal_directory() {
    use crate::core::durable_fs::recorder::take;

    let dir = tempdir().unwrap();
    let coordinator = FlushCoordinator::new(FlushCoordinatorConfig::new(dir.path())).unwrap();
    take();
    coordinator
        .flush(vec![create_test_entry(1, b"one")], true)
        .unwrap();
    let syncs = take();
    assert_eq!(syncs.len(), 1);
    assert_eq!(syncs[0].dir, dir.path());
    assert!(syncs[0].names.contains(&"000001.log".to_string()));

    coordinator
        .flush(vec![create_test_entry(2, b"two")], true)
        .unwrap();
    assert_eq!(take(), vec![], "an open segment needs no second fsync");
}

/// Flushes one entry per segment, with LSNs `lsns`.
fn one_segment_each(coordinator: &FlushCoordinator, lsns: std::ops::RangeInclusive<u64>) {
    for lsn in lsns {
        let entry = create_test_entry(lsn, &[0; 100]);
        coordinator.flush(vec![entry], true).unwrap();
    }
}

fn declare_entry(lsn: u64) -> PendingEntry {
    let operation = WalOperation::DeclareUniqueConstraint {
        label: crate::core::GLOBAL_INTERNER
            .intern("CoordinatorTest")
            .unwrap(),
        property: crate::core::GLOBAL_INTERNER.intern("email").unwrap(),
    };
    let mut data = Vec::new();
    serialize_operation_into(
        LSN(lsn),
        crate::core::temporal::Timestamp::from(1),
        &operation,
        &mut data,
    )
    .unwrap();
    PendingEntry::new_async(LSN(lsn), data)
}

fn small_coordinator(dir: &Path) -> FlushCoordinator {
    let mut config = FlushCoordinatorConfig::new(dir);
    config.segment_size = 50;
    config.segments_to_retain = 2;
    FlushCoordinator::new(config).unwrap()
}

fn segment_ids(coordinator: &FlushCoordinator) -> Vec<u64> {
    let segments = coordinator.list_segments_with_metadata();
    segments.into_iter().map(|(id, _)| id).collect()
}

#[test]
fn cleanup_keeps_what_no_snapshot_holds() {
    let dir = tempdir().unwrap();
    let coordinator = small_coordinator(dir.path());
    one_segment_each(&coordinator, 1..=10);
    assert_eq!(segment_ids(&coordinator), Vec::from_iter(1..=10));

    coordinator.snapshot_lsn().set(LSN(4));
    one_segment_each(&coordinator, 11..=11);
    assert_eq!(segment_ids(&coordinator), Vec::from_iter(4..=11));
}

/// The feed must not offer LSNs from before a gap, or a replica would wait for
/// entries that are gone.
#[test]
fn a_kept_constraint_segment_does_not_count_for_replication() {
    let dir = tempdir().unwrap();
    let coordinator = small_coordinator(dir.path());
    coordinator.flush(vec![declare_entry(1)], true).unwrap();
    one_segment_each(&coordinator, 2..=6);
    coordinator.snapshot_lsn().set(LSN(6));
    one_segment_each(&coordinator, 7..=7);

    assert_eq!(segment_ids(&coordinator), [1, 5, 6, 7]);
    assert_eq!(coordinator.get_min_lsn(), Some(LSN(1)));
    assert_eq!(coordinator.get_replication_min_lsn(), Some(LSN(5)));
}

/// A power loss can leave a metadata file with only zeros in it.
#[test]
fn cleanup_keeps_a_segment_with_empty_metadata() {
    let dir = tempdir().unwrap();
    let coordinator = small_coordinator(dir.path());
    one_segment_each(&coordinator, 1..=5);
    std::fs::write(coordinator.segment_meta_path(1), [0; 24]).unwrap();
    coordinator.snapshot_lsn().set(LSN(3));
    one_segment_each(&coordinator, 6..=6);

    assert!(coordinator.segment_path(1).exists());
    assert!(!coordinator.segment_path(2).exists());
}
