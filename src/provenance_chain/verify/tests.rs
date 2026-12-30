use super::*;
use crate::provenance_chain::canonical::{ChainDigest, ChainHashAlgorithm};

/// A SHA-256-length digest of one repeated byte.
fn d(byte: u8) -> ChainDigest {
    ChainDigest::from_slice(&[byte; 32]).unwrap()
}

/// `digest` with its first byte flipped (a tamper).
fn flipped(digest: ChainDigest) -> ChainDigest {
    let mut bytes = digest.as_bytes().to_vec();
    bytes[0] ^= 0xFF;
    ChainDigest::from_slice(&bytes).unwrap()
}
use crate::core::property::PropertyValue;
use std::collections::HashMap;

/// A synthetic in-memory version source keyed by (kind, id, version_id).
#[derive(Default)]
struct MapSource {
    map: HashMap<(EntityKind, u64, u64), VersionHashInput>,
}

impl MapSource {
    fn insert(&mut self, input: VersionHashInput) {
        self.map.insert(
            (input.entity_kind, input.entity_id, input.version_id),
            input,
        );
    }
}

impl VersionSource for MapSource {
    fn fetch(&self, kind: EntityKind, id: u64, version_id: u64) -> Option<VersionHashInput> {
        self.map.get(&(kind, id, version_id)).cloned()
    }
}

fn input(id: u64, vid: u64, name: &str) -> VersionHashInput {
    VersionHashInput {
        entity_kind: EntityKind::Node,
        entity_id: id,
        version_id: vid,
        prev_version_id: None,
        restated_prev: None,
        label: "Person".to_string(),
        source: None,
        target: None,
        valid_from: Some(100),
        valid_to: None,
        transaction_from: Some(100),
        transaction_to: None,
        is_current: true,
        is_tombstone: false,
        provenance: None,
        properties: vec![("name".to_string(), PropertyValue::string(name))],
    }
}

/// Build a clean chain of N single-version transactions plus a source and genesis.
fn build_chain(specs: &[(u64, u64, &str)]) -> (Vec<ChainTxRecord>, MapSource, ChainHead) {
    let genesis = ChainHead::genesis(ChainHashAlgorithm::Sha256, 1, 0);
    let mut src = MapSource::default();
    let mut records = Vec::new();
    let mut prev = genesis.digest;
    for (i, (id, vid, name)) in specs.iter().enumerate() {
        let vi = input(*id, *vid, name);
        src.insert(vi.clone());
        let leaf = version_leaf(ChainHashAlgorithm::Sha256, &vi);
        let seq = (i + 1) as u64;
        let commit_ts = 1000 + seq as i64;
        let commit_ts_logical = 0u32;
        let tx_id = seq;
        let txd = tx_digest(
            ChainHashAlgorithm::Sha256,
            commit_ts,
            commit_ts_logical,
            &[leaf],
        );
        let digest = chain_step(&prev, &txd);
        records.push(ChainTxRecord {
            seq,
            commit_ts,
            commit_ts_logical,
            tx_id,
            anchor_lsn: seq,
            leaves: vec![leaf],
            entity_refs: vec![(EntityKind::Node, *id, *vid)],
            digest,
        });
        prev = digest;
    }
    (records, src, genesis)
}

