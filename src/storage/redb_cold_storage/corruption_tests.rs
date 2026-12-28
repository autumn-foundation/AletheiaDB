//! Decoding of damaged cold-storage records.
//!
//! A cold record is read back from disk by `decode_node_version` /
//! `decode_edge_version`. Every field that can be out of range on disk (ids,
//! time ranges, provenance confidence, nested arrays, sparse vectors) must
//! come back as a `corruption` error that names the field, never as a panic
//! or a silently wrong version. These tests build records the encoder would
//! never write and check the decoder refuses each one.

use super::*;
use crate::core::interning::GLOBAL_INTERNER;

const MAX_ID: u64 = u64::MAX;

type NodeDamage = fn(&mut SerializableNodeVersion);
type EdgeDamage = fn(&mut SerializableEdgeVersion);

fn node_record() -> SerializableNodeVersion {
    SerializableNodeVersion {
        id: 7,
        node_id: 11,
        temporal_valid_start: 1_000,
        temporal_valid_end: 2_000,
        temporal_tx_start: 1_000,
        temporal_tx_end: 2_000,
        label: "Person".to_string(),
        data: SerializableVersionData::Anchor {
            properties: vec![("name".to_string(), SerializablePropertyValue::Int(1))],
            vector_snapshot_id: None,
        },
        next_version: None,
        prev_version: None,
        provenance: None,
    }
}

fn edge_record() -> SerializableEdgeVersion {
    SerializableEdgeVersion {
        id: 8,
        edge_id: 12,
        temporal_valid_start: 1_000,
        temporal_valid_end: 2_000,
        temporal_tx_start: 1_000,
        temporal_tx_end: 2_000,
        label: "KNOWS".to_string(),
        source: 1,
        target: 2,
        data: SerializableVersionData::Anchor {
            properties: Vec::new(),
            vector_snapshot_id: None,
        },
        next_version: None,
        prev_version: None,
        provenance: None,
    }
}

fn tagged<T: bitcode::Encode>(magic: [u8; 4], record: &T) -> Vec<u8> {
    let mut out = magic.to_vec();
    out.extend_from_slice(&bitcode::encode(record));
    out
}

fn node_err(record: &SerializableNodeVersion) -> String {
    decode_node_version(&tagged(COLD_RECORD_MAGIC_V3, record))
        .expect_err("damaged node record must not decode")
        .to_string()
}

fn edge_err(record: &SerializableEdgeVersion) -> String {
    decode_edge_version(&tagged(COLD_RECORD_MAGIC_V3, record))
        .expect_err("damaged edge record must not decode")
        .to_string()
}

fn assert_mentions(err: &str, needle: &str) {
    assert!(err.contains(needle), "expected {needle:?} in {err:?}");
}

#[test]
fn baseline_records_decode() {
    let node = decode_node_version(&tagged(COLD_RECORD_MAGIC_V3, &node_record())).unwrap();
    assert_eq!(node.node_id.as_u64(), 11);
    let edge = decode_edge_version(&tagged(COLD_RECORD_MAGIC_V3, &edge_record())).unwrap();
    assert_eq!((edge.source.as_u64(), edge.target.as_u64()), (1, 2));
}

#[test]
fn truncated_tagged_node_record_is_corruption_not_legacy() {
    for (magic, generation) in [(COLD_RECORD_MAGIC_V3, "V3"), (COLD_RECORD_MAGIC_V2, "V2")] {
        let mut bytes = tagged(magic, &node_record());
        bytes.truncate(magic.len() + 3);
        let err = decode_node_version(&bytes).unwrap_err().to_string();
        assert_mentions(&err, &format!("Failed to decode node version {generation}"));
    }
}

#[test]
fn truncated_tagged_edge_record_is_corruption_not_legacy() {
    for (magic, generation) in [(COLD_RECORD_MAGIC_V3, "V3"), (COLD_RECORD_MAGIC_V2, "V2")] {
        let mut bytes = tagged(magic, &edge_record());
        bytes.truncate(magic.len() + 3);
        let err = decode_edge_version(&bytes).unwrap_err().to_string();
        assert_mentions(&err, &format!("Failed to decode edge version {generation}"));
    }
}

#[test]
fn untagged_garbage_fails_the_legacy_decode() {
    let garbage = [0x01, 0x02, 0x03];
    assert_mentions(
        &decode_node_version(&garbage).unwrap_err().to_string(),
        "Failed to decode node version V1",
    );
    assert_mentions(
        &decode_edge_version(&garbage).unwrap_err().to_string(),
        "Failed to decode edge version V1",
    );
}

#[test]
fn inverted_time_ranges_are_rejected() {
    let mut node = node_record();
    node.temporal_valid_start = 5_000;
    assert_mentions(&node_err(&node), "Invalid valid time range");

    let mut node = node_record();
    node.temporal_tx_start = 5_000;
    assert_mentions(&node_err(&node), "Invalid transaction time range");

    let mut edge = edge_record();
    edge.temporal_valid_start = 5_000;
    assert_mentions(&edge_err(&edge), "Invalid valid time range");

    let mut edge = edge_record();
    edge.temporal_tx_start = 5_000;
    assert_mentions(&edge_err(&edge), "Invalid transaction time range");
}

