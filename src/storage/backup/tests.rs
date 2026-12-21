use super::*;
use tempfile::TempDir;

// -----------------------------------------------------------------------
// read_artifact error paths
// -----------------------------------------------------------------------

#[test]
fn read_artifact_empty_file_yields_corrupt() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("empty.albk");
    std::fs::write(&path, b"").unwrap();
    let err = read_artifact(&path).unwrap_err();
    assert!(
        matches!(err, BackupError::Corrupt(_)),
        "expected Corrupt, got: {err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("too short") || msg.contains("Corrupt"),
        "{msg}"
    );
}

#[test]
fn read_artifact_partial_header_yields_corrupt() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("partial.albk");
    // 3 bytes — too short for the 6-byte header
    std::fs::write(&path, b"ALB").unwrap();
    let err = read_artifact(&path).unwrap_err();
    assert!(
        matches!(err, BackupError::Corrupt(_)),
        "expected Corrupt for partial header, got: {err:?}"
    );
}

#[test]
fn read_artifact_bad_zstd_yields_corrupt() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("badzstd.albk");
    // Valid magic + version, then garbage that is not valid zstd.
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&BACKUP_MAGIC);
    bytes.extend_from_slice(&BACKUP_FORMAT_VERSION.to_le_bytes());
    bytes.extend_from_slice(b"NOT_VALID_ZSTD_DATA_AT_ALL");
    std::fs::write(&path, &bytes).unwrap();
    let err = read_artifact(&path).unwrap_err();
    assert!(
        matches!(err, BackupError::Corrupt(_)),
        "expected Corrupt for bad zstd, got: {err:?}"
    );
}

// -----------------------------------------------------------------------
// check_target_empty sentinel detection
// -----------------------------------------------------------------------

#[test]
fn check_target_empty_detects_sentinel() {
    let dir = TempDir::new().unwrap();
    let manager = IndexPersistenceManager::new(dir.path());
    manager.ensure_directories().unwrap();
    let sentinel = manager.indexes_path().join(".restore-in-progress");
    std::fs::write(&sentinel, b"").unwrap();

    let err = check_target_empty(dir.path()).unwrap_err();
    assert!(matches!(err, BackupError::TargetNotEmpty));
}

#[test]
fn check_target_empty_succeeds_on_fresh_dir() {
    let dir = TempDir::new().unwrap();
    assert!(check_target_empty(dir.path()).is_ok());
}

// -----------------------------------------------------------------------
// build_*_anchor_entry rejects Delta versions
// -----------------------------------------------------------------------

fn make_temporal() -> crate::core::temporal::BiTemporalInterval {
    use crate::core::temporal::{BiTemporalInterval, TimeRange};
    BiTemporalInterval::new(TimeRange::from(0.into()), TimeRange::from(0.into()))
}

#[test]
fn build_node_anchor_rejects_delta_version() {
    use crate::core::id::{NodeId, VersionId};
    use crate::core::version::NodeVersion;
    use crate::core::{InternedString, PropertyMap};

    let id = VersionId::new_unchecked(1);
    let node_id = NodeId::new_unchecked(1);
    let prev = VersionId::new_unchecked(0);
    let v = NodeVersion::new_delta(
        id,
        node_id,
        make_temporal(),
        InternedString::from_raw(0),
        &PropertyMap::new(),
        &PropertyMap::new(),
        prev,
    );

    let err = build_node_anchor_entry(&v).unwrap_err();
    assert!(matches!(err, BackupError::Serialization(_)));
}

#[test]
fn build_edge_anchor_rejects_delta_version() {
    use crate::core::id::{EdgeId, NodeId, VersionId};
    use crate::core::version::EdgeVersion;
    use crate::core::{InternedString, PropertyMap};

    let id = VersionId::new_unchecked(1);
    let edge_id = EdgeId::new_unchecked(1);
    let source = NodeId::new_unchecked(1);
    let target = NodeId::new_unchecked(2);
    let prev = VersionId::new_unchecked(0);
    let v = EdgeVersion::new_delta(
        id,
        edge_id,
        make_temporal(),
        InternedString::from_raw(0),
        source,
        target,
        &PropertyMap::new(),
        &PropertyMap::new(),
        prev,
    );

    let err = build_edge_anchor_entry(&v).unwrap_err();
    assert!(matches!(err, BackupError::Serialization(_)));
}

// -----------------------------------------------------------------------
// encode_artifact / encode+decode roundtrip
// -----------------------------------------------------------------------

