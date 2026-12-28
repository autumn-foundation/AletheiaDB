use super::*;
use tempfile::TempDir;

fn make_shard_id(id: u16) -> ShardId {
    ShardId::new(id).unwrap()
}

// ==================== Entry Tests ====================

#[test]
fn test_entry_serialize_deserialize_commit() {
    let ts = HybridTimestamp::new(1000, 0).ok();
    let entry = CommitLogEntry::commit(
        1,
        TxId::new(100),
        vec![make_shard_id(0), make_shard_id(1)],
        ts,
    );

    let serialized = entry.serialize();
    let deserialized = CommitLogEntry::deserialize(&serialized).unwrap();

    assert_eq!(deserialized.lsn, 1);
    assert_eq!(deserialized.entry_type, EntryType::Commit);
    assert_eq!(deserialized.tx_id, TxId::new(100));
    assert_eq!(deserialized.participants.len(), 2);
    assert_eq!(deserialized.commit_timestamp, ts);
}

#[test]
fn test_entry_serialize_deserialize_commit_no_ts() {
    let entry = CommitLogEntry::commit(
        1,
        TxId::new(100),
        vec![make_shard_id(0), make_shard_id(1)],
        None,
    );

    let serialized = entry.serialize();
    let deserialized = CommitLogEntry::deserialize(&serialized).unwrap();

    assert!(deserialized.commit_timestamp.is_none());
}

#[test]
fn test_entry_serialize_deserialize_abort() {
    let entry = CommitLogEntry::abort(2, TxId::new(200), vec![make_shard_id(3)]);

    let serialized = entry.serialize();
    let deserialized = CommitLogEntry::deserialize(&serialized).unwrap();

    assert_eq!(deserialized.lsn, 2);
    assert_eq!(deserialized.entry_type, EntryType::Abort);
    assert_eq!(deserialized.tx_id, TxId::new(200));
    assert!(deserialized.commit_timestamp.is_none());
}

#[test]
fn test_entry_serialize_deserialize_complete() {
    let entry = CommitLogEntry::complete(3, TxId::new(300));

    let serialized = entry.serialize();
    let deserialized = CommitLogEntry::deserialize(&serialized).unwrap();

    assert_eq!(deserialized.lsn, 3);
    assert_eq!(deserialized.entry_type, EntryType::Complete);
    assert!(deserialized.participants.is_empty());
}

#[test]
fn test_entry_checksum_validation() {
    let entry = CommitLogEntry::commit(1, TxId::new(100), vec![make_shard_id(0)], None);
    let mut serialized = entry.serialize();

    // Corrupt the data
    if serialized.len() > 10 {
        serialized[10] ^= 0xFF;
    }

    let result = CommitLogEntry::deserialize(&serialized);
    assert!(matches!(
        result,
        Err(CommitLogError::ChecksumMismatch { .. })
    ));
}

#[test]
fn test_entry_invalid_type() {
    let mut data = vec![
        // Length: 30 bytes
        30, 0, 0, 0,  // Entry type: invalid (99)
        99, // LSN
        1, 0, 0, 0, 0, 0, 0, 0, // TxId
        100, 0, 0, 0, 0, 0, 0, 0, // Timestamp
        0, 0, 0, 0, 0, 0, 0, 0, // Participant count: 0
        0, 0,
    ];

    // Add a fake checksum (won't match but we'll hit invalid type first)
    let checksum = compute_checksum(&data[4..]);
    data.extend_from_slice(&checksum.to_le_bytes());

    // Update length
    let len = (data.len() - 4) as u32;
    data[0..4].copy_from_slice(&len.to_le_bytes());

    let result = CommitLogEntry::deserialize(&data);
    assert!(matches!(result, Err(CommitLogError::InvalidEntry(_))));
}

// ==================== In-Memory Log Tests ====================

#[test]
fn test_in_memory_log() {
    let log = PersistentCommitLog::in_memory();

    let lsn = log
        .log_commit(TxId::new(1), vec![make_shard_id(0), make_shard_id(1)], None)
        .unwrap();
    assert_eq!(lsn, 1);

    assert!(log.has_pending_decision(TxId::new(1)));
    assert!(!log.has_pending_decision(TxId::new(2)));

    let pending = log.pending_commits();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].tx_id, TxId::new(1));
}

