use super::*;
use crate::provenance_chain::canonical::EntityKind;

fn rec(seq: u64) -> ChainTxRecord {
    ChainTxRecord {
        seq,
        commit_ts: 1000 + seq as i64,
        commit_ts_logical: 0,
        tx_id: seq,
        anchor_lsn: seq,
        leaves: vec![[seq as u8; 32]],
        entity_refs: vec![(EntityKind::Node, seq, seq)],
        digest: [(seq + 100) as u8; 32],
    }
}

#[test]
fn append_and_load_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChainStore::open(dir.path(), ChainFsyncMode::PerTransaction).unwrap();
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
        let store = ChainStore::open(dir.path(), ChainFsyncMode::Batched).unwrap();
        store.append(&rec(1)).unwrap();
        store.flush().unwrap();
    }
    let store = ChainStore::open(dir.path(), ChainFsyncMode::Batched).unwrap();
    store.append(&rec(2)).unwrap();
    let loaded = store.load().unwrap();
    assert_eq!(loaded, vec![rec(1), rec(2)]);
}

#[test]
fn torn_trailing_record_yields_valid_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChainStore::open(dir.path(), ChainFsyncMode::Never).unwrap();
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
    let store = ChainStore::open(dir.path(), ChainFsyncMode::Batched).unwrap();
    assert!(store.read_head_checkpoint().unwrap().is_none());

    let head = ChainHead::genesis(3, 4242);
    store.write_head_checkpoint(&head).unwrap();
    let read = store.read_head_checkpoint().unwrap().unwrap();
    assert_eq!(read, head);

    // Overwrite is atomic and readable.
    let head2 = ChainHead {
        seq: 9,
        digest: [7u8; 32],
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
        ChainStore::open(dir.path(), ChainFsyncMode::Batched),
        Err(ChainError::HeaderMismatch(_))
    ));
}

#[test]
fn empty_chain_loads_empty() {
    let dir = tempfile::tempdir().unwrap();
    let store = ChainStore::open(dir.path(), ChainFsyncMode::Batched).unwrap();
    assert!(store.load().unwrap().is_empty());
}