fn empty_payload() -> BackupPayload {
    use crate::storage::index_persistence::formats::{GraphIndexData, TemporalIndexData};
    use crate::storage::index_persistence::{
        GRAPH_MAGIC, INTERNER_MAGIC, MANIFEST_VERSION, TEMPORAL_MAGIC,
    };
    BackupPayload {
        created_at_micros: 0,
        source_lsn: 0,
        current_node_count: 0,
        current_edge_count: 0,
        node_version_count: 0,
        edge_version_count: 0,
        interner: crate::storage::index_persistence::formats::StringInternerData {
            magic: INTERNER_MAGIC,
            version: MANIFEST_VERSION,
            string_count: 0,
            strings: vec![],
        },
        graph: GraphIndexData {
            magic: GRAPH_MAGIC,
            version: MANIFEST_VERSION,
            node_count: 0,
            edge_count: 0,
            nodes: vec![],
            edges: vec![],
            outgoing_node_ids: vec![],
            outgoing_offsets: vec![],
            outgoing_neighbors: vec![],
            incoming_node_ids: vec![],
            incoming_offsets: vec![],
            incoming_neighbors: vec![],
        },
        temporal: TemporalIndexData {
            magic: TEMPORAL_MAGIC,
            version: MANIFEST_VERSION,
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
fn encode_artifact_produces_valid_header() {
    let payload = empty_payload();
    let bytes = encode_artifact(&payload, None).unwrap();
    assert!(bytes.len() >= 6);
    assert_eq!(&bytes[..4], &BACKUP_MAGIC);
    assert_eq!(
        u16::from_le_bytes([bytes[4], bytes[5]]),
        BACKUP_FORMAT_VERSION
    );
}

#[test]
fn encode_then_decode_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("rt.albk");
    let payload = empty_payload();
    write_artifact(&payload, &path, None).unwrap();
    let restored = read_artifact(&path).unwrap();
    assert_eq!(restored.source_lsn, 0);
    assert_eq!(restored.current_node_count, 0);
}

// -----------------------------------------------------------------------
// Version-1 (pre-provenance, Issue #3224) backup compatibility
// -----------------------------------------------------------------------

fn empty_payload_v1() -> BackupPayloadV1 {
    use crate::storage::index_persistence::formats::legacy_v1::TemporalIndexDataV1;
    use crate::storage::index_persistence::formats::{GraphIndexData, StringInternerData};
    use crate::storage::index_persistence::{
        GRAPH_MAGIC, INTERNER_MAGIC, MANIFEST_VERSION, TEMPORAL_MAGIC,
    };
    BackupPayloadV1 {
        created_at_micros: 42,
        source_lsn: 7,
        current_node_count: 0,
        current_edge_count: 0,
        node_version_count: 0,
        edge_version_count: 0,
        interner: StringInternerData {
            magic: INTERNER_MAGIC,
            version: MANIFEST_VERSION,
            string_count: 0,
            strings: vec![],
        },
        graph: GraphIndexData {
            magic: GRAPH_MAGIC,
            version: MANIFEST_VERSION,
            node_count: 0,
            edge_count: 0,
            nodes: vec![],
            edges: vec![],
            outgoing_node_ids: vec![],
            outgoing_offsets: vec![],
            outgoing_neighbors: vec![],
            incoming_node_ids: vec![],
            incoming_offsets: vec![],
            incoming_neighbors: vec![],
        },
        temporal: TemporalIndexDataV1 {
            magic: TEMPORAL_MAGIC,
            version: 1,
            node_versions: vec![],
            node_anchors: vec![],
            edge_versions: vec![],
            edge_anchors: vec![],
        },
    }
}

/// Encode a version-1 artifact byte-for-byte the way pre-#3224 AletheiaDB
/// would have: `[MAGIC][version=1][zstd(bitcode(BackupPayloadV1))]`.
fn encode_artifact_v1(payload: &BackupPayloadV1) -> Vec<u8> {
    let encoded = bitcode::encode(payload);
    let compressed = zstd::encode_all(encoded.as_slice(), 3).unwrap();
    let mut out = Vec::with_capacity(6 + compressed.len());
    out.extend_from_slice(&BACKUP_MAGIC);
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&compressed);
    out
}

#[test]
fn read_artifact_accepts_legacy_v1_format() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("legacy.albk");
    let bytes = encode_artifact_v1(&empty_payload_v1());
    std::fs::write(&path, &bytes).unwrap();

    let restored = read_artifact(&path).unwrap();

    assert_eq!(restored.source_lsn, 7);
    assert_eq!(restored.created_at_micros, 42);
    assert!(restored.temporal.node_versions.is_empty());
}

