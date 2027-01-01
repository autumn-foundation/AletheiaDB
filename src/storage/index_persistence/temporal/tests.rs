use super::*;
use crate::core::id::{NodeId, VersionId};
use crate::core::property::{PropertyMapBuilder, PropertyValue};
use crate::core::temporal::{BiTemporalInterval, TimeRange};
use crate::core::version::{NodeVersion, VersionData};
use crate::storage::index_persistence::formats::*;
use std::sync::Arc;
use tempfile::tempdir;

#[test]
fn test_temporal_index_round_trip() {
    use crate::core::GLOBAL_INTERNER;
    let dir = tempdir().unwrap();
    let path = dir.path().join("temporal.idx");

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let mut data = new_temporal_index_data();
    data.node_versions.push(NodeVersionEntry {
        version_id: 100,
        node_id: 1,
        label_idx: label.as_u32(),
        valid_from: 1000,
        valid_from_logical: 0,
        valid_to: Some(2000),
        valid_to_logical: Some(0),
        tx_time: 1000,
        tx_time_logical: 0,
        version_type: PersistedVersionType::Anchor,
        properties: PersistedPropertyMap { entries: vec![] },
        vector_snapshot_id: Some(42),
        provenance: None,
        tx_end: None,
        tx_end_logical: None,
        prev_version: None,
        next_version: None,
    });
    data.node_anchors.push(NodeAnchorEntry {
        node_id: 1,
        anchor_tx_time: 1000,
        full_state: PersistedPropertyMap { entries: vec![] },
        vector_snapshot_id: Some(42),
    });

    save_temporal_index(&data, &path).unwrap();
    let loaded = load_temporal_index(&path).unwrap();

    assert_eq!(loaded.node_versions.len(), 1);
    assert_eq!(loaded.node_anchors.len(), 1);
    assert_eq!(loaded.node_versions[0].vector_snapshot_id, Some(42));
}

#[test]
fn test_temporal_index_encrypted_round_trip() {
    use crate::core::GLOBAL_INTERNER;
    use crate::encryption::Aes256GcmCipher;
    use zeroize::Zeroizing;

    let dir = tempdir().unwrap();
    let path = dir.path().join("temporal.idx");
    let cipher: Arc<dyn Cipher> = {
        let mut key = Zeroizing::new([0u8; 32]);
        key[2] = 0x7F;
        Arc::new(Aes256GcmCipher::new(&key))
    };

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let mut data = new_temporal_index_data();
    data.node_versions.push(NodeVersionEntry {
        version_id: 100,
        node_id: 1,
        label_idx: label.as_u32(),
        valid_from: 1000,
        valid_from_logical: 0,
        valid_to: Some(2000),
        valid_to_logical: Some(0),
        tx_time: 1000,
        tx_time_logical: 0,
        version_type: PersistedVersionType::Anchor,
        properties: PersistedPropertyMap { entries: vec![] },
        vector_snapshot_id: Some(42),
        provenance: None,
        tx_end: None,
        tx_end_logical: None,
        prev_version: None,
        next_version: None,
    });

    save_temporal_index_with_cipher(&data, &path, Some(&cipher)).unwrap();
    assert!(super::super::common::is_encrypted_index(
        &std::fs::read(&path).unwrap()
    ));

    let loaded = load_temporal_index_with_cipher(&path, Some(&cipher)).unwrap();
    assert_eq!(loaded.node_versions.len(), 1);
    assert_eq!(loaded.node_versions[0].vector_snapshot_id, Some(42));

    // Fails closed with no cipher; legacy plaintext still loads with one.
    assert!(load_temporal_index_with_cipher(&path, None).is_err());
    save_temporal_index(&data, &path).unwrap();
    assert_eq!(
        load_temporal_index_with_cipher(&path, Some(&cipher))
            .unwrap()
            .node_versions
            .len(),
        1
    );
}

#[test]
fn test_temporal_index_roundtrip_with_provenance() {
    use crate::core::GLOBAL_INTERNER;
    let dir = tempdir().unwrap();
    let path = dir.path().join("temporal_provenance.idx");

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let mut data = new_temporal_index_data();
    data.node_versions.push(NodeVersionEntry {
        version_id: 100,
        node_id: 1,
        label_idx: label.as_u32(),
        valid_from: 1000,
        valid_from_logical: 0,
        valid_to: None,
        valid_to_logical: None,
        tx_time: 1000,
        tx_time_logical: 0,
        version_type: PersistedVersionType::Anchor,
        properties: PersistedPropertyMap { entries: vec![] },
        vector_snapshot_id: None,
        provenance: Some(PersistedProvenance {
            source: Some("hr-system".to_string()),
            confidence: Some(0.95),
            note: None,
            correlation_id: Some("batch-42".to_string()),
            principal: Some("ingest-writer".to_string()),
        }),
        tx_end: None,
        tx_end_logical: None,
        prev_version: None,
        next_version: None,
    });

    save_temporal_index(&data, &path).unwrap();
    let loaded = load_temporal_index(&path).unwrap();

    let provenance = loaded.node_versions[0].provenance.as_ref().unwrap();
    assert_eq!(provenance.source.as_deref(), Some("hr-system"));
    assert_eq!(provenance.confidence, Some(0.95));
    assert_eq!(provenance.note, None);
    assert_eq!(provenance.correlation_id.as_deref(), Some("batch-42"));
    assert_eq!(provenance.principal.as_deref(), Some("ingest-writer"));

    // And the version without provenance round-trips as None, not a
    // fabricated default.
    let version = restore_node_version(&loaded.node_versions[0]).unwrap();
    assert!(version.provenance.is_some());
    assert_eq!(version.provenance.unwrap().source(), Some("hr-system"));
}

#[test]
fn test_load_v1_temporal_index_file_defaults_provenance_none() {
    use crate::core::GLOBAL_INTERNER;
    use crate::storage::index_persistence::formats::legacy_v1::{
        EdgeVersionEntryV1, NodeVersionEntryV1, TemporalIndexDataV1,
    };

    let dir = tempdir().unwrap();
    let path = dir.path().join("legacy_temporal.idx");

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let legacy = TemporalIndexDataV1 {
        magic: TEMPORAL_MAGIC,
        version: 1,
        node_versions: vec![NodeVersionEntryV1 {
            version_id: 100,
            node_id: 1,
            label_idx: label.as_u32(),
            valid_from: 1000,
            valid_from_logical: 0,
            valid_to: None,
            valid_to_logical: None,
            tx_time: 1000,
            tx_time_logical: 0,
            version_type: PersistedVersionType::Anchor,
            properties: PersistedPropertyMap { entries: vec![] },
            vector_snapshot_id: Some(7),
        }],
        node_anchors: vec![],
        edge_versions: vec![EdgeVersionEntryV1 {
            version_id: 101,
            edge_id: 10,
            source_id: 1,
            target_id: 2,
            label_idx: label.as_u32(),
            valid_from: 1000,
            valid_from_logical: 0,
            valid_to: None,
            valid_to_logical: None,
            tx_time: 1000,
            tx_time_logical: 0,
            version_type: PersistedVersionType::Anchor,
            properties: PersistedPropertyMap { entries: vec![] },
        }],
        edge_anchors: vec![],
    };

    // Write bytes exactly as a pre-#3224 binary would have: no `provenance`
    // field exists in this shape at all, so `super::common::save_encoded_with_crc`
    // (which just bitcode-encodes whatever type it's given) reproduces that
    // on-disk layout precisely.
    crate::storage::index_persistence::common::save_encoded_with_crc(&legacy, &path).unwrap();

    let loaded = load_temporal_index(&path).unwrap();

    assert_eq!(loaded.node_versions.len(), 1);
    assert_eq!(loaded.node_versions[0].vector_snapshot_id, Some(7));
    assert!(loaded.node_versions[0].provenance.is_none());

    let version = restore_node_version(&loaded.node_versions[0]).unwrap();
    assert!(version.provenance.is_none());

    // The v1 EDGE entry upgrades the same way: provenance and the
    // Issue #3387 fidelity fields default to None.
    assert_eq!(loaded.edge_versions.len(), 1);
    let edge_entry = &loaded.edge_versions[0];
    assert!(edge_entry.provenance.is_none());
    assert_eq!(edge_entry.tx_end, None);
    assert_eq!(edge_entry.prev_version, None);
    let edge = restore_edge_version(edge_entry).unwrap();
    assert!(edge.temporal.transaction_time().is_current());
    assert!(edge.prev_version.is_none());
}