#[test]
fn verify_full_passes_on_clean_chain() {
    let (records, src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b"), (3, 1, "c")]);
    let v = verify_full(&records, &src, &genesis);
    assert!(v.passed, "reason: {:?}", v.reason);
    assert_eq!(v.transactions_checked, 3);
    assert_eq!(v.head_seq, 3);
    assert!(v.earliest_broken_seq.is_none());
}

#[test]
fn verify_full_localizes_a_mutated_version() {
    let (records, mut src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b"), (3, 1, "c")]);
    // Tamper the stored version content of the entity in tx 2.
    src.insert(input(2, 1, "TAMPERED"));
    let v = verify_full(&records, &src, &genesis);
    assert!(!v.passed);
    assert_eq!(v.earliest_broken_seq, Some(2));
}

#[test]
fn verify_full_detects_deleted_transaction() {
    let (mut records, src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b"), (3, 1, "c")]);
    // Delete the middle transaction; the fold breaks at what is now seq 3.
    records.remove(1);
    let v = verify_full(&records, &src, &genesis);
    assert!(!v.passed);
    // seq 1 still folds from genesis; the break is at the record after it.
    assert_eq!(v.earliest_broken_seq, Some(3));
}

#[test]
fn verify_full_detects_single_mutated_leaf() {
    let (mut records, src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b")]);
    // Flip a byte of a sealed leaf.
    records[0].leaves[0] = flipped(records[0].leaves[0]);
    let v = verify_full(&records, &src, &genesis);
    assert!(!v.passed);
    assert_eq!(v.earliest_broken_seq, Some(1));
}

/// AC1 (reorder): moving a transaction to a different point in the timeline
/// changes the head digest and is caught + localized. We swap two records'
/// commit timestamps (their timeline position) while leaving the sealed
/// digests untouched: the fold re-orders by commit timestamp, recomputes each
/// `tx_digest` (which binds the commit timestamp), and no longer reproduces
/// the sealed digests.
#[test]
fn verify_full_detects_reordered_transactions() {
    let (mut records, src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b"), (3, 1, "c")]);
    let clean_head = records.last().unwrap().digest;

    // Swap the commit timestamps of tx 1 and tx 2 — a timeline reorder.
    let ts0 = records[0].commit_ts;
    records[0].commit_ts = records[1].commit_ts;
    records[1].commit_ts = ts0;

    let v = verify_full(&records, &src, &genesis);
    assert!(!v.passed, "a transaction reorder must be detected");
    assert!(
        v.earliest_broken_seq.is_some(),
        "reorder tamper is localized"
    );
    // The reorder necessarily changes the canonical head digest.
    assert_ne!(
        v.head_digest_hex,
        crate::provenance_chain::canonical::to_hex(clean_head),
        "reorder must change the folded head digest"
    );
}

/// AC1 (insert): a forged transaction spliced into the chain is caught +
/// localized. The forged record references a version that stored history does
/// not contain, so its leaf cannot be reproduced — the fold breaks exactly at
/// the forged sequence.
#[test]
fn verify_full_detects_forged_inserted_transaction() {
    let (mut records, src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b"), (3, 1, "c")]);

    // Fabricate a record that sorts between tx 1 and tx 2 but references a
    // version (entity 999) absent from the source.
    let forged = ChainTxRecord {
        seq: 99,
        commit_ts: records[0].commit_ts + 1,
        commit_ts_logical: 0,
        tx_id: 12345,
        anchor_lsn: 42,
        leaves: vec![d(0xAA)],
        entity_refs: vec![(EntityKind::Node, 999, 999)],
        digest: d(0xBB),
    };
    records.insert(1, forged);

    let v = verify_full(&records, &src, &genesis);
    assert!(!v.passed, "a forged inserted transaction must be detected");
    assert_eq!(
        v.earliest_broken_seq,
        Some(99),
        "the forged record's sequence is localized"
    );
}

#[test]
fn verify_entity_passes_clean_without_full_scan() {
    let (records, src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b"), (1, 2, "a2")]);
    let index = EntityIndex::build(&records);
    let v = verify_entity(&records, &index, (EntityKind::Node, 1), &genesis, &src);
    assert!(v.passed, "reason: {:?}", v.reason);
    // Entity 1 appears in tx 1 and tx 3 only.
    assert_eq!(v.transactions_checked, 2);
}

#[test]
fn sealed_record_names_the_transaction_that_sealed_a_version() {
    let (records, _src, _genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b"), (1, 2, "a2")]);
    let index = EntityIndex::build(&records);
    assert_eq!(index.sealed_record(EntityKind::Node, 1, 1), Some(0));
    assert_eq!(index.sealed_record(EntityKind::Node, 1, 2), Some(2));
    assert_eq!(index.sealed_record(EntityKind::Node, 2, 1), Some(1));
    // Unknown version of a known entity, unknown entity, wrong kind.
    assert_eq!(index.sealed_record(EntityKind::Node, 1, 9), None);
    assert_eq!(index.sealed_record(EntityKind::Node, 7, 1), None);
    assert_eq!(index.sealed_record(EntityKind::Edge, 1, 1), None);
}

#[test]
fn verify_entity_catches_mutation() {
    let (records, mut src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b"), (1, 2, "a2")]);
    let index = EntityIndex::build(&records);
    src.insert(input(1, 2, "HACKED"));
    let v = verify_entity(&records, &index, (EntityKind::Node, 1), &genesis, &src);
    assert!(!v.passed);
    assert_eq!(v.earliest_broken_seq, Some(3));
}

#[test]
fn verify_against_anchor_passes_on_extension() {
    let (records, _src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b"), (3, 1, "c")]);
    let anchor = ChainHead {
        seq: 2,
        digest: records[1].digest,
        commit_ts: records[1].commit_ts,
        anchor_lsn: records[1].anchor_lsn,
        genesis_digest: genesis.genesis_digest,
    };
    let v = verify_against_anchor(&records, &genesis, &anchor);
    assert!(v.passed, "reason: {:?}", v.reason);
}

#[test]
fn verify_against_anchor_detects_truncation() {
    let (records, _src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b"), (3, 1, "c")]);
    let anchor = ChainHead {
        seq: 3,
        digest: records[2].digest,
        commit_ts: records[2].commit_ts,
        anchor_lsn: records[2].anchor_lsn,
        genesis_digest: genesis.genesis_digest,
    };
    // Roll back to only 2 records.
    let truncated = &records[..2];
    let v = verify_against_anchor(truncated, &genesis, &anchor);
    assert!(!v.passed);
    assert_eq!(v.earliest_broken_seq, Some(3));
    assert!(v.reason.unwrap().contains("rollback"));
}

#[test]
fn verify_against_anchor_detects_fork() {
    let (records, _src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b"), (3, 1, "c")]);
    let anchor = ChainHead {
        seq: 2,
        // A digest that does not match the real record at seq 2.
        digest: d(0x11),
        commit_ts: records[1].commit_ts,
        anchor_lsn: records[1].anchor_lsn,
        genesis_digest: genesis.genesis_digest,
    };
    let v = verify_against_anchor(&records, &genesis, &anchor);
    assert!(!v.passed);
    assert_eq!(v.earliest_broken_seq, Some(2));
    assert!(v.reason.unwrap().contains("fork"));
}

/// Issue #3351 finding 3: a forged log whose record at `anchor.seq` carries
/// the known anchor digest but whose fold is broken must be REJECTED (the
/// old compare-stored-digest path accepted it).
#[test]
fn verify_against_anchor_rejects_forged_digest_with_broken_fold() {
    let (records, _src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b"), (3, 1, "c")]);
    let anchor = ChainHead {
        seq: 2,
        digest: records[1].digest,
        commit_ts: records[1].commit_ts,
        anchor_lsn: records[1].anchor_lsn,
        genesis_digest: genesis.genesis_digest,
    };
    // Forge a log: keep the anchor digest at seq 2, but corrupt the leaves so
    // the fold no longer produces that digest.
    let mut forged = records;
    forged[1].leaves[0] = flipped(forged[1].leaves[0]); // break the fold under the anchored digest
    let v = verify_against_anchor(&forged, &genesis, &anchor);
    assert!(!v.passed, "forged log must be rejected");
    assert!(
        v.reason.as_deref().unwrap().contains("forged")
            || v.reason.as_deref().unwrap().contains("tampered")
    );
}

/// A source whose versions carry a stored transaction-time end.
struct StoredEnd(MapSource, i64);

impl VersionSource for StoredEnd {
    fn fetch(&self, kind: EntityKind, id: u64, version_id: u64) -> Option<VersionHashInput> {
        self.0.fetch(kind, id, version_id)
    }

    fn fetch_stored_ends(&self, _: EntityKind, _: u64, _: u64) -> Option<StoredIntervalEnds> {
        Some(StoredIntervalEnds {
            valid_to: None,
            transaction_to: Some(self.1),
        })
    }
}

#[test]
fn verify_full_detects_a_stored_end_before_the_start() {
    let (records, src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b")]);
    let mut src = StoredEnd(src, 100);
    assert!(verify_full(&records, &src, &genesis).passed, "control");
    src.1 = 99;
    let v = verify_full(&records, &src, &genesis);
    assert!(!v.passed);
    assert_eq!(v.earliest_broken_seq, Some(1));
}

#[test]
fn a_fault_outside_the_leaves_is_placed_by_its_commit_time() {
    // Records commit at 1001, 1002 and 1003.
    let (records, src, genesis) = build_chain(&[(1, 1, "a"), (2, 1, "b"), (3, 1, "c")]);
    let place = |commit_ts| {
        let v = verify_full(&records, &src, &genesis).failed_outside_leaves(
            &records,
            commit_ts,
            "why".to_string(),
        );
        assert!(!v.passed);
        assert_eq!(v.reason.as_deref(), Some("why"));
        v.earliest_broken_seq
    };
    assert_eq!(place(Some(1002)), Some(2), "that commit");
    assert_eq!(place(Some(1)), Some(1), "the first one after it");
    assert_eq!(place(Some(9999)), Some(3), "newer than the head");
    assert_eq!(place(None), Some(3), "no commit time");
}

/// Issue #4292: replay gave a structural version another id than the one an old
/// leaf binds.
#[test]
fn an_old_leaf_verifies_after_replay_changed_a_structural_id() {
    use crate::core::id::STRUCTURAL_VERSION_TAG;
    use crate::provenance_chain::canonical::RestatedLink;

    let hash = ChainHashAlgorithm::Sha256;
    let genesis = ChainHead::genesis(hash, 0, 0);
    let sealed = VersionHashInput {
        prev_version_id: Some(11 | STRUCTURAL_VERSION_TAG),
        ..input(1, 10, "a")
    };
    let leaves = vec![version_leaf(hash, &sealed)];
    let digest = chain_step(&genesis.digest, &tx_digest(hash, 1001, 0, &leaves));
    let records = vec![ChainTxRecord {
        seq: 1,
        commit_ts: 1001,
        commit_ts_logical: 0,
        tx_id: 1,
        anchor_lsn: 0,
        leaves,
        entity_refs: vec![(EntityKind::Node, 1, 10)],
        digest,
    }];
    let index = EntityIndex::build(&records);
    let verify = |name: &str| {
        let mut src = MapSource::default();
        src.insert(VersionHashInput {
            prev_version_id: Some(12 | STRUCTURAL_VERSION_TAG),
            restated_prev: Some(RestatedLink {
                prev_write_id: 1,
                carried: true,
            }),
            ..input(1, 10, name)
        });
        (
            verify_full(&records, &src, &genesis).passed,
            verify_entity(&records, &index, (EntityKind::Node, 1), &genesis, &src).passed,
        )
    };
    assert_eq!(verify("a"), (true, true));
    assert_eq!(verify("edited"), (false, false));
}