/// A version-2 (Issue #3224 era, pre-#3350) artifact -- provenance
/// present but without the `principal` field -- must restore with the
/// caller-supplied provenance intact and `principal: None`.
#[test]
fn read_artifact_accepts_legacy_v2_format() {
    use crate::storage::index_persistence::formats::legacy_v2::{
        NodeVersionEntryV2, PersistedProvenanceV2, TemporalIndexDataV2,
    };
    use crate::storage::index_persistence::formats::{
        GraphIndexData, PersistedPropertyMap, PersistedVersionType, StringInternerData,
    };
    use crate::storage::index_persistence::{
        GRAPH_MAGIC, INTERNER_MAGIC, MANIFEST_VERSION, TEMPORAL_MAGIC,
    };

    let payload_v2 = BackupPayloadV2 {
        created_at_micros: 43,
        source_lsn: 9,
        current_node_count: 1,
        current_edge_count: 0,
        node_version_count: 1,
        edge_version_count: 0,
        interner: StringInternerData {
            magic: INTERNER_MAGIC,
            version: MANIFEST_VERSION,
            string_count: 0,
            strings: vec![],
        },
        graph: GraphIndexData {
            magic: GRAPH_MAGIC,
            version: MANIFEST_VERSION,
            node_count: 0,
            edge_count: 0,
            nodes: vec![],
            edges: vec![],
            outgoing_node_ids: vec![],
            outgoing_offsets: vec![],
            outgoing_neighbors: vec![],
            incoming_node_ids: vec![],
            incoming_offsets: vec![],
            incoming_neighbors: vec![],
        },
        temporal: TemporalIndexDataV2 {
            magic: TEMPORAL_MAGIC,
            version: 2,
            node_versions: vec![NodeVersionEntryV2 {
                version_id: 1,
                node_id: 1,
                label_idx: 0,
                valid_from: 1000,
                valid_to: None,
                valid_from_logical: 0,
                valid_to_logical: None,
                tx_time: 1000,
                tx_time_logical: 0,
                version_type: PersistedVersionType::Anchor,
                properties: PersistedPropertyMap { entries: vec![] },
                vector_snapshot_id: None,
                provenance: Some(PersistedProvenanceV2 {
                    source: Some("hr-system".to_string()),
                    confidence: Some(0.9),
                    note: None,
                    correlation_id: None,
                }),
            }],
            node_anchors: vec![],
            edge_versions: vec![],
            edge_anchors: vec![],
        },
    };

    // Encode byte-for-byte the way an Issue-#3224-era binary would have:
    // `[MAGIC][version=2][zstd(bitcode(BackupPayloadV2))]`.
    let encoded = bitcode::encode(&payload_v2);
    let compressed = zstd::encode_all(encoded.as_slice(), 3).unwrap();
    let mut bytes = Vec::with_capacity(6 + compressed.len());
    bytes.extend_from_slice(&BACKUP_MAGIC);
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&compressed);

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("legacy_v2.albk");
    std::fs::write(&path, &bytes).unwrap();

    let restored = read_artifact(&path).unwrap();

    assert_eq!(restored.source_lsn, 9);
    assert_eq!(restored.temporal.version, MANIFEST_VERSION);
    assert_eq!(restored.temporal.node_versions.len(), 1);
    let provenance = restored.temporal.node_versions[0]
        .provenance
        .as_ref()
        .unwrap();
    assert_eq!(provenance.source.as_deref(), Some("hr-system"));
    assert!(provenance.principal.is_none());
    // The Issue #3387 fidelity fields also default to None on the
    // upgraded v2 entries (open tx interval, no chain links).
    let entry = &restored.temporal.node_versions[0];
    assert_eq!(entry.tx_end, None);
    assert_eq!(entry.tx_end_logical, None);
    assert_eq!(entry.prev_version, None);
    assert_eq!(entry.next_version, None);
}

/// Regression test for a bug where restoring a legacy (`BACKUP_FORMAT_VERSION
/// == 1`) artifact with actual version data produced a `TemporalIndexData`
/// whose entries were upgraded to the current (provenance-carrying) shape
/// but whose `version` field still said `1` (copied verbatim from the V1
/// struct). Persisting that mismatched struct and reloading it would then
/// misdetect it as legacy and misdecode every entry. See Issue #3224.
#[test]
fn restoring_legacy_v1_backup_with_versions_stamps_current_manifest_version() {
    use crate::storage::index_persistence::formats::legacy_v1::{
        NodeVersionEntryV1, TemporalIndexDataV1,
    };
    use crate::storage::index_persistence::formats::{PersistedPropertyMap, PersistedVersionType};
    use crate::storage::index_persistence::temporal::{load_temporal_index, save_temporal_index};
    use crate::storage::index_persistence::{MANIFEST_VERSION, TEMPORAL_MAGIC};

    let dir = TempDir::new().unwrap();
    let artifact_path = dir.path().join("legacy_with_data.albk");

    let mut payload = empty_payload_v1();
    payload.node_version_count = 1;
    payload.temporal = TemporalIndexDataV1 {
        magic: TEMPORAL_MAGIC,
        version: 1,
        node_versions: vec![NodeVersionEntryV1 {
            version_id: 1,
            node_id: 1,
            label_idx: 0,
            valid_from: 1000,
            valid_to: None,
            valid_from_logical: 0,
            valid_to_logical: None,
            tx_time: 1000,
            tx_time_logical: 0,
            version_type: PersistedVersionType::Anchor,
            properties: PersistedPropertyMap { entries: vec![] },
            vector_snapshot_id: None,
        }],
        node_anchors: vec![],
        edge_versions: vec![],
        edge_anchors: vec![],
    };

    std::fs::write(&artifact_path, encode_artifact_v1(&payload)).unwrap();

    let restored = read_artifact(&artifact_path).unwrap();

    // The upgraded struct must claim the *current* format version, not
    // the legacy one it was originally decoded as, since its entries are
    // already current-shape.
    assert_eq!(restored.temporal.version, MANIFEST_VERSION);
    assert_eq!(restored.temporal.node_versions.len(), 1);
    assert!(restored.temporal.node_versions[0].provenance.is_none());

    // Persist the restored (upgraded) temporal index and reload it, as
    // `restore_to_data_dir`/normal operation would. Before the fix, this
    // would silently take the legacy-decode fallback path and either
    // error or corrupt the entry.
    let temporal_path = dir.path().join("temporal.idx");
    save_temporal_index(&restored.temporal, &temporal_path).unwrap();
    let reloaded = load_temporal_index(&temporal_path).unwrap();

    assert_eq!(reloaded.version, MANIFEST_VERSION);
    assert_eq!(reloaded.node_versions.len(), 1);
    assert_eq!(reloaded.node_versions[0].node_id, 1);
    assert!(reloaded.node_versions[0].provenance.is_none());
}