#[test]
fn test_load_v2_temporal_index_file_defaults_principal_none() {
    use crate::core::GLOBAL_INTERNER;
    use crate::storage::index_persistence::formats::legacy_v2::{
        NodeVersionEntryV2, PersistedProvenanceV2, TemporalIndexDataV2,
    };

    let dir = tempdir().unwrap();
    let path = dir.path().join("legacy_v2_temporal.idx");

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let legacy = TemporalIndexDataV2 {
        magic: TEMPORAL_MAGIC,
        version: 2,
        node_versions: vec![NodeVersionEntryV2 {
            version_id: 100,
            node_id: 1,
            label_idx: label.as_u32(),
            valid_from: 1000,
            valid_from_logical: 0,
            valid_to: None,
            valid_to_logical: None,
            tx_time: 1000,
            tx_time_logical: 0,
            version_type: PersistedVersionType::Anchor,
            properties: PersistedPropertyMap { entries: vec![] },
            vector_snapshot_id: Some(7),
            provenance: Some(PersistedProvenanceV2 {
                source: Some("hr-system".to_string()),
                confidence: Some(0.5),
                note: None,
                correlation_id: None,
            }),
        }],
        node_anchors: vec![],
        edge_versions: vec![],
        edge_anchors: vec![],
    };

    // Write bytes exactly as an Issue-#3224-era binary (pre-#3350) would
    // have: provenance exists but has no `principal` field.
    crate::storage::index_persistence::common::save_encoded_with_crc(&legacy, &path).unwrap();

    let loaded = load_temporal_index(&path).unwrap();

    assert_eq!(loaded.node_versions.len(), 1);
    let provenance = loaded.node_versions[0].provenance.as_ref().unwrap();
    assert_eq!(provenance.source.as_deref(), Some("hr-system"));
    assert_eq!(provenance.confidence, Some(0.5));
    assert!(provenance.principal.is_none());

    let version = restore_node_version(&loaded.node_versions[0]).unwrap();
    let restored = version.provenance.unwrap();
    assert_eq!(restored.source(), Some("hr-system"));
    assert_eq!(restored.principal(), None);
}

#[test]
fn test_convert_node_version_anchor() {
    // RED: This test will fail because convert_node_version doesn't exist yet
    use crate::core::GLOBAL_INTERNER;

    let props = PropertyMapBuilder::new()
        .insert("name", "Alice")
        .insert("age", 30i64)
        .build();

    let label = GLOBAL_INTERNER.intern("Person").unwrap();

    let temporal_636 = BiTemporalInterval::new(
        TimeRange::new(1000.into(), 2000.into()).unwrap(),
        TimeRange::new(1000.into(), crate::core::temporal::TIMESTAMP_MAX).unwrap(),
    );
    let version = NodeVersion {
        id: VersionId::new(1).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        commit_timestamp: temporal_636.transaction_time().start(),
        temporal: temporal_636,
        label,
        data: VersionData::Anchor {
            properties: props,
            vector_snapshot_id: Some(42),
        },
        next_version: None,
        prev_version: None,
        provenance: None,
    };

    let entry = convert_node_version(&version).unwrap();

    assert_eq!(entry.node_id, 1);
    assert_eq!(entry.valid_from, 1000);
    assert_eq!(entry.valid_to, Some(2000));
    assert_eq!(entry.tx_time, 1000);
    assert!(matches!(entry.version_type, PersistedVersionType::Anchor));
    assert_eq!(entry.vector_snapshot_id, Some(42));
    assert_eq!(entry.properties.entries.len(), 2);
}

#[test]
fn test_convert_node_version_delta() {
    // RED: This test will fail because convert_node_version doesn't exist yet
    use crate::core::GLOBAL_INTERNER;
    use crate::core::version::PropertyDelta;

    let mut delta = PropertyDelta::new();
    delta.changed.insert(
        GLOBAL_INTERNER.intern("age").unwrap(),
        crate::core::property::PropertyValue::Int(31),
    );

    let label = GLOBAL_INTERNER.intern("Person").unwrap();

    let temporal_677 = BiTemporalInterval::new(
        TimeRange::new(2000.into(), 3000.into()).unwrap(),
        TimeRange::new(2000.into(), crate::core::temporal::TIMESTAMP_MAX).unwrap(),
    );
    let version = NodeVersion {
        id: VersionId::new(2).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        commit_timestamp: temporal_677.transaction_time().start(),
        temporal: temporal_677,
        label,
        data: VersionData::Delta { delta },
        next_version: None,
        prev_version: Some(VersionId::new(1).unwrap()),
        provenance: None,
    };

    let entry = convert_node_version(&version).unwrap();

    assert_eq!(entry.node_id, 1);
    assert_eq!(entry.valid_from, 2000);
    assert_eq!(entry.valid_to, Some(3000));
    assert_eq!(entry.tx_time, 2000);
    assert_eq!(entry.vector_snapshot_id, None); // Deltas don't have snapshots
    // Delta should have changed properties
    assert!(!entry.properties.entries.is_empty());
}

#[test]
fn test_convert_edge_version_anchor() {
    // RED: This test will fail because convert_edge_version doesn't exist yet
    use crate::core::GLOBAL_INTERNER;
    use crate::core::id::EdgeId;
    use crate::core::version::EdgeVersion;

    let props = PropertyMapBuilder::new()
        .insert("weight", 1.5f64)
        .insert("label", "KNOWS")
        .build();

    let label = GLOBAL_INTERNER.intern("KNOWS").unwrap();

    let temporal_715 = BiTemporalInterval::new(
        TimeRange::new(1000.into(), 2000.into()).unwrap(),
        TimeRange::new(1000.into(), crate::core::temporal::TIMESTAMP_MAX).unwrap(),
    );
    let version = EdgeVersion {
        id: VersionId::new(100).unwrap(),
        edge_id: EdgeId::new(10).unwrap(),
        commit_timestamp: temporal_715.transaction_time().start(),
        temporal: temporal_715,
        label,
        source: NodeId::new(1).unwrap(),
        target: NodeId::new(2).unwrap(),
        data: VersionData::Anchor {
            properties: props,
            vector_snapshot_id: None,
        },
        next_version: None,
        prev_version: None,
        provenance: None,
    };

    let entry = convert_edge_version(&version).unwrap();

    assert_eq!(entry.edge_id, 10);
    assert_eq!(entry.source_id, 1);
    assert_eq!(entry.target_id, 2);
    assert_eq!(entry.valid_from, 1000);
    assert_eq!(entry.valid_to, Some(2000));
    assert_eq!(entry.tx_time, 1000);
    assert!(matches!(entry.version_type, PersistedVersionType::Anchor));
    assert_eq!(entry.properties.entries.len(), 2);
}