#[test]
fn test_in_memory_log_complete() {
    let log = PersistentCommitLog::in_memory();

    log.log_commit(TxId::new(1), vec![make_shard_id(0)], None)
        .unwrap();
    assert!(log.has_pending_decision(TxId::new(1)));

    log.log_complete(TxId::new(1)).unwrap();
    assert!(!log.has_pending_decision(TxId::new(1)));
}

#[test]
fn test_in_memory_log_stats() {
    let log = PersistentCommitLog::in_memory();

    log.log_commit(TxId::new(1), vec![make_shard_id(0)], None)
        .unwrap();
    log.log_abort(TxId::new(2), vec![make_shard_id(1)]).unwrap();

    let stats = log.stats();
    assert_eq!(stats.entries_written, 2);
    assert_eq!(stats.pending_count, 2);
}

// ==================== Persistent Log Tests ====================

#[test]
fn test_persistent_log_create() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("commit.log");

    let log = PersistentCommitLog::new(&path, CommitLogConfig::default()).unwrap();
    assert_eq!(log.current_lsn(), 1);
    drop(log);

    assert!(path.exists());
}

#[test]
fn test_persistent_log_write_read() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("commit.log");

    // Write some entries
    {
        let log = PersistentCommitLog::new(&path, CommitLogConfig::default()).unwrap();
        log.log_commit(TxId::new(1), vec![make_shard_id(0), make_shard_id(1)], None)
            .unwrap();
        log.log_abort(TxId::new(2), vec![make_shard_id(2)]).unwrap();
        log.close().unwrap();
    }

    // Reopen and verify
    {
        let log = PersistentCommitLog::new(&path, CommitLogConfig::default()).unwrap();
        let pending = log.pending_decisions();
        assert_eq!(pending.len(), 2);

        let commits = log.pending_commits();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].tx_id, TxId::new(1));

        let aborts = log.pending_aborts();
        assert_eq!(aborts.len(), 1);
        assert_eq!(aborts[0].tx_id, TxId::new(2));
    }
}

#[test]
fn test_persistent_log_recovery_with_completion() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("commit.log");

    // Write entries including completion
    {
        let log = PersistentCommitLog::new(&path, CommitLogConfig::default()).unwrap();
        log.log_commit(TxId::new(1), vec![make_shard_id(0)], None)
            .unwrap();
        log.log_commit(TxId::new(2), vec![make_shard_id(1)], None)
            .unwrap();
        log.log_complete(TxId::new(1)).unwrap();
        log.close().unwrap();
    }

    // Reopen and verify only tx 2 is pending
    {
        let log = PersistentCommitLog::new(&path, CommitLogConfig::default()).unwrap();
        let pending = log.pending_decisions();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].tx_id, TxId::new(2));
    }
}

#[test]
fn test_persistent_log_lsn_continuity() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("commit.log");

    // Write some entries
    let max_lsn = {
        let log = PersistentCommitLog::new(&path, CommitLogConfig::default()).unwrap();
        log.log_commit(TxId::new(1), vec![make_shard_id(0)], None)
            .unwrap();
        log.log_commit(TxId::new(2), vec![make_shard_id(1)], None)
            .unwrap();
        let lsn = log.current_lsn();
        log.close().unwrap();
        lsn
    };

    // Reopen and verify LSN continues
    {
        let log = PersistentCommitLog::new(&path, CommitLogConfig::default()).unwrap();
        let new_lsn = log
            .log_commit(TxId::new(3), vec![make_shard_id(2)], None)
            .unwrap();
        assert!(new_lsn >= max_lsn);
    }
}

#[test]
fn test_persistent_log_get_decision() {
    let log = PersistentCommitLog::in_memory();

    log.log_commit(TxId::new(1), vec![make_shard_id(0), make_shard_id(1)], None)
        .unwrap();

    let decision = log.get_decision(TxId::new(1));
    assert!(decision.is_some());
    let decision = decision.unwrap();
    assert_eq!(decision.entry_type, EntryType::Commit);
    assert_eq!(decision.participants.len(), 2);

    assert!(log.get_decision(TxId::new(999)).is_none());
}

// ==================== Error Tests ====================

#[test]
fn test_commit_log_error_display() {
    let err = CommitLogError::IoError("test".to_string());
    assert!(format!("{err}").contains("I/O error"));

    let err = CommitLogError::CorruptedLog("bad data".to_string());
    assert!(format!("{err}").contains("Corrupted"));

    let err = CommitLogError::TransactionNotFound(TxId::new(42));
    assert!(format!("{err}").contains("42"));

    let err = CommitLogError::ChecksumMismatch {
        expected: 100,
        actual: 200,
    };
    assert!(format!("{err}").contains("Checksum"));
}

