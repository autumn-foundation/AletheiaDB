use super::*;
use crate::provenance_chain::canonical::{ChainDigest, EntityKind};

fn d(byte: u8) -> ChainDigest {
    ChainDigest::from_slice(&[byte; 32]).unwrap()
}

fn rec(seq: u64) -> ChainTxRecord {
    ChainTxRecord {
        seq,
        commit_ts: 1000 + seq as i64,
        commit_ts_logical: 0,
        tx_id: seq,
        anchor_lsn: seq,
        leaves: vec![d(seq as u8)],
        entity_refs: vec![(EntityKind::Node, seq, seq)],
        digest: d((seq + 100) as u8),
    }
}

#[test]
fn append_and_load_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChainStore::open(
        dir.path(),
        ChainFsyncMode::PerTransaction,
        ChainHashAlgorithm::Sha256,
    )
    .unwrap();
    let records: Vec<_> = (1..=5).map(rec).collect();
    for r in &records {
        store.append(r).unwrap();
    }
    let loaded = store.load().unwrap();
    assert_eq!(loaded, records);
}

#[test]
fn reopen_appends_after_existing() {
    let dir = tempfile::tempdir().unwrap();
    {
        let store = ChainStore::open(
            dir.path(),
            ChainFsyncMode::Batched,
            ChainHashAlgorithm::Sha256,
        )
        .unwrap();
        store.append(&rec(1)).unwrap();
        store.flush().unwrap();
    }
    let store = ChainStore::open(
        dir.path(),
        ChainFsyncMode::Batched,
        ChainHashAlgorithm::Sha256,
    )
    .unwrap();
    store.append(&rec(2)).unwrap();
    let loaded = store.load().unwrap();
    assert_eq!(loaded, vec![rec(1), rec(2)]);
}

#[test]
fn torn_trailing_record_yields_valid_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChainStore::open(
        dir.path(),
        ChainFsyncMode::Never,
        ChainHashAlgorithm::Sha256,
    )
    .unwrap();
    store.append(&rec(1)).unwrap();
    store.append(&rec(2)).unwrap();
    store.flush().unwrap();

    // Corrupt the tail: append a partial frame (a length prefix promising more
    // bytes than are present).
    let log_path = dir.path().join("chain.log");
    let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
    f.write_all(&999u32.to_be_bytes()).unwrap(); // frame len = 999
    f.write_all(&[0xAB, 0xCD]).unwrap(); // only 2 bytes of body
    f.sync_all().unwrap();

    let loaded = store.load().unwrap();
    assert_eq!(loaded, vec![rec(1), rec(2)], "torn tail must be dropped");
}

#[test]
fn head_checkpoint_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChainStore::open(
        dir.path(),
        ChainFsyncMode::Batched,
        ChainHashAlgorithm::Sha256,
    )
    .unwrap();
    assert!(store.read_head_checkpoint().unwrap().is_none());

    let head = ChainHead::genesis(ChainHashAlgorithm::Sha256, 3, 4242);
    store.write_head_checkpoint(&head).unwrap();
    let read = store.read_head_checkpoint().unwrap().unwrap();
    assert_eq!(read, head);

    // Overwrite is atomic and readable.
    let head2 = ChainHead {
        seq: 9,
        digest: d(7),
        commit_ts: 5000,
        anchor_lsn: 88,
        genesis_digest: head.genesis_digest,
    };
    store.write_head_checkpoint(&head2).unwrap();
    assert_eq!(store.read_head_checkpoint().unwrap().unwrap(), head2);
}

#[test]
fn open_rejects_bad_magic() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("chain.log");
    std::fs::write(&log_path, b"XXXXXXXX\x00\x00\x00\x01").unwrap();
    assert!(matches!(
        ChainStore::open(
            dir.path(),
            ChainFsyncMode::Batched,
            ChainHashAlgorithm::Sha256
        ),
        Err(ChainError::HeaderMismatch(_))
    ));
}

#[test]
fn empty_chain_loads_empty() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChainStore::open(
        dir.path(),
        ChainFsyncMode::Batched,
        ChainHashAlgorithm::Sha256,
    )
    .unwrap();
    assert!(store.load().unwrap().is_empty());
}