#[test]
fn test_restore_node_version_anchor() {
    // RED: This test will fail because restore_node_version doesn't exist yet
    use crate::core::GLOBAL_INTERNER;

    // Create a persisted node version entry
    let age_key = GLOBAL_INTERNER.intern("age").unwrap();
    let name_key = GLOBAL_INTERNER.intern("name").unwrap();

    let mut properties = PersistedPropertyMap { entries: vec![] };
    properties.entries.push((
        name_key.as_u32(),
        PersistedPropertyValue::String(GLOBAL_INTERNER.intern("Alice").unwrap().as_u32()),
    ));
    properties
        .entries
        .push((age_key.as_u32(), PersistedPropertyValue::Int(30)));

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let entry = NodeVersionEntry {
        version_id: 100,
        node_id: 1,
        label_idx: label.as_u32(),
        valid_from: 1000,
        valid_from_logical: 0,
        valid_to: Some(2000),
        valid_to_logical: Some(0),
        tx_time: 1000,
        tx_time_logical: 0,
        version_type: PersistedVersionType::Anchor,
        properties,
        vector_snapshot_id: Some(42),
        provenance: None,
        tx_end: None,
        tx_end_logical: None,
        prev_version: None,
        next_version: None,
    };

    let version = restore_node_version(&entry).unwrap();

    assert_eq!(version.id.as_u64(), 100);
    assert_eq!(version.node_id.as_u64(), 1);
    assert_eq!(version.temporal.valid_time().start().wallclock(), 1000);
    assert_eq!(version.temporal.valid_time().end().wallclock(), 2000);
    assert_eq!(
        version.temporal.transaction_time().start().wallclock(),
        1000
    );
    assert!(version.data.is_anchor());
    assert_eq!(version.data.get_vector_snapshot_id(), Some(42));

    // Check properties were restored
    if let VersionData::Anchor { properties, .. } = &version.data {
        assert_eq!(properties.len(), 2);
        assert_eq!(
            properties.get("name").unwrap(),
            &crate::core::property::PropertyValue::String(Arc::from("Alice"))
        );
    } else {
        panic!("Expected anchor version");
    }
}

#[test]
fn test_restore_node_version_delta() {
    // RED: This test will fail because restore_node_version doesn't exist yet
    use crate::core::GLOBAL_INTERNER;

    let age_key = GLOBAL_INTERNER.intern("age").unwrap();
    let mut properties = PersistedPropertyMap { entries: vec![] };
    properties
        .entries
        .push((age_key.as_u32(), PersistedPropertyValue::Int(31)));

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let entry = NodeVersionEntry {
        version_id: 101,
        node_id: 1,
        label_idx: label.as_u32(),
        valid_from: 2000,
        valid_from_logical: 0,
        valid_to: Some(3000),
        valid_to_logical: Some(0),
        tx_time: 2000,
        tx_time_logical: 0,
        version_type: PersistedVersionType::Delta {
            base_anchor_tx: 1000,
            base_anchor_tx_logical: 0,
            removed_keys: vec![],
        },
        properties,
        vector_snapshot_id: None,
        provenance: None,
        tx_end: None,
        tx_end_logical: None,
        prev_version: None,
        next_version: None,
    };

    let version = restore_node_version(&entry).unwrap();

    assert_eq!(version.node_id.as_u64(), 1);
    assert!(version.data.is_delta());
    assert_eq!(version.data.get_vector_snapshot_id(), None);

    // Check delta was restored
    if let VersionData::Delta { delta } = &version.data {
        assert_eq!(delta.changed.len(), 1);
        assert!(delta.removed.is_empty());
    } else {
        panic!("Expected delta version");
    }
}

#[test]
fn test_restore_edge_version_anchor() {
    // RED: This test will fail because restore_edge_version doesn't exist yet
    use crate::core::GLOBAL_INTERNER;

    let weight_key = GLOBAL_INTERNER.intern("weight").unwrap();
    let mut properties = PersistedPropertyMap { entries: vec![] };
    properties
        .entries
        .push((weight_key.as_u32(), PersistedPropertyValue::Float(1.5)));

    let label = GLOBAL_INTERNER.intern("KNOWS").unwrap();
    let entry = EdgeVersionEntry {
        version_id: 200,
        edge_id: 10,
        source_id: 1,
        target_id: 2,
        label_idx: label.as_u32(),
        valid_from: 1000,
        valid_from_logical: 0,
        valid_to: Some(2000),
        valid_to_logical: Some(0),
        tx_time: 1000,
        tx_time_logical: 0,
        version_type: PersistedVersionType::Anchor,
        properties,
        provenance: None,
        tx_end: None,
        tx_end_logical: None,
        prev_version: None,
        next_version: None,
    };

    let version = restore_edge_version(&entry).unwrap();

    assert_eq!(version.id.as_u64(), 200);
    assert_eq!(version.edge_id.as_u64(), 10);
    assert_eq!(version.source.as_u64(), 1);
    assert_eq!(version.target.as_u64(), 2);
    assert_eq!(version.temporal.valid_time().start().wallclock(), 1000);
    assert_eq!(version.temporal.valid_time().end().wallclock(), 2000);
    assert!(version.data.is_anchor());

    // Check properties were restored
    if let VersionData::Anchor { properties, .. } = &version.data {
        assert_eq!(properties.len(), 1);
    } else {
        panic!("Expected anchor version");
    }
}

#[test]
fn test_restore_versions_into_historical_storage() {
    // RED: This test will fail because restore_into_historical_storage doesn't exist yet
    use crate::core::GLOBAL_INTERNER;
    use crate::storage::historical::HistoricalStorage;

    let person_label = GLOBAL_INTERNER.intern("Person").unwrap();
    GLOBAL_INTERNER.intern("name").unwrap();
    GLOBAL_INTERNER.intern("age").unwrap();

    // Create a persisted node version entry
    let age_key = GLOBAL_INTERNER.intern("age").unwrap();
    let name_key = GLOBAL_INTERNER.intern("name").unwrap();

    let mut properties = PersistedPropertyMap { entries: vec![] };
    properties.entries.push((
        name_key.as_u32(),
        PersistedPropertyValue::String(GLOBAL_INTERNER.intern("Alice").unwrap().as_u32()),
    ));
    properties
        .entries
        .push((age_key.as_u32(), PersistedPropertyValue::Int(30)));

    let entry = NodeVersionEntry {
        version_id: 100,
        node_id: 1,
        label_idx: person_label.as_u32(),
        valid_from: 1000,
        valid_from_logical: 0,
        valid_to: Some(2000),
        valid_to_logical: Some(0),
        tx_time: 1000,
        tx_time_logical: 0,
        version_type: PersistedVersionType::Anchor,
        properties,
        vector_snapshot_id: Some(42),
        provenance: None,
        tx_end: None,
        tx_end_logical: None,
        prev_version: None,
        next_version: None,
    };

    // Create temporal data (labels are now stored in entries)
    let mut temporal_data = new_temporal_index_data();
    temporal_data.node_versions.push(entry);

    // Restore into HistoricalStorage
    let mut historical = HistoricalStorage::new();
    restore_into_historical_storage(&temporal_data, &mut historical).unwrap();

    // Verify the version was restored
    let versions = historical.get_node_versions();
    assert_eq!(versions.len(), 1, "Should have 1 node version");

    let version = versions.values().next().unwrap();
    assert_eq!(version.node_id.as_u64(), 1);
    assert_eq!(version.temporal.valid_time().start().wallclock(), 1000);
    assert_eq!(version.temporal.valid_time().end().wallclock(), 2000);
    assert!(version.data.is_anchor());
}