// ==================== Damaged Entry Tests ====================

/// A one-participant commit entry with its checksum recomputed after `patch`
/// rewrites the entry body, so only the damaged field fails validation.
fn patched_entry(patch: impl FnOnce(&mut [u8])) -> Vec<u8> {
    let ts = HybridTimestamp::new(1000, 0).ok();
    let mut data = CommitLogEntry::commit(1, TxId::new(7), vec![make_shard_id(3)], ts).serialize();
    let end = data.len() - 4;
    patch(&mut data[4..end]);
    let checksum = compute_checksum(&data[4..end]);
    data[end..].copy_from_slice(&checksum.to_le_bytes());
    data
}

// Body layout: type(1) lsn(8) tx(8) time(8) count(2) shard(2) ts_flag(1) ts(12).
const SHARD_AT: usize = 27;
const TS_AT: usize = 30;

#[test]
fn test_entry_rejects_out_of_range_shard_id() {
    let data = patched_entry(|body| {
        body[SHARD_AT..SHARD_AT + 2].copy_from_slice(&u16::MAX.to_le_bytes());
    });
    let err = CommitLogEntry::deserialize(&data).unwrap_err();
    assert!(
        matches!(&err, CommitLogError::InvalidEntry(m) if m.contains("Invalid shard ID")),
        "{err:?}"
    );
}

#[test]
fn test_entry_rejects_out_of_range_commit_timestamp() {
    let data = patched_entry(|body| {
        let wallclock = crate::core::temporal::MAX_VALID_TIMESTAMP + 1;
        body[TS_AT..TS_AT + 8].copy_from_slice(&wallclock.to_le_bytes());
    });
    let err = CommitLogEntry::deserialize(&data).unwrap_err();
    assert!(
        matches!(&err, CommitLogError::InvalidEntry(m) if m.contains("MAX_VALID_TIMESTAMP")),
        "{err:?}"
    );
}

#[test]
fn test_entry_serialized_size_matches_serialize() {
    let with_ts = CommitLogEntry::commit(
        5,
        TxId::new(9),
        vec![make_shard_id(0), make_shard_id(1), make_shard_id(2)],
        HybridTimestamp::new(42, 1).ok(),
    );
    assert_eq!(with_ts.serialized_size(), with_ts.serialize().len());
    let without_ts = CommitLogEntry::commit(5, TxId::new(9), vec![], None);
    assert_eq!(without_ts.serialized_size(), without_ts.serialize().len());
}

#[test]
fn test_persistent_log_reports_uncreatable_parent() {
    let dir = TempDir::new().unwrap();
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, b"").unwrap();
    let err = PersistentCommitLog::new(blocker.join("commit.log"), CommitLogConfig::default())
        .expect_err("a file in place of the parent directory must fail");
    assert!(
        matches!(&err, CommitLogError::IoError(m) if m.contains("create directory")),
        "{err:?}"
    );
}

#[test]
fn test_persistent_log_reports_unreadable_existing_log() {
    let dir = TempDir::new().unwrap();
    // The log path exists but is a directory, so recovery cannot read it.
    let path = dir.path().join("commit.log");
    std::fs::create_dir(&path).unwrap();
    let err = PersistentCommitLog::new(&path, CommitLogConfig::default())
        .expect_err("a directory in place of the log must fail");
    assert!(matches!(err, CommitLogError::IoError(_)), "{err:?}");
}

/// A commit decision is durable only when the log's directory entry is
/// (Issue #4055).
#[cfg(unix)]
#[test]
fn a_new_log_fsyncs_its_directory() {
    use crate::core::durable_fs::recorder::take;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("commit.log");
    take();
    drop(PersistentCommitLog::new(&path, CommitLogConfig::default()).unwrap());
    let syncs = take();
    assert_eq!(syncs.len(), 1);
    assert_eq!(syncs[0].dir, dir.path());
    assert_eq!(syncs[0].names, ["commit.log"]);

    drop(PersistentCommitLog::new(&path, CommitLogConfig::default()).unwrap());
    assert_eq!(take(), vec![], "opening an existing log creates nothing");
}