// -----------------------------------------------------------------------
// Version-3 (pre-fidelity, Issue #3387) backup compatibility
// -----------------------------------------------------------------------

/// Encode a version-3 artifact byte-for-byte the way a #3350-era
/// (pre-#3387) AletheiaDB would have:
/// `[MAGIC][version=3][zstd(bitcode(BackupPayloadV3))]`.
fn encode_artifact_v3(payload: &BackupPayloadV3) -> Vec<u8> {
    let encoded = bitcode::encode(payload);
    let compressed = zstd::encode_all(encoded.as_slice(), 3).unwrap();
    let mut out = Vec::with_capacity(6 + compressed.len());
    out.extend_from_slice(&BACKUP_MAGIC);
    out.extend_from_slice(&3u16.to_le_bytes());
    out.extend_from_slice(&compressed);
    out
}

/// A version-3 (Issue #3350 era, pre-#3387) artifact -- provenance WITH
/// the `principal` field, but no tx-end / chain-link fields -- must
/// restore with the principal preserved and the Issue #3387 fidelity
/// fields defaulting to `None`.
#[test]
fn read_artifact_accepts_legacy_v3_format() {
    use crate::storage::index_persistence::formats::legacy_v3::{
        NodeVersionEntryV3, TemporalIndexDataV3,
    };
    use crate::storage::index_persistence::formats::{
        PersistedPropertyMap, PersistedProvenance, PersistedVersionType,
    };
    use crate::storage::index_persistence::{MANIFEST_VERSION, TEMPORAL_MAGIC};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("legacy_v3.albk");

    let empty = empty_payload();
    let payload = BackupPayloadV3 {
        created_at_micros: 42,
        source_lsn: 7,
        current_node_count: 0,
        current_edge_count: 0,
        node_version_count: 1,
        edge_version_count: 0,
        interner: empty.interner,
        graph: empty.graph,
        temporal: TemporalIndexDataV3 {
            magic: TEMPORAL_MAGIC,
            version: 3,
            node_versions: vec![NodeVersionEntryV3 {
                version_id: 1,
                node_id: 1,
                label_idx: 0,
                valid_from: 1000,
                valid_to: None,
                valid_from_logical: 0,
                valid_to_logical: None,
                tx_time: 1000,
                tx_time_logical: 0,
                version_type: PersistedVersionType::Anchor,
                properties: PersistedPropertyMap { entries: vec![] },
                vector_snapshot_id: None,
                provenance: Some(PersistedProvenance {
                    source: Some("hr-system".to_string()),
                    confidence: None,
                    note: None,
                    correlation_id: None,
                    principal: Some("alice@example.com".to_string()),
                }),
            }],
            node_anchors: vec![],
            edge_versions: vec![],
            edge_anchors: vec![],
        },
    };

    std::fs::write(&path, encode_artifact_v3(&payload)).unwrap();

    let restored = read_artifact(&path).unwrap();

    assert_eq!(restored.source_lsn, 7);
    // The upgraded struct claims the current format version (same
    // contract as the v1/v2 upgrades above).
    assert_eq!(restored.temporal.version, MANIFEST_VERSION);
    assert_eq!(restored.temporal.node_versions.len(), 1);
    let entry = &restored.temporal.node_versions[0];
    // The #3350 principal is preserved; the Issue #3387 fidelity fields
    // default to None (open tx interval, no chain links).
    let provenance = entry.provenance.as_ref().unwrap();
    assert_eq!(provenance.principal.as_deref(), Some("alice@example.com"));
    assert_eq!(entry.tx_end, None);
    assert_eq!(entry.tx_end_logical, None);
    assert_eq!(entry.prev_version, None);
    assert_eq!(entry.next_version, None);
}

// -----------------------------------------------------------------------
// Version-4 (pre-schema-constraint, Issue #3378) backup compatibility
// -----------------------------------------------------------------------

/// Encode a version-4 artifact byte-for-byte the way a pre-#3378 AletheiaDB
/// would have: `[MAGIC][version=4][zstd(bitcode(BackupPayloadV4))]`.
fn encode_artifact_v4(payload: &BackupPayloadV4) -> Vec<u8> {
    let encoded = bitcode::encode(payload);
    let compressed = zstd::encode_all(encoded.as_slice(), 3).unwrap();
    let mut out = Vec::with_capacity(6 + compressed.len());
    out.extend_from_slice(&BACKUP_MAGIC);
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&compressed);
    out
}