// ========================================================================
// Vector Delta Persistence Tests (Issue #215, Code Review C1/C2)
// ========================================================================

#[test]
fn test_persist_delta_with_full_vector_delta() {
    // Test that VectorDelta::Full can be persisted successfully
    use crate::core::GLOBAL_INTERNER;
    use crate::core::version::{PropertyDelta, VectorDelta};

    let embedding = vec![0.1f32, 0.2, 0.3, 0.4];
    let embedding_key = GLOBAL_INTERNER.intern("embedding").unwrap();

    let mut delta = PropertyDelta::new();
    delta.vector_deltas.insert(
        embedding_key,
        VectorDelta::Full(Arc::from(embedding.as_slice())),
    );

    let label = GLOBAL_INTERNER.intern("Document").unwrap();
    let temporal_973 = BiTemporalInterval::new(
        TimeRange::new(2000.into(), 3000.into()).unwrap(),
        TimeRange::new(2000.into(), crate::core::temporal::TIMESTAMP_MAX).unwrap(),
    );
    let version = NodeVersion {
        id: VersionId::new(2).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        commit_timestamp: temporal_973.transaction_time().start(),
        temporal: temporal_973,
        label,
        data: VersionData::Delta { delta },
        next_version: None,
        prev_version: Some(VersionId::new(1).unwrap()),
        provenance: None,
    };

    // Should succeed - Full deltas can be persisted
    let entry = convert_node_version(&version).unwrap();
    assert_eq!(entry.version_id, 2);
    // Vector should be in properties as a full vector
    assert!(!entry.properties.entries.is_empty());
}

#[test]
fn test_persist_delta_with_sparse_vector_delta_fails() {
    // Test that VectorDelta::Sparse causes persistence to fail (prevents data loss)
    use crate::core::GLOBAL_INTERNER;
    use crate::core::version::{PropertyDelta, VectorDelta};

    let embedding_key = GLOBAL_INTERNER.intern("embedding").unwrap();

    let mut delta = PropertyDelta::new();
    delta.vector_deltas.insert(
        embedding_key,
        VectorDelta::Sparse {
            dimension: 384,
            changes: Arc::new(vec![(0, 0.5f32), (100, 0.6f32)]),
        },
    );

    let label = GLOBAL_INTERNER.intern("Document").unwrap();
    let temporal_1011 = BiTemporalInterval::new(
        TimeRange::new(2000.into(), 3000.into()).unwrap(),
        TimeRange::new(2000.into(), crate::core::temporal::TIMESTAMP_MAX).unwrap(),
    );
    let version = NodeVersion {
        id: VersionId::new(2).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        commit_timestamp: temporal_1011.transaction_time().start(),
        temporal: temporal_1011,
        label,
        data: VersionData::Delta { delta },
        next_version: None,
        prev_version: Some(VersionId::new(1).unwrap()),
        provenance: None,
    };

    // Should FAIL - Sparse deltas cannot be persisted without materialization
    let result = convert_node_version(&version);
    assert!(result.is_err(), "Should fail to persist Sparse delta");
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("VectorDelta::Sparse"),
        "Error should mention Sparse delta: {err_msg}"
    );
    assert!(
        err_msg.contains("materialize_vector_deltas"),
        "Error should mention materialization: {err_msg}"
    );
}

#[test]
fn test_materialize_vector_deltas() {
    // Test that PropertyDelta::materialize_vector_deltas() correctly converts Sparse to Full
    use crate::core::GLOBAL_INTERNER;
    use crate::core::version::{PropertyDelta, VectorDelta};

    let embedding_key = GLOBAL_INTERNER.intern("embedding").unwrap();

    // Create base properties with a vector
    let base_embedding = vec![0.1f32; 384];
    let base_props = PropertyMapBuilder::new()
        .insert("embedding", PropertyValue::vector(&base_embedding))
        .build();

    // Create a delta with a sparse change
    let mut delta = PropertyDelta::new();
    delta.vector_deltas.insert(
        embedding_key,
        VectorDelta::Sparse {
            dimension: 384,
            changes: Arc::new(vec![(0, 0.5f32), (100, 0.6f32)]),
        },
    );

    // Materialize the delta
    delta.materialize_vector_deltas(&base_props).unwrap();

    // After materialization:
    // 1. vector_deltas should be empty
    // 2. changed should contain the full vector
    assert_eq!(
        delta.vector_deltas.len(),
        0,
        "vector_deltas should be empty after materialization"
    );
    assert_eq!(
        delta.changed.len(),
        1,
        "changed should contain the materialized vector"
    );

    let materialized = delta.changed.get(&embedding_key).unwrap();
    let materialized_vec = materialized.as_vector().unwrap();
    assert_eq!(materialized_vec.len(), 384);
    assert_eq!(
        materialized_vec[0], 0.5f32,
        "First element should be updated"
    );
    assert_eq!(
        materialized_vec[100], 0.6f32,
        "Element 100 should be updated"
    );
    assert_eq!(
        materialized_vec[50], 0.1f32,
        "Unchanged element should remain"
    );
}

#[test]
fn test_materialize_vector_deltas_missing_base() {
    // Test that materialization fails gracefully when base property is missing
    use crate::core::GLOBAL_INTERNER;
    use crate::core::version::{PropertyDelta, VectorDelta};

    let embedding_key = GLOBAL_INTERNER.intern("embedding").unwrap();
    let base_props = PropertyMapBuilder::new().build(); // Empty base

    let mut delta = PropertyDelta::new();
    delta.vector_deltas.insert(
        embedding_key,
        VectorDelta::Sparse {
            dimension: 384,
            changes: Arc::new(vec![(0, 0.5f32)]),
        },
    );

    // Should fail - base property not found
    let result = delta.materialize_vector_deltas(&base_props);
    assert!(result.is_err(), "Should fail when base property missing");
}