// ---- SHA-384 chains (ADR-0073 Phase 3) ----

fn d384(byte: u8) -> ChainDigest {
    ChainDigest::from_slice(&[byte; 48]).unwrap()
}

fn rec384(seq: u64) -> ChainTxRecord {
    ChainTxRecord {
        leaves: vec![d384(seq as u8)],
        digest: d384((seq + 100) as u8),
        ..rec(seq)
    }
}

#[test]
fn a_sha384_store_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChainStore::open(
        dir.path(),
        ChainFsyncMode::PerTransaction,
        ChainHashAlgorithm::Sha384,
    )
    .unwrap();
    assert_eq!(store.hash(), ChainHashAlgorithm::Sha384);
    let records: Vec<_> = (1..=3).map(rec384).collect();
    for r in &records {
        store.append(r).unwrap();
    }
    assert_eq!(store.load().unwrap(), records);
    let head = ChainHead::genesis(ChainHashAlgorithm::Sha384, 1, 2);
    store.write_head_checkpoint(&head).unwrap();
    assert_eq!(store.read_head_checkpoint().unwrap().unwrap(), head);

    // The log header records version 4.
    let bytes = std::fs::read(dir.path().join("chain.log")).unwrap();
    assert_eq!(&bytes[8..12], &4u32.to_be_bytes());
}

#[test]
fn an_existing_store_keeps_its_hash() {
    let dir = tempfile::tempdir().unwrap();
    {
        let store = ChainStore::open(
            dir.path(),
            ChainFsyncMode::Batched,
            ChainHashAlgorithm::Sha256,
        )
        .unwrap();
        store.append(&rec(1)).unwrap();
        store.flush().unwrap();
    }
    // Asking for SHA-384 does not change a SHA-256 chain.
    let store = ChainStore::open(
        dir.path(),
        ChainFsyncMode::Batched,
        ChainHashAlgorithm::Sha384,
    )
    .unwrap();
    assert_eq!(store.hash(), ChainHashAlgorithm::Sha256);
    assert_eq!(store.load().unwrap(), vec![rec(1)]);
}

#[test]
fn a_head_without_a_log_names_the_hash() {
    let dir = tempfile::tempdir().unwrap();
    {
        let store = ChainStore::open(
            dir.path(),
            ChainFsyncMode::Batched,
            ChainHashAlgorithm::Sha384,
        )
        .unwrap();
        store
            .write_head_checkpoint(&ChainHead::genesis(ChainHashAlgorithm::Sha384, 1, 2))
            .unwrap();
    }
    std::fs::remove_file(dir.path().join("chain.log")).unwrap();
    let store = ChainStore::open(
        dir.path(),
        ChainFsyncMode::Batched,
        ChainHashAlgorithm::Sha256,
    )
    .unwrap();
    assert_eq!(store.hash(), ChainHashAlgorithm::Sha384);
    assert!(store.read_head_checkpoint().unwrap().is_some());
}

#[test]
fn a_store_refuses_digests_of_another_hash() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChainStore::open(
        dir.path(),
        ChainFsyncMode::Batched,
        ChainHashAlgorithm::Sha256,
    )
    .unwrap();
    assert!(matches!(
        store.append(&rec384(1)),
        Err(ChainError::Corrupt(_))
    ));
    assert!(matches!(
        store.rewrite(&[rec384(1)]),
        Err(ChainError::Corrupt(_))
    ));
    assert!(matches!(
        store.write_head_checkpoint(&ChainHead::genesis(ChainHashAlgorithm::Sha384, 1, 2)),
        Err(ChainError::Corrupt(_))
    ));
}

#[test]
fn a_head_of_another_hash_than_the_log_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChainStore::open(
        dir.path(),
        ChainFsyncMode::Batched,
        ChainHashAlgorithm::Sha256,
    )
    .unwrap();
    // Write a SHA-384 head behind the store's back.
    let mut payload = b"ALCHEAD1".to_vec();
    payload.extend_from_slice(&2u32.to_be_bytes());
    payload.extend_from_slice(&ChainHead::genesis(ChainHashAlgorithm::Sha384, 1, 2).encode());
    std::fs::write(dir.path().join("head"), payload).unwrap();
    assert!(matches!(
        store.read_head_checkpoint(),
        Err(ChainError::HeaderMismatch(_))
    ));
}

