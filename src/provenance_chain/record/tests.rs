use super::*;

fn d(byte: u8) -> ChainDigest {
    ChainDigest::from_slice(&[byte; 32]).unwrap()
}

fn sample_record(seq: u64) -> ChainTxRecord {
    ChainTxRecord {
        seq,
        commit_ts: 1_000 + seq as i64,
        commit_ts_logical: seq as u32,
        tx_id: 42 + seq,
        anchor_lsn: 7 + seq,
        leaves: vec![d(seq as u8), d((seq + 1) as u8)],
        entity_refs: vec![(EntityKind::Node, 10, 1), (EntityKind::Edge, 20, 2)],
        digest: d((seq + 3) as u8),
    }
}

#[test]
fn record_binary_round_trip() {
    let rec = sample_record(5);
    let encoded = rec.encode();
    let decoded = ChainTxRecord::decode(&encoded, ChainHashAlgorithm::Sha256).unwrap();
    assert_eq!(rec, decoded);
}

#[test]
fn record_decode_rejects_trailing_bytes() {
    let mut encoded = sample_record(1).encode();
    encoded.push(0xAB);
    assert!(matches!(
        ChainTxRecord::decode(&encoded, ChainHashAlgorithm::Sha256),
        Err(ChainError::BadFraming(_))
    ));
}

#[test]
fn record_decode_rejects_truncation() {
    let encoded = sample_record(1).encode();
    assert!(
        ChainTxRecord::decode(&encoded[..encoded.len() - 4], ChainHashAlgorithm::Sha256).is_err()
    );
}

#[test]
fn head_binary_round_trip() {
    let head = ChainHead::genesis(ChainHashAlgorithm::Sha256, 99, 12345);
    let decoded = ChainHead::decode(&head.encode(), ChainHashAlgorithm::Sha256).unwrap();
    assert_eq!(head, decoded);
    assert_eq!(head.seq, 0);
    assert_eq!(head.digest, head.genesis_digest);
}

#[cfg(feature = "serde")]
#[test]
fn record_serde_uses_hex_digests() {
    let rec = sample_record(2);
    let json = serde_json::to_string(&rec).unwrap();
    assert!(json.contains(&super::super::canonical::to_hex(rec.digest)));
    let back: ChainTxRecord = serde_json::from_str(&json).unwrap();
    assert_eq!(rec, back);
}
