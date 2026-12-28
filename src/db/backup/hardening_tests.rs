use super::*;
use crate::storage::backup::BackupPayload;
use crate::storage::index_persistence::formats::legacy_v4::{
    self, GraphIndexDataV4, TemporalIndexDataV4,
};
use crate::storage::index_persistence::formats::{
    PersistedNode, PersistedPropertyMap, PersistedPropertyValue, StringInternerData,
};
use crate::storage::index_persistence::{
    GRAPH_MAGIC, INTERNER_MAGIC, MANIFEST_VERSION, TEMPORAL_MAGIC,
};

/// Build a minimal payload whose single node carries `value` as its only
/// property. Only the graph is populated — `payload_has_sealed_properties`
/// inspects nothing else.
fn payload_with_node_property(value: PersistedPropertyValue) -> BackupPayload {
    let node = PersistedNode {
        id: 1,
        label_idx: 0,
        version_id: 1,
        properties: PersistedPropertyMap {
            entries: vec![(0, value)],
        },
    };
    BackupPayload {
        created_at_micros: 0,
        source_lsn: 0,
        current_node_count: 1,
        current_edge_count: 0,
        node_version_count: 0,
        edge_version_count: 0,
        interner: StringInternerData {
            magic: INTERNER_MAGIC,
            version: MANIFEST_VERSION,
            string_count: 0,
            strings: vec![],
        },
        graph: GraphIndexDataV4 {
            magic: GRAPH_MAGIC,
            version: legacy_v4::VERSION,
            node_count: 1,
            edge_count: 0,
            nodes: vec![node],
            edges: vec![],
            outgoing_node_ids: vec![],
            outgoing_offsets: vec![],
            outgoing_neighbors: vec![],
            incoming_node_ids: vec![],
            incoming_offsets: vec![],
            incoming_neighbors: vec![],
        },
        temporal: TemporalIndexDataV4 {
            magic: TEMPORAL_MAGIC,
            version: legacy_v4::VERSION,
            node_versions: vec![],
            node_anchors: vec![],
            edge_versions: vec![],
            edge_anchors: vec![],
        },
        schema_constraints: vec![],
        unique_constraints: vec![],
        keyring_sidecar: vec![],
        vector_indexes: Default::default(),
    }
}

#[test]
fn payload_has_sealed_properties_true_for_subj_envelope() {
    // A `SUBJ`-prefixed Bytes value is a crypto-shred sealed envelope.
    let mut sealed = b"SUBJ".to_vec();
    sealed.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]);
    let payload = payload_with_node_property(PersistedPropertyValue::Bytes(sealed));
    assert!(
        payload_has_sealed_properties(&payload),
        "a SUBJ-enveloped Bytes property must be detected as sealed"
    );
}

#[test]
fn payload_has_sealed_properties_false_for_plain_values() {
    // Plain (non-sealed) values must not trip the guard.
    for value in [
        PersistedPropertyValue::Int(42),
        PersistedPropertyValue::Bool(true),
        PersistedPropertyValue::Bytes(b"not-an-envelope".to_vec()),
    ] {
        let payload = payload_with_node_property(value);
        assert!(
            !payload_has_sealed_properties(&payload),
            "a non-sealed property must not be detected as sealed"
        );
    }
}