#[test]
fn an_unknown_version_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("chain.log"), b"ALCHAIN1\x00\x00\x00\x05").unwrap();
    assert!(matches!(
        ChainStore::open(
            dir.path(),
            ChainFsyncMode::Batched,
            ChainHashAlgorithm::Sha256
        ),
        Err(ChainError::HeaderMismatch(_))
    ));
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("head"), b"ALCHEAD1\x00\x00\x00\x05").unwrap();
    assert!(matches!(
        ChainStore::open(
            dir.path(),
            ChainFsyncMode::Batched,
            ChainHashAlgorithm::Sha256
        ),
        Err(ChainError::HeaderMismatch(_))
    ));
}

/// Each write must fsync the directory after its rename (or create), or a
/// power loss can undo it (Issue #4055).
#[cfg(unix)]
#[test]
fn writes_fsync_the_chain_directory() {
    use crate::core::durable_fs::recorder::{DirSync, take};

    let dir = tempfile::tempdir().unwrap();
    let synced = |names: &[&str]| {
        vec![DirSync {
            dir: dir.path().to_path_buf(),
            names: names.iter().map(ToString::to_string).collect(),
        }]
    };
    let open = || {
        ChainStore::open(
            dir.path(),
            ChainFsyncMode::Batched,
            ChainHashAlgorithm::Sha256,
        )
        .unwrap()
    };

    take();
    let store = open();
    assert_eq!(take(), synced(&["chain.log"]), "a new log");

    store
        .write_head_checkpoint(&ChainHead::genesis(ChainHashAlgorithm::Sha256, 1, 2))
        .unwrap();
    assert_eq!(take(), synced(&["chain.log", "head"]), "a head checkpoint");

    store.rewrite(&[rec(1), rec(2)]).unwrap();
    assert_eq!(take(), synced(&["chain.log", "head"]), "a rewrite");

    drop(store);
    open();
    assert_eq!(take(), vec![], "opening an existing log creates nothing");
}

/// A chain of 0.6.0 or older keeps its format version until the first new
/// record. An old build cannot check that record, so it must refuse the chain.
#[test]
fn an_old_log_gets_the_new_version_with_its_first_new_record() {
    for (old, new, hash) in [
        (1u32, 3u32, ChainHashAlgorithm::Sha256),
        (2, 4, ChainHashAlgorithm::Sha384),
    ] {
        let record = |seq| match hash {
            ChainHashAlgorithm::Sha256 => rec(seq),
            ChainHashAlgorithm::Sha384 => rec384(seq),
        };
        for rewrite in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let open = || ChainStore::open(dir.path(), ChainFsyncMode::Batched, hash).unwrap();
            let version = |file: &str| {
                let bytes = std::fs::read(dir.path().join(file)).unwrap();
                u32::from_be_bytes(bytes[8..12].try_into().unwrap())
            };
            let head = ChainHead::genesis(hash, 1, 2);
            open().append(&record(1)).unwrap();
            let log = dir.path().join("chain.log");
            let mut bytes = std::fs::read(&log).unwrap();
            bytes[8..12].copy_from_slice(&old.to_be_bytes());
            std::fs::write(&log, bytes).unwrap();

            let store = open();
            store.write_head_checkpoint(&head).unwrap();
            assert_eq!((version("chain.log"), version("head")), (old, old));

            if rewrite {
                store.rewrite(&[record(1), record(2)]).unwrap();
            } else {
                store.append(&record(2)).unwrap();
            }
            store.append(&record(3)).unwrap();
            store.write_head_checkpoint(&head).unwrap();
            assert_eq!((version("chain.log"), version("head")), (new, new));
            drop(store);

            let store = open();
            assert_eq!(store.hash(), hash);
            assert_eq!(store.load().unwrap(), vec![record(1), record(2), record(3)]);
            assert_eq!(store.read_head_checkpoint().unwrap(), Some(head));
        }
    }
}