#[test]
fn out_of_range_node_ids_are_rejected() {
    let cases: [(NodeDamage, &str); 4] = [
        (|r| r.id = MAX_ID, "Invalid version ID"),
        (|r| r.node_id = MAX_ID, "Invalid node ID"),
        (|r| r.next_version = Some(MAX_ID), "Invalid next version ID"),
        (|r| r.prev_version = Some(MAX_ID), "Invalid prev version ID"),
    ];
    for (damage, needle) in cases {
        let mut record = node_record();
        damage(&mut record);
        assert_mentions(&node_err(&record), needle);
    }
}

#[test]
fn out_of_range_edge_ids_are_rejected() {
    let cases: [(EdgeDamage, &str); 6] = [
        (|r| r.id = MAX_ID, "Invalid version ID"),
        (|r| r.edge_id = MAX_ID, "Invalid edge ID"),
        (|r| r.source = MAX_ID, "Invalid source ID"),
        (|r| r.target = MAX_ID, "Invalid target ID"),
        (|r| r.next_version = Some(MAX_ID), "Invalid next version ID"),
        (|r| r.prev_version = Some(MAX_ID), "Invalid prev version ID"),
    ];
    for (damage, needle) in cases {
        let mut record = edge_record();
        damage(&mut record);
        assert_mentions(&edge_err(&record), needle);
    }
}

#[test]
fn out_of_range_provenance_confidence_is_rejected() {
    let bad = || SerializableProvenance {
        source: Some("ingest".to_string()),
        confidence: Some(1.5),
        note: None,
        correlation_id: None,
        principal: None,
    };
    let mut node = node_record();
    node.provenance = Some(bad());
    assert_mentions(&node_err(&node), "Invalid persisted provenance");

    let mut edge = edge_record();
    edge.provenance = Some(bad());
    assert_mentions(&edge_err(&edge), "Invalid persisted provenance");
}

#[test]
fn v2_records_keep_provenance_without_principal() {
    let provenance = || SerializableProvenanceV2 {
        source: Some("ingest".to_string()),
        confidence: Some(0.5),
        note: None,
        correlation_id: None,
    };
    let base = edge_record();
    let edge_v2 = SerializableEdgeVersionV2 {
        id: base.id,
        edge_id: base.edge_id,
        temporal_valid_start: base.temporal_valid_start,
        temporal_valid_end: base.temporal_valid_end,
        temporal_tx_start: base.temporal_tx_start,
        temporal_tx_end: base.temporal_tx_end,
        label: base.label,
        source: base.source,
        target: base.target,
        data: base.data,
        next_version: None,
        prev_version: None,
        provenance: Some(provenance()),
    };
    let edge = decode_edge_version(&tagged(COLD_RECORD_MAGIC_V2, &edge_v2)).unwrap();
    let p = edge.provenance.expect("V2 provenance survives the upgrade");
    assert_eq!(p.source(), Some("ingest"));
    assert_eq!(p.principal(), None);
}

#[test]
fn damaged_nested_array_is_rejected() {
    let mut node = node_record();
    node.data = SerializableVersionData::Anchor {
        properties: vec![(
            "tags".to_string(),
            SerializablePropertyValue::Array(vec![0xFF, 0xFF, 0xFF]),
        )],
        vector_snapshot_id: None,
    };
    assert_mentions(&node_err(&node), "Failed to decode array");
}

#[test]
fn invalid_sparse_vector_is_rejected() {
    let mut node = node_record();
    node.data = SerializableVersionData::Delta {
        changed: vec![(
            "embedding".to_string(),
            SerializablePropertyValue::SparseVector {
                dimension: 4,
                indices: vec![9],
                values: vec![1.0],
            },
        )],
        removed: Vec::new(),
    };
    assert_mentions(&node_err(&node), "Invalid sparse vector");
}

#[test]
fn delta_with_every_array_element_kind_round_trips() {
    use crate::core::property::PropertyValue;
    use crate::storage::version::{PropertyDelta, VersionData};

    let key = GLOBAL_INTERNER.intern("mixed").unwrap();
    let gone = GLOBAL_INTERNER.intern("gone").unwrap();
    let array = PropertyValue::array(vec![
        PropertyValue::Null,
        PropertyValue::Bool(true),
        PropertyValue::Int(-3),
        PropertyValue::Float(2.5),
        PropertyValue::string("s"),
        PropertyValue::bytes([1, 2]),
        PropertyValue::vector([0.25, 0.5]),
    ]);
    let mut delta = PropertyDelta::new();
    delta.changed.insert(key, array.clone());
    delta.removed.insert(gone);

    let decoded = decode_version_data(
        encode_version_data(&VersionData::Delta { delta }),
        ColdExtension::default(),
    )
    .unwrap();
    let VersionData::Delta { delta } = decoded else {
        panic!("delta must stay a delta");
    };
    assert_eq!(delta.changed.get(&key), Some(&array));
    assert!(delta.removed.contains(&gone));
}
