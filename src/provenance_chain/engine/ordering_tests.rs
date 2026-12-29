//! Issue #3351 finding 4b: the head digest is a deterministic function of the
//! commit-timestamp-ordered record set, independent of enqueue arrival order.

use super::*;
use crate::core::property::PropertyValue;
use crate::provenance_chain::canonical::VersionHashInput;
use std::collections::HashMap;

struct MapSource(HashMap<(EntityKind, u64, u64), VersionHashInput>);
impl VersionSource for MapSource {
    fn fetch(&self, kind: EntityKind, id: u64, version_id: u64) -> Option<VersionHashInput> {
        self.0.get(&(kind, id, version_id)).cloned()
    }
}

fn vinput(id: u64, vid: u64) -> VersionHashInput {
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
        properties: vec![("name".to_string(), PropertyValue::string("n"))],
    }
}

/// Seal `specs` (each `(commit_ts, logical, entity_id, version_id)`) into a
/// fresh chain via the synchronous path and return the resulting head digest.
fn head_after(specs: &[(i64, u32, u64, u64)]) -> crate::provenance_chain::ChainDigest {
    let dir = tempfile::tempdir().unwrap();
    let mut map = HashMap::new();
    for (_, _, id, vid) in specs {
        let vi = vinput(*id, *vid);
        map.insert((vi.entity_kind, vi.entity_id, vi.version_id), vi);
    }
    let source: Arc<dyn VersionSource + Send + Sync> = Arc::new(MapSource(map));
    let config = ChainConfig {
        enabled: true,
        fsync: ChainFsyncMode::Never,
        dir: None,
    };
    let chain = ProvenanceChain::open(
        &config,
        dir.path(),
        1,
        0,
        crate::provenance_chain::ChainHashAlgorithm::Sha256,
        source,
    )
    .unwrap();
    for (commit_ts, logical, id, vid) in specs {
        chain
            .seal_pending_sync(PendingTx {
                commit_ts_micros: *commit_ts,
                commit_ts_logical: *logical,
                tx_id: *vid, // arbitrary metadata; not folded
                anchor_lsn: 1,
                entity_refs: vec![(EntityKind::Node, *id, *vid)],
            })
            .unwrap();
    }
    chain.head().digest
}

#[test]
fn out_of_order_enqueue_yields_same_head_as_in_order() {
    // Three transactions with distinct commit timestamps.
    let in_order = [(100, 0, 1, 1), (200, 0, 2, 2), (300, 0, 3, 3)];
    let reversed = [(300, 0, 3, 3), (100, 0, 1, 1), (200, 0, 2, 2)];
    let shuffled = [(200, 0, 2, 2), (300, 0, 3, 3), (100, 0, 1, 1)];

    let h_in = head_after(&in_order);
    let h_rev = head_after(&reversed);
    let h_shuf = head_after(&shuffled);

    assert_eq!(
        h_in, h_rev,
        "reverse-order enqueue must match in-order head"
    );
    assert_eq!(h_in, h_shuf, "shuffled enqueue must match in-order head");
}

#[test]
fn same_wallclock_distinct_logical_stays_ordered() {
    // Two transactions in the same microsecond, distinguished by logical.
    let a = [(100, 1, 1, 1), (100, 2, 2, 2)];
    let b = [(100, 2, 2, 2), (100, 1, 1, 1)];
    assert_eq!(head_after(&a), head_after(&b));
}

/// A SHA-384 chain seals, verifies, survives a reopen with its hash, and
/// ignores the hash a reopen asks for (ADR-0073 Phase 3).
#[test]
fn a_sha384_chain_seals_verifies_and_reopens() {
    use crate::provenance_chain::ChainHashAlgorithm;
    let dir = tempfile::tempdir().unwrap();
    let mut map = HashMap::new();
    for (id, vid) in [(1, 1), (2, 2)] {
        let vi = vinput(id, vid);
        map.insert((vi.entity_kind, vi.entity_id, vi.version_id), vi);
    }
    let source: Arc<dyn VersionSource + Send + Sync> = Arc::new(MapSource(map));
    let config = ChainConfig {
        enabled: true,
        fsync: ChainFsyncMode::PerTransaction,
        dir: None,
    };
    let seal = |chain: &ProvenanceChain, ts: i64, id: u64| {
        chain
            .seal_pending_sync(PendingTx {
                commit_ts_micros: ts,
                commit_ts_logical: 0,
                tx_id: id,
                anchor_lsn: 1,
                entity_refs: vec![(EntityKind::Node, id, id)],
            })
            .unwrap();
    };

    let head = {
        let chain = ProvenanceChain::open(
            &config,
            dir.path(),
            1,
            0,
            ChainHashAlgorithm::Sha384,
            Arc::clone(&source),
        )
        .unwrap();
        assert_eq!(chain.hash_algorithm(), ChainHashAlgorithm::Sha384);
        seal(&chain, 100, 1);
        let head = chain.head();
        assert_eq!(head.digest.as_bytes().len(), 48);
        assert_eq!(head.hash_algorithm(), ChainHashAlgorithm::Sha384);
        assert!(chain.verify_full().passed);
        chain.checkpoint().unwrap();
        chain.shutdown();
        head
    };

    let chain = ProvenanceChain::open(
        &config,
        dir.path(),
        1,
        0,
        ChainHashAlgorithm::Sha256,
        source,
    )
    .unwrap();
    assert_eq!(chain.hash_algorithm(), ChainHashAlgorithm::Sha384);
    assert_eq!(chain.head(), head);
    seal(&chain, 200, 2);
    assert!(chain.verify_full().passed);
    assert!(chain.verify_against_anchor(&head).passed);
    assert!(chain.verify_entity(EntityKind::Node, 2).passed);
}