#[test]
fn test_persist_materialized_delta_succeeds() {
    // Round-trip test: create sparse delta, materialize it, then persist
    use crate::core::GLOBAL_INTERNER;
    use crate::core::version::{PropertyDelta, VectorDelta};

    let embedding_key = GLOBAL_INTERNER.intern("embedding").unwrap();

    // Create base properties
    let base_embedding = vec![0.1f32; 384];
    let base_props = PropertyMapBuilder::new()
        .insert("embedding", PropertyValue::vector(&base_embedding))
        .build();

    // Create delta with sparse change
    let mut delta = PropertyDelta::new();
    delta.vector_deltas.insert(
        embedding_key,
        VectorDelta::Sparse {
            dimension: 384,
            changes: Arc::new(vec![(0, 0.5f32), (100, 0.6f32)]),
        },
    );

    // Materialize BEFORE persistence
    delta.materialize_vector_deltas(&base_props).unwrap();

    // Create version with materialized delta
    let label = GLOBAL_INTERNER.intern("Document").unwrap();
    let temporal_1150 = BiTemporalInterval::new(
        TimeRange::new(2000.into(), 3000.into()).unwrap(),
        TimeRange::new(2000.into(), crate::core::temporal::TIMESTAMP_MAX).unwrap(),
    );
    let version = NodeVersion {
        id: VersionId::new(2).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        commit_timestamp: temporal_1150.transaction_time().start(),
        temporal: temporal_1150,
        label,
        data: VersionData::Delta { delta },
        next_version: None,
        prev_version: Some(VersionId::new(1).unwrap()),
        provenance: None,
    };

    // Should succeed - delta is now materialized
    let entry = convert_node_version(&version).unwrap();
    assert_eq!(entry.version_id, 2);
    assert!(
        !entry.properties.entries.is_empty(),
        "Should have materialized vector property"
    );
}

#[test]
fn test_persist_delta_preserves_logical_timestamp() {
    // Test that Delta version persistence preserves logical timestamps
    // even though they are currently unused in restoration (for future proofing)
    use crate::core::GLOBAL_INTERNER;
    use crate::core::hlc::HybridTimestamp;
    use crate::core::version::PropertyDelta;

    let wallclock = 2_000_000_000;
    let logical = 99;

    let start_time = HybridTimestamp::new(wallclock, logical).unwrap();
    let temporal = BiTemporalInterval::current(start_time);

    let label = GLOBAL_INTERNER.intern("Person").unwrap();

    let mut delta = PropertyDelta::new();
    delta.changed.insert(
        GLOBAL_INTERNER.intern("age").unwrap(),
        crate::core::property::PropertyValue::Int(31),
    );

    let version = NodeVersion {
        id: VersionId::new(2).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        commit_timestamp: temporal.transaction_time().start(),
        temporal,
        label,
        data: VersionData::Delta { delta },
        next_version: None,
        prev_version: Some(VersionId::new(1).unwrap()),
        provenance: None,
    };

    // Convert to persisted entry
    let entry = convert_node_version(&version).unwrap();

    // Verify logical timestamp fields in entry
    assert_eq!(entry.tx_time, wallclock);
    assert_eq!(entry.tx_time_logical, logical);

    // Verify delta-specific fields
    if let PersistedVersionType::Delta {
        base_anchor_tx,
        base_anchor_tx_logical,
        ..
    } = entry.version_type
    {
        assert_eq!(base_anchor_tx, wallclock);
        assert_eq!(base_anchor_tx_logical, logical);
    } else {
        panic!("Expected Delta version type");
    }

    // Restore and verify (logical timestamp should be preserved in temporal)
    let restored = restore_node_version(&entry).unwrap();
    assert_eq!(
        restored.temporal.transaction_time().start().logical(),
        logical
    );
}

#[test]
fn test_hlc_logical_component_persistence_loss() {
    // Regression test for HLC logical counter loss during index persistence
    use crate::core::GLOBAL_INTERNER;
    use crate::core::hlc::HybridTimestamp;

    let wallclock = 1_000_000_000;
    let logical: u32 = 42; // Non-zero logical counter

    // Create a HybridTimestamp with non-zero logical counter
    let ts_start = HybridTimestamp::new(wallclock, logical).unwrap();
    let ts_end = HybridTimestamp::new(wallclock + 1000, 0).unwrap();

    let time_range = TimeRange::new(ts_start, ts_end).unwrap();
    let tx_range = TimeRange::new(ts_start, TIMESTAMP_MAX).unwrap();
    let temporal = BiTemporalInterval::new(time_range, tx_range);

    let props = PropertyMapBuilder::new().build();
    let label = GLOBAL_INTERNER.intern("Test").unwrap();

    let version = NodeVersion {
        id: VersionId::new(1).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        commit_timestamp: temporal.transaction_time().start(),
        temporal,
        label,
        data: VersionData::Anchor {
            properties: props,
            vector_snapshot_id: None,
        },
        next_version: None,
        prev_version: None,
        provenance: None,
    };

    // Persist
    let entry = convert_node_version(&version).unwrap();

    // Restore
    let restored = restore_node_version(&entry).unwrap();

    // Check if logical counter was preserved
    let restored_start = restored.temporal.valid_time().start();
    assert_eq!(
        restored_start.wallclock(),
        wallclock,
        "Wallclock should be preserved"
    );
    assert_eq!(
        restored_start.logical(),
        logical,
        "Logical counter should be preserved"
    );
}

/// Issue #3387: tx-time closures and version chain links must round-trip
/// through convert -> save -> load -> restore for node versions.
#[test]
fn test_node_tx_closure_and_chain_links_round_trip() {
    use crate::core::GLOBAL_INTERNER;
    use crate::core::hlc::HybridTimestamp;

    let dir = tempdir().unwrap();
    let path = dir.path().join("fidelity_node.idx");

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let tx_start = HybridTimestamp::new(1000, 3).unwrap();
    let tx_end = HybridTimestamp::new(2000, 7).unwrap();
    let temporal = BiTemporalInterval::new(
        TimeRange::new(500.into(), TIMESTAMP_MAX).unwrap(),
        TimeRange::new(tx_start, tx_end).unwrap(),
    );
    let version = NodeVersion {
        id: VersionId::new(10).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        commit_timestamp: tx_start,
        temporal,
        label,
        data: VersionData::Anchor {
            properties: PropertyMapBuilder::new().insert("name", "Alice").build(),
            vector_snapshot_id: None,
        },
        next_version: Some(VersionId::new(11).unwrap()),
        prev_version: Some(VersionId::new(9).unwrap()),
        provenance: None,
    };

    let entry = convert_node_version(&version).unwrap();
    assert_eq!(entry.tx_end, Some(2000));
    assert_eq!(entry.tx_end_logical, Some(7));
    assert_eq!(entry.prev_version, Some(9));
    assert_eq!(entry.next_version, Some(11));

    let mut data = new_temporal_index_data();
    data.node_versions.push(entry);
    save_temporal_index(&data, &path).unwrap();
    let loaded = load_temporal_index(&path).unwrap();

    let restored = restore_node_version(&loaded.node_versions[0]).unwrap();
    let restored_tx = restored.temporal.transaction_time();
    assert!(!restored_tx.is_current(), "tx-time closure must round-trip");
    assert_eq!(restored_tx.start(), tx_start);
    assert_eq!(restored_tx.end(), tx_end, "closed tx end (incl. logical)");
    assert_eq!(restored.prev_version, Some(VersionId::new(9).unwrap()));
    assert_eq!(restored.next_version, Some(VersionId::new(11).unwrap()));
}