/// A version-4 (Issue #3387 era, pre-#3378) artifact -- the immediately
/// prior backup format this PR bumps -- must restore with
/// `schema_constraints` defaulting to empty (the field the v4 shape lacks).
#[test]
fn read_artifact_accepts_legacy_v4_format() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("legacy_v4.albk");

    // The v4 shape uses the LIVE temporal/interner/graph structs (unchanged
    // since v4), so reuse the current empty payload's members.
    let empty = empty_payload();
    let payload = BackupPayloadV4 {
        created_at_micros: 55,
        source_lsn: 11,
        current_node_count: 0,
        current_edge_count: 0,
        node_version_count: 0,
        edge_version_count: 0,
        interner: empty.interner,
        graph: empty.graph,
        temporal: empty.temporal,
    };

    std::fs::write(&path, encode_artifact_v4(&payload)).unwrap();

    let restored = read_artifact(&path).unwrap();

    assert_eq!(restored.source_lsn, 11);
    assert_eq!(restored.created_at_micros, 55);
    // The pre-#3378 artifact carries no schema constraints; the upgrade
    // From impl defaults them to empty.
    assert!(
        restored.schema_constraints.is_empty(),
        "v4 artifact must restore with empty schema constraints"
    );
}

// -----------------------------------------------------------------------
// Version-5 (pre-unique-constraint-backup, Issue #3218) compatibility
// -----------------------------------------------------------------------

/// Encode a version-5 artifact byte-for-byte the way a pre-#3218-backup
/// AletheiaDB would have: `[MAGIC][version=5][zstd(bitcode(BackupPayloadV5))]`.
fn encode_artifact_v5(payload: &BackupPayloadV5) -> Vec<u8> {
    let encoded = bitcode::encode(payload);
    let compressed = zstd::encode_all(encoded.as_slice(), 3).unwrap();
    let mut out = Vec::with_capacity(6 + compressed.len());
    out.extend_from_slice(&BACKUP_MAGIC);
    out.extend_from_slice(&5u16.to_le_bytes());
    out.extend_from_slice(&compressed);
    out
}

/// A version-5 (Issue #3378 era, pre-#3218-backup) artifact -- the
/// immediately prior backup format this PR bumps -- must restore with
/// `unique_constraints` defaulting to empty (the field the v5 shape lacks),
/// while its `schema_constraints` are preserved verbatim.
#[test]
fn read_artifact_accepts_legacy_v5_format() {
    use crate::core::constraint::{PropertyConstraintDescriptor, SchemaConstraintDescriptor};

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("legacy_v5.albk");

    // The v5 shape uses the LIVE temporal/interner/graph structs (unchanged
    // since v4), so reuse the current empty payload's members.
    let empty = empty_payload();
    let payload = BackupPayloadV5 {
        created_at_micros: 66,
        source_lsn: 13,
        current_node_count: 0,
        current_edge_count: 0,
        node_version_count: 0,
        edge_version_count: 0,
        interner: empty.interner,
        graph: empty.graph,
        temporal: empty.temporal,
        schema_constraints: vec![SchemaConstraintDescriptor {
            entity_kind: "node".to_string(),
            label: "Person".to_string(),
            properties: vec![PropertyConstraintDescriptor {
                property: "name".to_string(),
                declared_type: None,
                required: true,
                nullable: true,
            }],
        }],
    };

    std::fs::write(&path, encode_artifact_v5(&payload)).unwrap();

    let restored = read_artifact(&path).unwrap();

    assert_eq!(restored.source_lsn, 13);
    assert_eq!(restored.created_at_micros, 66);
    // Schema constraints survive the v5 -> v6 upgrade verbatim.
    assert_eq!(restored.schema_constraints.len(), 1);
    assert_eq!(restored.schema_constraints[0].label, "Person");
    // The pre-#3218-backup artifact carries no uniqueness constraints; the
    // upgrade From impl defaults them to empty.
    assert!(
        restored.unique_constraints.is_empty(),
        "v5 artifact must restore with empty unique constraints"
    );
}

// -----------------------------------------------------------------------
// Version-6 (pre-keyring-fold, Issue #3665) backup compatibility
// -----------------------------------------------------------------------

/// Encode a version-6 artifact byte-for-byte the way a pre-#3665 AletheiaDB
/// would have: `[MAGIC][version=6][zstd(bitcode(BackupPayloadV6))]`.
fn encode_artifact_v6(payload: &BackupPayloadV6) -> Vec<u8> {
    let encoded = bitcode::encode(payload);
    let compressed = zstd::encode_all(encoded.as_slice(), 3).unwrap();
    let mut out = Vec::with_capacity(6 + compressed.len());
    out.extend_from_slice(&BACKUP_MAGIC);
    out.extend_from_slice(&6u16.to_le_bytes());
    out.extend_from_slice(&compressed);
    out
}