/// Issue #3387: same round-trip contract for edge versions.
#[test]
fn test_edge_tx_closure_and_chain_links_round_trip() {
    use crate::core::GLOBAL_INTERNER;
    use crate::core::hlc::HybridTimestamp;

    let label = GLOBAL_INTERNER.intern("KNOWS").unwrap();
    let tx_start = HybridTimestamp::new(1000, 0).unwrap();
    let tx_end = HybridTimestamp::new(1500, 2).unwrap();
    let temporal = BiTemporalInterval::new(
        TimeRange::new(500.into(), TIMESTAMP_MAX).unwrap(),
        TimeRange::new(tx_start, tx_end).unwrap(),
    );
    let version = EdgeVersion {
        id: VersionId::new(20).unwrap(),
        edge_id: EdgeId::new(5).unwrap(),
        source: NodeId::new(1).unwrap(),
        target: NodeId::new(2).unwrap(),
        commit_timestamp: tx_start,
        temporal,
        label,
        data: VersionData::Anchor {
            properties: PropertyMapBuilder::new().insert("weight", 1i64).build(),
            vector_snapshot_id: None,
        },
        next_version: Some(VersionId::new(21).unwrap()),
        prev_version: None,
        provenance: None,
    };

    let entry = convert_edge_version(&version).unwrap();
    assert_eq!(entry.tx_end, Some(1500));
    assert_eq!(entry.tx_end_logical, Some(2));
    assert_eq!(entry.prev_version, None);
    assert_eq!(entry.next_version, Some(21));

    let restored = restore_edge_version(&entry).unwrap();
    let restored_tx = restored.temporal.transaction_time();
    assert!(!restored_tx.is_current(), "tx-time closure must round-trip");
    assert_eq!(restored_tx.end(), tx_end);
    assert_eq!(restored.prev_version, None);
    assert_eq!(restored.next_version, Some(VersionId::new(21).unwrap()));
}

/// Issue #3387: an open (current) tx interval persists as None and
/// restores open -- the closure fields never fabricate an end.
#[test]
fn test_open_tx_interval_round_trips_open() {
    use crate::core::GLOBAL_INTERNER;

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let temporal = BiTemporalInterval::new(
        TimeRange::new(500.into(), TIMESTAMP_MAX).unwrap(),
        TimeRange::new(1000.into(), TIMESTAMP_MAX).unwrap(),
    );
    let version = NodeVersion {
        id: VersionId::new(10).unwrap(),
        node_id: NodeId::new(1).unwrap(),
        commit_timestamp: temporal.transaction_time().start(),
        temporal,
        label,
        data: VersionData::Anchor {
            properties: PropertyMapBuilder::new().build(),
            vector_snapshot_id: None,
        },
        next_version: None,
        prev_version: None,
        provenance: None,
    };

    let entry = convert_node_version(&version).unwrap();
    assert_eq!(entry.tx_end, None);
    assert_eq!(entry.tx_end_logical, None);

    let restored = restore_node_version(&entry).unwrap();
    assert!(restored.temporal.transaction_time().is_current());
    assert_eq!(restored.prev_version, None);
    assert_eq!(restored.next_version, None);
}

/// Issue #3387: a `version == 2` file (pre-fidelity layout, written by a
/// pre-#3387 binary) still loads, upgrading in memory with the new
/// fields `None` and provenance preserved.
#[test]
fn test_load_v2_temporal_index_file_defaults_fidelity_fields_none() {
    use crate::core::GLOBAL_INTERNER;
    use crate::storage::index_persistence::formats::legacy_v2::{
        EdgeVersionEntryV2, NodeVersionEntryV2, PersistedProvenanceV2, TemporalIndexDataV2,
    };

    let dir = tempdir().unwrap();
    let path = dir.path().join("legacy_v2_temporal.idx");

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let legacy = TemporalIndexDataV2 {
        magic: TEMPORAL_MAGIC,
        version: 2,
        node_versions: vec![NodeVersionEntryV2 {
            version_id: 100,
            node_id: 1,
            label_idx: label.as_u32(),
            valid_from: 1000,
            valid_from_logical: 0,
            valid_to: None,
            valid_to_logical: None,
            tx_time: 1000,
            tx_time_logical: 0,
            version_type: PersistedVersionType::Anchor,
            properties: PersistedPropertyMap { entries: vec![] },
            vector_snapshot_id: Some(7),
            provenance: Some(PersistedProvenanceV2 {
                source: Some("hr-system".to_string()),
                confidence: Some(0.95),
                note: None,
                correlation_id: None,
            }),
        }],
        node_anchors: vec![],
        edge_versions: vec![EdgeVersionEntryV2 {
            version_id: 101,
            edge_id: 10,
            source_id: 1,
            target_id: 2,
            label_idx: label.as_u32(),
            valid_from: 1000,
            valid_from_logical: 0,
            valid_to: Some(2000),
            valid_to_logical: Some(0),
            tx_time: 1000,
            tx_time_logical: 0,
            version_type: PersistedVersionType::Anchor,
            properties: PersistedPropertyMap { entries: vec![] },
            provenance: Some(PersistedProvenanceV2 {
                source: Some("edge-system".to_string()),
                confidence: None,
                note: None,
                correlation_id: None,
            }),
        }],
        edge_anchors: vec![],
    };

    // Write bytes exactly as a pre-#3387 binary would have: no tx-end /
    // chain-link fields exist in this shape at all.
    crate::storage::index_persistence::common::save_encoded_with_crc(&legacy, &path).unwrap();

    let loaded = load_temporal_index(&path).unwrap();

    assert_eq!(loaded.node_versions.len(), 1);
    let entry = &loaded.node_versions[0];
    assert_eq!(entry.vector_snapshot_id, Some(7));
    assert!(
        entry.provenance.is_some(),
        "v2 provenance must be preserved"
    );
    assert_eq!(entry.tx_end, None);
    assert_eq!(entry.tx_end_logical, None);
    assert_eq!(entry.prev_version, None);
    assert_eq!(entry.next_version, None);

    // Restored version: open tx interval, no links (the historical
    // storage rebuild heuristic then reconstructs chains as before).
    let version = restore_node_version(entry).unwrap();
    assert!(version.temporal.transaction_time().is_current());
    assert!(version.prev_version.is_none());
    assert!(version.next_version.is_none());

    // The v2 EDGE entry upgrades identically: provenance preserved,
    // fidelity fields None, closed valid interval kept.
    assert_eq!(loaded.edge_versions.len(), 1);
    let edge_entry = &loaded.edge_versions[0];
    assert!(edge_entry.provenance.is_some());
    assert_eq!(edge_entry.valid_to, Some(2000));
    assert_eq!(edge_entry.tx_end, None);
    assert_eq!(edge_entry.next_version, None);
    let edge = restore_edge_version(edge_entry).unwrap();
    assert!(edge.temporal.transaction_time().is_current());
    assert_eq!(edge.temporal.valid_time().end().wallclock(), 2000);
}

/// Issue #3387 x #3350 reconciliation: a `version == 3` file (the #3350
/// principal-era layout, written by a pre-#3387 binary) still loads,
/// upgrading in memory with the principal preserved and the fidelity
/// fields `None`.
#[test]
fn test_load_v3_temporal_index_file_defaults_fidelity_fields_none() {
    use crate::core::GLOBAL_INTERNER;
    use crate::storage::index_persistence::formats::legacy_v3::{
        EdgeVersionEntryV3, NodeVersionEntryV3, TemporalIndexDataV3,
    };

    let dir = tempdir().unwrap();
    let path = dir.path().join("legacy_v3_temporal.idx");

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let legacy = TemporalIndexDataV3 {
        magic: TEMPORAL_MAGIC,
        version: 3,
        node_versions: vec![NodeVersionEntryV3 {
            version_id: 100,
            node_id: 1,
            label_idx: label.as_u32(),
            valid_from: 1000,
            valid_from_logical: 0,
            valid_to: None,
            valid_to_logical: None,
            tx_time: 1000,
            tx_time_logical: 0,
            version_type: PersistedVersionType::Anchor,
            properties: PersistedPropertyMap { entries: vec![] },
            vector_snapshot_id: Some(7),
            provenance: Some(PersistedProvenance {
                source: Some("hr-system".to_string()),
                confidence: Some(0.95),
                note: None,
                correlation_id: None,
                principal: Some("alice@example.com".to_string()),
            }),
        }],
        node_anchors: vec![],
        edge_versions: vec![EdgeVersionEntryV3 {
            version_id: 101,
            edge_id: 10,
            source_id: 1,
            target_id: 2,
            label_idx: label.as_u32(),
            valid_from: 1000,
            valid_from_logical: 0,
            valid_to: Some(2000),
            valid_to_logical: Some(0),
            tx_time: 1000,
            tx_time_logical: 0,
            version_type: PersistedVersionType::Anchor,
            properties: PersistedPropertyMap { entries: vec![] },
            provenance: Some(PersistedProvenance {
                source: Some("edge-system".to_string()),
                confidence: None,
                note: None,
                correlation_id: None,
                principal: None,
            }),
        }],
        edge_anchors: vec![],
    };

    // Write bytes exactly as a #3350-era (pre-#3387) binary would have:
    // principal-carrying provenance, no tx-end / chain-link fields.
    crate::storage::index_persistence::common::save_encoded_with_crc(&legacy, &path).unwrap();

    let loaded = load_temporal_index(&path).unwrap();

    assert_eq!(loaded.node_versions.len(), 1);
    let entry = &loaded.node_versions[0];
    assert_eq!(entry.vector_snapshot_id, Some(7));
    let provenance = entry.provenance.as_ref().unwrap();
    assert_eq!(
        provenance.principal.as_deref(),
        Some("alice@example.com"),
        "v3 principal must be preserved"
    );
    assert_eq!(entry.tx_end, None);
    assert_eq!(entry.tx_end_logical, None);
    assert_eq!(entry.prev_version, None);
    assert_eq!(entry.next_version, None);

    // Restored version: open tx interval, no links (the historical
    // storage rebuild heuristic then reconstructs chains as before).
    let version = restore_node_version(entry).unwrap();
    assert!(version.temporal.transaction_time().is_current());
    assert!(version.prev_version.is_none());
    assert!(version.next_version.is_none());

    // The v3 EDGE entry upgrades identically.
    assert_eq!(loaded.edge_versions.len(), 1);
    let edge_entry = &loaded.edge_versions[0];
    assert!(edge_entry.provenance.is_some());
    assert_eq!(edge_entry.valid_to, Some(2000));
    assert_eq!(edge_entry.tx_end, None);
    assert_eq!(edge_entry.next_version, None);
    let edge = restore_edge_version(edge_entry).unwrap();
    assert!(edge.temporal.transaction_time().is_current());
    assert_eq!(edge.temporal.valid_time().end().wallclock(), 2000);
}

// ------------------------------------------------------------------
// Issue #3387 hardening: corrupt-entry and helper arms
// ------------------------------------------------------------------

fn minimal_node_entry() -> NodeVersionEntry {
    use crate::core::GLOBAL_INTERNER;
    NodeVersionEntry {
        version_id: 100,
        node_id: 1,
        label_idx: GLOBAL_INTERNER.intern("CorruptNode").unwrap().as_u32(),
        valid_from: 1000,
        valid_from_logical: 0,
        valid_to: None,
        valid_to_logical: None,
        tx_time: 1000,
        tx_time_logical: 0,
        version_type: PersistedVersionType::Anchor,
        properties: PersistedPropertyMap { entries: vec![] },
        vector_snapshot_id: None,
        provenance: None,
        tx_end: None,
        tx_end_logical: None,
        prev_version: None,
        next_version: None,
    }
}

fn minimal_edge_entry() -> EdgeVersionEntry {
    use crate::core::GLOBAL_INTERNER;
    EdgeVersionEntry {
        version_id: 200,
        edge_id: 1,
        source_id: 1,
        target_id: 2,
        label_idx: GLOBAL_INTERNER.intern("CORRUPT_EDGE").unwrap().as_u32(),
        valid_from: 1000,
        valid_from_logical: 0,
        valid_to: None,
        valid_to_logical: None,
        tx_time: 1000,
        tx_time_logical: 0,
        version_type: PersistedVersionType::Anchor,
        properties: PersistedPropertyMap { entries: vec![] },
        provenance: None,
        tx_end: None,
        tx_end_logical: None,
        prev_version: None,
        next_version: None,
    }
}

/// A persisted tx_end without its logical component is corruption, not
/// a value to default (node variant).
#[test]
fn test_restore_node_version_rejects_tx_end_without_logical() {
    let mut entry = minimal_node_entry();
    entry.tx_end = Some(2000);
    entry.tx_end_logical = None;

    let err = restore_node_version(&entry).unwrap_err();
    assert!(
        err.to_string().contains("tx_end_logical is missing"),
        "unexpected error: {err}"
    );
}

/// Edge mirror of the lone-tx_end corruption check.
#[test]
fn test_restore_edge_version_rejects_tx_end_without_logical() {
    let mut entry = minimal_edge_entry();
    entry.tx_end = Some(2000);
    entry.tx_end_logical = None;

    let err = restore_edge_version(&entry).unwrap_err();
    assert!(
        err.to_string().contains("tx_end_logical is missing"),
        "unexpected error: {err}"
    );
}

/// A persisted tx interval that closes at/before its start is invalid.
#[test]
fn test_restore_node_version_rejects_inverted_tx_interval() {
    let mut entry = minimal_node_entry();
    entry.tx_end = Some(500); // < tx_time (1000)
    entry.tx_end_logical = Some(0);

    let err = restore_node_version(&entry).unwrap_err();
    assert!(
        err.to_string().contains("Invalid transaction time range"),
        "unexpected error: {err}"
    );
}

/// Edge mirror of the inverted-interval check.
#[test]
fn test_restore_edge_version_rejects_inverted_tx_interval() {
    let mut entry = minimal_edge_entry();
    entry.tx_end = Some(500);
    entry.tx_end_logical = Some(0);

    let err = restore_edge_version(&entry).unwrap_err();
    assert!(
        err.to_string().contains("Invalid transaction time range"),
        "unexpected error: {err}"
    );
}

/// A persisted chain link exceeding MAX_VALID_ID is rejected, per the
/// crate-wide ID validation contract (node prev + edge next variants).
#[test]
fn test_restore_version_rejects_invalid_chain_link_ids() {
    let mut entry = minimal_node_entry();
    entry.prev_version = Some(u64::MAX);
    let err = restore_node_version(&entry).unwrap_err();
    assert!(
        err.to_string().contains("Invalid prev_version ID"),
        "unexpected error: {err}"
    );

    let mut entry = minimal_edge_entry();
    entry.next_version = Some(u64::MAX);
    let err = restore_edge_version(&entry).unwrap_err();
    assert!(
        err.to_string().contains("Invalid next_version ID"),
        "unexpected error: {err}"
    );
}