/// T6: a version-6 (Issue #3218 era, pre-#3665) artifact -- the immediately
/// prior backup format this PR bumps -- must restore with `keyring_sidecar`
/// defaulting to empty (the field the v6 shape lacks), while its
/// `schema_constraints` and `unique_constraints` are preserved verbatim.
#[test]
fn read_artifact_accepts_legacy_v6_format() {
    use crate::core::constraint::{
        PropertyConstraintDescriptor, SchemaConstraintDescriptor, UniqueConstraintDescriptor,
    };

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("legacy_v6.albk");

    // The v6 shape uses the LIVE temporal/interner/graph structs (unchanged
    // since v4), so reuse the current empty payload's members.
    let empty = empty_payload();
    let payload = BackupPayloadV6 {
        created_at_micros: 77,
        source_lsn: 17,
        current_node_count: 0,
        current_edge_count: 0,
        node_version_count: 0,
        edge_version_count: 0,
        interner: empty.interner,
        graph: empty.graph,
        temporal: empty.temporal,
        schema_constraints: vec![SchemaConstraintDescriptor {
            entity_kind: "node".to_string(),
            label: "Person".to_string(),
            properties: vec![PropertyConstraintDescriptor {
                property: "name".to_string(),
                declared_type: None,
                required: true,
                nullable: true,
            }],
        }],
        unique_constraints: vec![UniqueConstraintDescriptor {
            label: "Person".to_string(),
            property: "email".to_string(),
        }],
    };

    std::fs::write(&path, encode_artifact_v6(&payload)).unwrap();

    let restored = read_artifact(&path).unwrap();

    assert_eq!(restored.source_lsn, 17);
    assert_eq!(restored.created_at_micros, 77);
    // Schema + uniqueness constraints survive the v6 -> v7 upgrade verbatim.
    assert_eq!(restored.schema_constraints.len(), 1);
    assert_eq!(restored.schema_constraints[0].label, "Person");
    assert_eq!(restored.unique_constraints.len(), 1);
    assert_eq!(restored.unique_constraints[0].property, "email");
    // The pre-#3665 artifact carries no keyring; the upgrade From impl
    // defaults it to empty (designated properties, if any, restore
    // sealed-unreadable).
    assert!(
        restored.keyring_sidecar.is_empty(),
        "v6 artifact must restore with an empty keyring sidecar"
    );
}

// -----------------------------------------------------------------------
// Version-7 (pre-vector-config, Issue #3890) backup compatibility
// -----------------------------------------------------------------------

/// Encode a version-7 artifact the way a pre-#3890 AletheiaDB did.
fn encode_artifact_v7(payload: &BackupPayloadV7) -> Vec<u8> {
    let encoded = bitcode::encode(payload);
    let compressed = zstd::encode_all(encoded.as_slice(), 3).unwrap();
    let mut out = Vec::with_capacity(6 + compressed.len());
    out.extend_from_slice(&BACKUP_MAGIC);
    out.extend_from_slice(&7u16.to_le_bytes());
    out.extend_from_slice(&compressed);
    out
}

/// A v7 artifact restores with no vector config. Its other fields stay.
#[test]
fn read_artifact_accepts_legacy_v7_format() {
    use crate::core::constraint::UniqueConstraintDescriptor;

    let dir = TempDir::new().unwrap();
    let path = dir.path().join("legacy_v7.albk");
    let empty = empty_payload();
    let payload = BackupPayloadV7 {
        created_at_micros: 78,
        source_lsn: 18,
        current_node_count: 0,
        current_edge_count: 0,
        node_version_count: 0,
        edge_version_count: 0,
        interner: empty.interner,
        graph: empty.graph,
        temporal: empty.temporal,
        schema_constraints: vec![],
        unique_constraints: vec![UniqueConstraintDescriptor {
            label: "Person".to_string(),
            property: "email".to_string(),
        }],
        keyring_sidecar: vec![1, 2, 3],
    };
    std::fs::write(&path, encode_artifact_v7(&payload)).unwrap();

    let restored = read_artifact(&path).unwrap();
    assert_eq!(restored.source_lsn, 18);
    assert_eq!(restored.created_at_micros, 78);
    assert_eq!(restored.unique_constraints.len(), 1);
    assert_eq!(restored.keyring_sidecar, vec![1, 2, 3]);
    assert!(restored.vector_indexes.is_empty());
}

/// The vector configs survive the v8 encode and decode.
#[test]
fn vector_index_configs_round_trip_through_artifact() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("vectors.albk");
    let db = crate::AletheiaDB::new().unwrap();
    db.enable_vector_index(
        "embedding",
        crate::index::vector::HnswConfig::new(3, crate::index::vector::DistanceMetric::DotProduct)
            .with_m(20),
    )
    .unwrap();
    db.enable_temporal_vector_index(
        "embedding",
        crate::index::vector::temporal::TemporalVectorConfig::default(),
    )
    .unwrap();
    let mut payload = empty_payload();
    payload.vector_indexes = db.export_vector_index_configs();
    assert_eq!(payload.vector_indexes.current.len(), 1);
    assert_eq!(payload.vector_indexes.temporal.len(), 1);

    write_artifact(&payload, &path, None).unwrap();
    let restored = read_artifact(&path).unwrap();
    assert_eq!(restored.vector_indexes, payload.vector_indexes);
}

/// A version-2 header whose payload does not decode as the frozen
/// `BackupPayloadV2` shape is a decode error, not a silent fallback.
#[test]
fn read_artifact_rejects_corrupt_v2_payload() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("corrupt_v2.albk");

    // Valid header claiming version 2, but the zstd payload holds bytes
    // that are not a bitcode-encoded BackupPayloadV2.
    let garbage = zstd::encode_all(&b"not a backup payload"[..], 3).unwrap();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&BACKUP_MAGIC);
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&garbage);
    std::fs::write(&path, &bytes).unwrap();

    let err = read_artifact(&path).unwrap_err();
    assert!(
        matches!(err, BackupError::Serialization(_)),
        "unexpected error: {err:?}"
    );
}

#[test]
fn read_artifact_rejects_future_version() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("future.albk");
    let mut bytes = encode_artifact(&empty_payload(), None).unwrap();
    // Corrupt the header to claim a version newer than this build supports.
    bytes[4..6].copy_from_slice(&(ENCRYPTED_BACKUP_FORMAT_VERSION + 1).to_le_bytes());
    std::fs::write(&path, &bytes).unwrap();

    let err = read_artifact(&path).unwrap_err();
    assert!(matches!(err, BackupError::IncompatibleVersion { .. }));
}

/// Regression test: the version dispatch must explicitly reject any
/// `found_version` it doesn't recognize (e.g. 0, or any value skipped by
/// a future release) rather than silently treating "not the legacy
/// version" as synonymous with "current version".
#[test]
fn read_artifact_rejects_unassigned_version_zero() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("zero.albk");
    let mut bytes = encode_artifact(&empty_payload(), None).unwrap();
    // Corrupt the header to claim an unassigned version (below the
    // legacy version-1 floor, not a valid value in either scheme).
    bytes[4..6].copy_from_slice(&0u16.to_le_bytes());
    std::fs::write(&path, &bytes).unwrap();

    let err = read_artifact(&path).unwrap_err();
    assert!(matches!(
        err,
        BackupError::IncompatibleVersion { found: 0, .. }
    ));
}

/// Every version the reader knows routes a body that is not that version's
/// payload shape to `Serialization`, never to another version's decoder.
#[test]
fn read_artifact_rejects_corrupt_payload_for_every_known_version() {
    let dir = TempDir::new().unwrap();
    let garbage = zstd::encode_all(&b"not a backup payload"[..], 3).unwrap();
    for version in 1..=BACKUP_FORMAT_VERSION {
        let path = dir.path().join(format!("corrupt_v{version}.albk"));
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&BACKUP_MAGIC);
        bytes.extend_from_slice(&version.to_le_bytes());
        bytes.extend_from_slice(&garbage);
        std::fs::write(&path, &bytes).unwrap();

        let err = read_artifact(&path).unwrap_err();
        assert!(
            matches!(err, BackupError::Serialization(_)),
            "version {version}: unexpected error {err:?}"
        );
    }
}

#[test]
fn read_artifact_missing_file_yields_io() {
    let dir = TempDir::new().unwrap();
    let err = read_artifact(&dir.path().join("absent.albk")).unwrap_err();
    assert!(
        matches!(err, BackupError::Io(_)),
        "unexpected error {err:?}"
    );
}

#[test]
fn write_artifact_reports_unwritable_target() {
    let dir = TempDir::new().unwrap();
    // The parent of the target is a regular file, so the atomic write fails.
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, b"").unwrap();
    let err = write_artifact(&empty_payload(), &blocker.join("out.albk"), None).unwrap_err();
    assert!(
        matches!(err, BackupError::Io(_)),
        "unexpected error {err:?}"
    );
}

/// A restore that cannot write one of its index files fails with `Io` and
/// leaves the `.restore-in-progress` sentinel, so `check_target_empty`
/// refuses a second restore over the half-written directory.
#[test]
fn materialize_failure_leaves_restore_sentinel() {
    type Blocked = fn(&IndexPersistenceManager) -> std::path::PathBuf;
    let cases: [(&str, Blocked); 4] = [
        ("interner", |m| m.interner_path()),
        ("graph", |m| m.graph_path().join("adjacency.idx")),
        ("temporal", |m| m.temporal_path().join("versions.idx")),
        ("manifest", |m| m.manifest_path()),
    ];
    for (name, blocked) in cases {
        let dir = TempDir::new().unwrap();
        let manager = IndexPersistenceManager::new(dir.path());
        manager.ensure_directories().unwrap();
        // A directory where the file must go makes that one write fail.
        std::fs::create_dir_all(blocked(&manager)).unwrap();

        let err = materialize_to_dir(&empty_payload(), dir.path(), None).unwrap_err();
        assert!(matches!(err, BackupError::Io(_)), "{name}: {err:?}");
        assert!(
            manager.indexes_path().join(".restore-in-progress").exists(),
            "{name}: sentinel must survive a failed restore"
        );
        assert!(
            check_target_empty(dir.path()).is_err(),
            "{name}: a second restore must be refused"
        );
    }
}

#[test]
fn materialize_into_a_file_path_yields_io() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("not_a_dir");
    std::fs::write(&file, b"").unwrap();
    let err = materialize_to_dir(&empty_payload(), &file, None).unwrap_err();
    assert!(
        matches!(err, BackupError::Io(_)),
        "unexpected error {err:?}"
    );
}

// ── Encrypted artifacts (Warden: backups of an encrypted database) ──────────