/// The materialization helpers' non-delta arms: anchors need no
/// materialization and pass through unchanged.
#[test]
fn test_materialization_helpers_anchor_and_full_arms() {
    use crate::core::GLOBAL_INTERNER;
    use crate::core::version::VectorDelta;

    let anchor = VersionData::anchor(PropertyMapBuilder::new().insert("k", "v").build());
    assert!(!needs_sparse_vector_materialization(&anchor));

    let base = PropertyMapBuilder::new().build();
    let out = materialize_version_data_for_persistence(&anchor, &base).unwrap();
    assert!(matches!(out, VersionData::Anchor { .. }));

    // A delta carrying only FULL vector deltas needs no materialization.
    let mut delta = PropertyDelta::new();
    delta.vector_deltas.insert(
        GLOBAL_INTERNER.intern("embedding").unwrap(),
        VectorDelta::Full(Arc::from(vec![1.0f32, 2.0].as_slice())),
    );
    let full_only = VersionData::Delta { delta };
    assert!(!needs_sparse_vector_materialization(&full_only));

    // A delta with a SPARSE vector delta does.
    let mut delta = PropertyDelta::new();
    delta.vector_deltas.insert(
        GLOBAL_INTERNER.intern("embedding").unwrap(),
        VectorDelta::Sparse {
            dimension: 4,
            changes: Arc::new(vec![(1, 9.0)]),
        },
    );
    let sparse = VersionData::Delta { delta };
    assert!(needs_sparse_vector_materialization(&sparse));

    // Materializing the sparse delta against a matching base succeeds
    // and folds the full vector into `changed`.
    let base = PropertyMapBuilder::new()
        .insert_vector("embedding", &[0.0, 0.0, 0.0, 0.0])
        .build();
    let out = materialize_version_data_for_persistence(&sparse, &base).unwrap();
    let VersionData::Delta { delta } = out else {
        panic!("materialized delta must stay a delta");
    };
    assert!(delta.vector_deltas.is_empty());

    // Materializing against a base MISSING the vector fails loudly.
    let empty_base = PropertyMapBuilder::new().build();
    let err = materialize_version_data_for_persistence(&sparse, &empty_base).unwrap_err();
    assert!(
        err.to_string().contains("base property not found"),
        "unexpected error: {err}"
    );
}

/// What the conversion of a delta must write: the map that the delta builds, with
/// a vector change in place of a plain change of the same key.
fn delta_as_a_map(delta: &PropertyDelta) -> PropertyMap {
    let changed = delta.changed.iter().map(|(key, v)| (*key, v.clone()));
    let vectors = delta.vector_deltas.iter().map(|(key, v)| match v {
        crate::core::version::VectorDelta::Full(v) => (*key, PropertyValue::Vector(v.clone())),
        crate::core::version::VectorDelta::Sparse { .. } => unreachable!("the test makes none"),
    });
    changed
        .chain(vectors)
        .fold(PropertyMapBuilder::new(), |map, (key, value)| {
            map.insert_by_key(key, value)
        })
        .build()
}

proptest::proptest! {
    /// A delta converts to the same entries, texts and ids as the map it builds.
    #[test]
    fn a_delta_converts_like_the_map_it_builds(
        changed in proptest::collection::vec((0u8..90, 0u8..6, 0i64..5), 0..90),
        vectors in proptest::collection::vec((0u8..90, 0u8..4), 0..6),
        removed in proptest::collection::btree_set(90u8..95, 0..4),
    ) {
        use crate::core::GLOBAL_INTERNER;
        use crate::core::id::EdgeId;

        let key = |k: u8| GLOBAL_INTERNER.intern(format!("delta_key_{k}")).unwrap();
        let mut delta = PropertyDelta::new();
        for (k, kind, n) in changed {
            let value = match kind {
                0 => PropertyValue::Null,
                1 => PropertyValue::Bool(n % 2 == 0),
                2 => PropertyValue::Float(n as f64 / 4.0),
                3 => PropertyValue::Bytes(Arc::from([n as u8, k].as_slice())),
                4 => PropertyValue::Int(n),
                _ => PropertyValue::from(format!("text {n}")),
            };
            delta.changed.insert(key(k), value);
        }
        for (k, n) in vectors {
            let vector = crate::core::version::VectorDelta::Full(Arc::from([f32::from(n); 3]));
            delta.vector_deltas.insert(key(k), vector);
        }
        delta.removed.extend(removed.into_iter().map(key));

        let label = GLOBAL_INTERNER.intern("DeltaConversion").unwrap();
        let temporal = BiTemporalInterval::current(1000.into());
        let data = VersionData::Delta { delta: delta.clone() };
        let ends = [1, 2].map(|id| NodeId::new(id).unwrap());
        let version = |id| VersionId::new(id).unwrap();
        let mut node =
            NodeVersion::new_anchor(version(1), ends[0], temporal, label, PropertyMap::new());
        node.data = data.clone();
        let mut edge = EdgeVersion::new_anchor(
            version(2), EdgeId::new(1).unwrap(), temporal, label, ends[0], ends[1], PropertyMap::new(),
        );
        edge.data = data;

        let mut expected_texts = TextTable::default();
        let expected = persist_property_map_in(&delta_as_a_map(&delta), &mut expected_texts).unwrap();
        let expected_texts = expected_texts.into_file();
        // A larger map is a hash table, and gives its entries in no order.
        let ordered = expected.entries.len() <= 64;
        let by_text = |map: &PersistedPropertyMap, texts: &[Arc<str>]| {
            let mut entries: Vec<_> = map.entries.iter().map(|(key, value)| {
                let text = match value {
                    PersistedPropertyValue::String(id) => {
                        Some(super::super::texts::text_of(texts, *id).unwrap().clone())
                    }
                    _ => None,
                };
                let value = if text.is_some() { PersistedPropertyValue::Null } else { value.clone() };
                (*key, text, value)
            }).collect();
            entries.sort_by_key(|(key, ..)| *key);
            entries
        };
        let removed: std::collections::BTreeSet<u32> = delta.removed.iter().map(|k| k.as_u32()).collect();

        let mut node_texts = TextTable::default();
        let node = convert_node_version_in(&node, &mut node_texts).unwrap();
        let mut edge_texts = TextTable::default();
        let edge = convert_edge_version_in(&edge, &mut edge_texts).unwrap();
        for (version_type, properties, texts) in [
            (node.version_type, node.properties, node_texts.into_file()),
            (edge.version_type, edge.properties, edge_texts.into_file()),
        ] {
            if ordered {
                proptest::prop_assert_eq!(&properties, &expected);
                proptest::prop_assert_eq!(&texts, &expected_texts);
            }
            proptest::prop_assert_eq!(by_text(&properties, &texts), by_text(&expected, &expected_texts));
            let PersistedVersionType::Delta { removed_keys, .. } = version_type else {
                panic!("a delta converts to a delta");
            };
            proptest::prop_assert_eq!(removed_keys.into_iter().collect::<std::collections::BTreeSet<_>>(), removed.clone());
        }
    }
}