fn test_artifact_key(seed: u8) -> ArtifactKey {
    let mut bytes = zeroize::Zeroizing::new([0u8; 32]);
    bytes[0] = seed;
    bytes[7] = seed.wrapping_mul(3);
    ArtifactKey {
        cipher: Arc::new(crate::encryption::cipher::Aes256GcmCipher::new(&bytes)),
        key_version: 4,
        kdf: KeyDerivationAlgorithm::HkdfSha384,
    }
}

fn resolver_for(
    key: &ArtifactKey,
) -> impl Fn(KeyDerivationAlgorithm, Algorithm) -> Result<Arc<dyn Cipher>, BackupError> + '_ {
    move |kdf, algorithm| {
        assert_eq!(kdf, key.kdf, "the header must name the backup's KDF");
        assert_eq!(algorithm, Algorithm::Aes256Gcm);
        Ok(Arc::clone(&key.cipher))
    }
}

#[test]
fn encrypted_artifact_round_trips_and_reports_its_key() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("enc.albk");
    let key = test_artifact_key(1);
    write_artifact(&empty_payload(), &path, Some(&key)).unwrap();

    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[..4], &BACKUP_MAGIC);
    assert_eq!(
        u16::from_le_bytes([bytes[4], bytes[5]]),
        ENCRYPTED_BACKUP_FORMAT_VERSION
    );

    let resolve = resolver_for(&key);
    let (payload, opened) = read_artifact_with_key(&path, Some(&resolve)).unwrap();
    assert_eq!(payload.source_lsn, empty_payload().source_lsn);
    let opened = opened.expect("an encrypted artifact reports its key");
    assert_eq!(opened.key_version, 4);
    assert_eq!(opened.kdf, KeyDerivationAlgorithm::HkdfSha384);
    assert!(format!("{opened:?}").contains("key_version: 4"));
}

#[test]
fn encrypted_artifact_without_a_key_is_refused() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("enc.albk");
    write_artifact(&empty_payload(), &path, Some(&test_artifact_key(1))).unwrap();
    assert_eq!(
        read_artifact(&path).unwrap_err(),
        BackupError::EncryptedArtifact
    );
}

#[test]
fn encrypted_artifact_with_another_key_fails_decryption() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("enc.albk");
    write_artifact(&empty_payload(), &path, Some(&test_artifact_key(1))).unwrap();
    let other = test_artifact_key(2);
    let resolve = resolver_for(&other);
    assert!(matches!(
        read_artifact_with_key(&path, Some(&resolve)).unwrap_err(),
        BackupError::DecryptionFailed(_)
    ));
}

#[test]
fn encrypted_artifact_header_tampering_is_refused() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("enc.albk");
    let key = test_artifact_key(1);
    let good = encode_artifact(&empty_payload(), Some(&key)).unwrap();
    let permissive = |_: KeyDerivationAlgorithm, _: Algorithm| Ok(Arc::clone(&key.cipher));

    // An unknown KDF byte.
    let mut bytes = good.clone();
    bytes[6] = 0xEE;
    std::fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        read_artifact_with_key(&path, Some(&permissive)).unwrap_err(),
        BackupError::Corrupt(_)
    ));

    // A key generation edited in the AEIX header (authenticated as AAD).
    let mut bytes = good.clone();
    bytes[7 + 6] ^= 0x01;
    std::fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        read_artifact_with_key(&path, Some(&permissive)).unwrap_err(),
        BackupError::DecryptionFailed(_)
    ));

    // An unknown algorithm id.
    let mut bytes = good.clone();
    bytes[7 + 5] = 0xEE;
    std::fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        read_artifact_with_key(&path, Some(&permissive)).unwrap_err(),
        BackupError::Corrupt(_)
    ));

    // A version-9 header over a plaintext body.
    let mut bytes = encode_artifact(&empty_payload(), None).unwrap();
    bytes[4..6].copy_from_slice(&ENCRYPTED_BACKUP_FORMAT_VERSION.to_le_bytes());
    bytes.insert(6, 1);
    std::fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        read_artifact_with_key(&path, Some(&permissive)).unwrap_err(),
        BackupError::Corrupt(_)
    ));

    // A body cut off after the version.
    std::fs::write(&path, &good[..ARTIFACT_HEADER_LEN]).unwrap();
    assert!(matches!(
        read_artifact_with_key(&path, Some(&permissive)).unwrap_err(),
        BackupError::Corrupt(_)
    ));
}

#[test]
fn encrypted_materialize_writes_no_plaintext_index_file() {
    let dir = TempDir::new().unwrap();
    let key = test_artifact_key(5);
    materialize_to_dir(&empty_payload(), dir.path(), Some(&key)).unwrap();
    let manager = IndexPersistenceManager::new(dir.path());
    for path in [
        manager.interner_path(),
        manager.graph_path().join("adjacency.idx"),
        manager.temporal_path().join("versions.idx"),
        manager.manifest_path(),
    ] {
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            is_encrypted_index(&bytes),
            "{} must be written encrypted",
            path.display()
        );
        assert_eq!(index_file_key_version(&bytes), Some(4));
    }
}
