use super::*;
use crate::core::EdgeId;
use crate::core::NodeId;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::Timestamp;
use crate::storage::wal::entry::LSN; // Imported only for tests

/// Helper to create a test timestamp
fn test_timestamp() -> Timestamp {
    use crate::core::hlc::HybridTimestamp;
    HybridTimestamp::new_unchecked(1000000, 0)
}

#[test]
fn test_estimate_capacity_checkpoint() {
    // Checkpoint: op type (1) + lsn (8) + timestamp (12) = 21 bytes
    // Fixed overhead: LSN (8) + Timestamp (12) + Checksum (4) = 24 bytes
    // Total: 45 bytes
    let op = WalOperation::Checkpoint {
        lsn: LSN(1),
        timestamp: test_timestamp(),
    };

    let estimated = estimate_entry_capacity(&op);
    assert_eq!(estimated, 45, "Checkpoint should be exactly 45 bytes");

    // Verify by actually serializing
    let entry = WalEntry::new(LSN(1), op);
    let mut buffer = Vec::new();
    serialize_entry_into(&entry, &mut buffer).unwrap();
    assert!(
        buffer.len() <= estimated,
        "Actual size {} should not exceed estimate {}",
        buffer.len(),
        estimated
    );
}

#[test]
fn test_estimate_capacity_delete_node() {
    // DeleteNode: op type (1) + node_id (8) + valid_from (12) + version_id (8)
    // + absent-provenance presence byte (1, #3427) = 30 bytes
    // Fixed overhead: 24 bytes
    // Total: 54 bytes
    let op = WalOperation::DeleteNode {
        node_id: NodeId::new(1).unwrap(),
        valid_from: test_timestamp(),
        version_id: Some(VersionId::new(7).unwrap()),
        provenance: None,
    };

    let estimated = estimate_entry_capacity(&op);
    assert_eq!(estimated, 54, "DeleteNode should be exactly 54 bytes");

    // Verify by actually serializing
    let entry = WalEntry::new(LSN(1), op);
    let mut buffer = Vec::new();
    serialize_entry_into(&entry, &mut buffer).unwrap();
    assert!(
        buffer.len() <= estimated,
        "Actual size {} should not exceed estimate {}",
        buffer.len(),
        estimated
    );
}

#[test]
fn test_estimate_capacity_retract_node() {
    // RetractNode: op type (1) + node_id (8) + valid_to (12) + version_id (8)
    // + absent-provenance presence byte (1, #3427) = 30 bytes
    // Fixed overhead: 24 bytes => 54 total (same shape as DeleteNode).
    let op = WalOperation::RetractNode {
        node_id: NodeId::new(1).unwrap(),
        valid_to: test_timestamp(),
        version_id: Some(VersionId::new(7).unwrap()),
        provenance: None,
    };

    let estimated = estimate_entry_capacity(&op);
    assert_eq!(estimated, 54, "RetractNode should be exactly 54 bytes");

    let entry = WalEntry::new(LSN(1), op);
    let mut buffer = Vec::new();
    serialize_entry_into(&entry, &mut buffer).unwrap();
    assert!(
        buffer.len() <= estimated,
        "Actual size {} should not exceed estimate {}",
        buffer.len(),
        estimated
    );
}

#[test]
fn test_estimate_capacity_retract_edge() {
    // RetractEdge: op type (1) + edge_id (8) + valid_to (12) + version_id (8)
    // + absent-provenance presence byte (1, #3427) = 30 bytes
    // Fixed overhead: 24 bytes => 54 total (same shape as DeleteEdge).
    let op = WalOperation::RetractEdge {
        edge_id: EdgeId::new(1).unwrap(),
        valid_to: test_timestamp(),
        version_id: Some(VersionId::new(7).unwrap()),
        provenance: None,
    };

    let estimated = estimate_entry_capacity(&op);
    assert_eq!(estimated, 54, "RetractEdge should be exactly 54 bytes");

    let entry = WalEntry::new(LSN(1), op);
    let mut buffer = Vec::new();
    serialize_entry_into(&entry, &mut buffer).unwrap();
    assert!(
        buffer.len() <= estimated,
        "Actual size {} should not exceed estimate {}",
        buffer.len(),
        estimated
    );
}

#[test]
fn test_estimate_capacity_delete_edge() {
    // DeleteEdge: op type (1) + edge_id (8) + valid_from (12) + version_id (8)
    // + absent-provenance presence byte (1, #3427) = 30 bytes
    // Fixed overhead: 24 bytes
    // Total: 54 bytes
    let op = WalOperation::DeleteEdge {
        edge_id: EdgeId::new(1).unwrap(),
        valid_from: test_timestamp(),
        version_id: Some(VersionId::new(7).unwrap()),
        provenance: None,
    };

    let estimated = estimate_entry_capacity(&op);
    assert_eq!(estimated, 54, "DeleteEdge should be exactly 54 bytes");

    // Verify by actually serializing
    let entry = WalEntry::new(LSN(1), op);
    let mut buffer = Vec::new();
    serialize_entry_into(&entry, &mut buffer).unwrap();
    assert!(
        buffer.len() <= estimated,
        "Actual size {} should not exceed estimate {}",
        buffer.len(),
        estimated
    );
}

/// Issue #3427 (R5): `estimate_entry_capacity` for a destructive op carrying
/// a LARGE provenance bundle (long principal/source/note) must be an upper
/// bound on the actual serialized length, so the pre-allocated buffer never
/// reallocs mid-serialization.
#[test]
fn test_estimate_capacity_delete_node_with_large_provenance() {
    let big = "x".repeat(4096);
    let provenance = Provenance::builder()
        .source(big.clone())
        .note(big.clone())
        .correlation_id(big.clone())
        .principal(big)
        .confidence(0.5)
        .build()
        .unwrap();
    let op = WalOperation::DeleteNode {
        node_id: NodeId::new(1).unwrap(),
        valid_from: test_timestamp(),
        version_id: Some(VersionId::new(7).unwrap()),
        provenance: Some(provenance),
    };

    let estimated = estimate_entry_capacity(&op);
    let entry = WalEntry::new(LSN(1), op);
    let mut buffer = Vec::new();
    serialize_entry_into(&entry, &mut buffer).unwrap();
    assert!(
        estimated >= buffer.len(),
        "estimate {} must be >= actual serialized length {} (no under-alloc)",
        estimated,
        buffer.len()
    );
}

#[test]
fn test_estimate_capacity_create_node_empty_properties() {
    // CreateNode with empty properties, no provenance:
    // Fixed: 24 bytes (LSN + Timestamp + Checksum)
    // op type (1) + node_id (8) + version_id (8, #4143) + label ([len:4]["test":4] = 8, #3506)
    // + properties (4 for empty count) + valid_from (12)
    // + provenance presence byte (1, absent)
    // = 24 + 1 + 8 + 8 + 8 + 4 + 12 + 1 = 66 bytes
    let op = WalOperation::CreateNode {
        version_id: None,
        node_id: NodeId::new(1).unwrap(),
        label: GLOBAL_INTERNER.intern("test").unwrap(),
        properties: PropertyMapBuilder::new().build(),
        valid_from: test_timestamp(),
        provenance: None,
    };

    let estimated = estimate_entry_capacity(&op);
    assert_eq!(
        estimated, 66,
        "CreateNode with empty properties (no provenance) should be 66 bytes \
             (label is now length-prefixed UTF-8, #3506)"
    );

    // Verify by actually serializing
    let entry = WalEntry::new(LSN(1), op);
    let mut buffer = Vec::new();
    serialize_entry_into(&entry, &mut buffer).unwrap();
    assert!(
        buffer.len() <= estimated,
        "Actual size {} should not exceed estimate {}",
        buffer.len(),
        estimated
    );
}

#[test]
fn test_estimate_capacity_create_node_with_properties() {
    // CreateNode with properties
    let properties = PropertyMapBuilder::new()
        .insert("name", "Alice")
        .insert("age", 30)
        .insert("score", 95.5)
        .build();

    let op = WalOperation::CreateNode {
        version_id: None,
        node_id: NodeId::new(1).unwrap(),
        label: GLOBAL_INTERNER.intern("Person").unwrap(),
        properties,
        valid_from: test_timestamp(),
        provenance: None,
    };

    let estimated = estimate_entry_capacity(&op);

    // Verify by actually serializing
    let entry = WalEntry::new(LSN(1), op);
    let mut buffer = Vec::new();
    serialize_entry_into(&entry, &mut buffer).unwrap();

    assert!(
        buffer.len() <= estimated,
        "Actual size {} should not exceed estimate {}",
        buffer.len(),
        estimated
    );

    // The estimate should be reasonably close (not wildly over-allocated)
    let overhead_ratio = estimated as f64 / buffer.len() as f64;
    assert!(
        overhead_ratio <= 1.5,
        "Estimate {} should not be more than 50% over actual size {}",
        estimated,
        buffer.len()
    );
}

#[test]
fn test_estimate_capacity_create_edge() {
    // CreateEdge with properties
    let properties = PropertyMapBuilder::new()
        .insert("weight", 1.5)
        .insert("type", "FRIEND")
        .build();

    let op = WalOperation::CreateEdge {
        version_id: None,
        edge_id: EdgeId::new(1).unwrap(),
        source: NodeId::new(1).unwrap(),
        target: NodeId::new(2).unwrap(),
        label: GLOBAL_INTERNER.intern("KNOWS").unwrap(),
        properties,
        valid_from: test_timestamp(),
        provenance: None,
    };

    let estimated = estimate_entry_capacity(&op);

    // Verify by actually serializing
    let entry = WalEntry::new(LSN(1), op);
    let mut buffer = Vec::new();
    serialize_entry_into(&entry, &mut buffer).unwrap();

    assert!(
        buffer.len() <= estimated,
        "Actual size {} should not exceed estimate {}",
        buffer.len(),
        estimated
    );

    let overhead_ratio = estimated as f64 / buffer.len() as f64;
    assert!(
        overhead_ratio <= 1.5,
        "Estimate {} should not be more than 50% over actual size {}",
        estimated,
        buffer.len()
    );
}

#[test]
fn test_estimate_capacity_with_vector_property() {
    // CreateNode with vector property
    let embedding = vec![0.1, 0.2, 0.3, 0.4];
    let properties = PropertyMapBuilder::new()
        .insert_vector("embedding", &embedding)
        .build();

    let op = WalOperation::CreateNode {
        version_id: None,
        node_id: NodeId::new(1).unwrap(),
        label: GLOBAL_INTERNER.intern("Document").unwrap(),
        properties,
        valid_from: test_timestamp(),
        provenance: None,
    };

    let estimated = estimate_entry_capacity(&op);

    // Verify by actually serializing
    let entry = WalEntry::new(LSN(1), op);
    let mut buffer = Vec::new();
    serialize_entry_into(&entry, &mut buffer).unwrap();

    assert!(
        buffer.len() <= estimated,
        "Actual size {} should not exceed estimate {}",
        buffer.len(),
        estimated
    );

    let overhead_ratio = estimated as f64 / buffer.len() as f64;
    assert!(
        overhead_ratio <= 1.5,
        "Estimate {} should not be more than 50% over actual size {}",
        estimated,
        buffer.len()
    );
}

#[test]
fn test_estimate_capacity_large_properties() {
    // Test with large property map to ensure estimate handles it
    let mut builder = PropertyMapBuilder::new();
    for i in 0..50 {
        builder = builder.insert(&format!("key_{i}"), i);
    }
    let properties = builder.build();

    let op = WalOperation::UpdateNode {
        node_id: NodeId::new(1).unwrap(),
        version_id: crate::core::VersionId::new(1).unwrap(),
        label: GLOBAL_INTERNER.intern("LargeNode").unwrap(),
        properties,
        valid_from: test_timestamp(),
        provenance: None,
    };

    let estimated = estimate_entry_capacity(&op);

    // Verify by actually serializing
    let entry = WalEntry::new(LSN(1), op);
    let mut buffer = Vec::new();
    serialize_entry_into(&entry, &mut buffer).unwrap();

    assert!(
        buffer.len() <= estimated,
        "Actual size {} should not exceed estimate {}",
        buffer.len(),
        estimated
    );

    let overhead_ratio = estimated as f64 / buffer.len() as f64;
    assert!(
        overhead_ratio <= 1.5,
        "Estimate {} should not be more than 50% over actual size {}",
        estimated,
        buffer.len()
    );
}

// ===================================================================
// Issue #3506 — labels serialized as length-prefixed UTF-8 (write side)
// ===================================================================

/// The serialized CreateNode payload must contain the label's UTF-8 bytes
/// (`[len:u32-LE]["Person"]`), not a raw 4-byte interner id. This is the
/// observable write-side change: the label string is now self-describing
/// and survives any interner layout.
#[test]
fn create_node_serializes_label_as_utf8_string() {
    let op = WalOperation::CreateNode {
        version_id: None,
        node_id: NodeId::new(1).unwrap(),
        label: GLOBAL_INTERNER.intern("Person3506Node").unwrap(),
        properties: PropertyMapBuilder::new().build(),
        valid_from: test_timestamp(),
        provenance: None,
    };
    let mut buffer = Vec::new();
    serialize_operation_into(LSN(1), test_timestamp(), &op, &mut buffer).unwrap();

    let needle = b"Person3506Node";
    let contains = buffer.windows(needle.len()).any(|w| w == needle);
    assert!(
        contains,
        "serialized CreateNode must embed the UTF-8 label string, not a raw id"
    );

    // The length prefix (LE u32) for the label must precede the bytes.
    let label_bytes = needle;
    let len_prefix = (label_bytes.len() as u32).to_le_bytes();
    let mut framed = Vec::new();
    framed.extend_from_slice(&len_prefix);
    framed.extend_from_slice(label_bytes);
    assert!(
        buffer.windows(framed.len()).any(|w| w == framed.as_slice()),
        "label must be length-prefixed UTF-8 [len][bytes]"
    );
}

/// The two unique-constraint ops carry TWO label strings (label + property);
/// both must be serialized as UTF-8.
#[test]
fn constraint_ops_serialize_both_labels_as_utf8() {
    for op in [
        WalOperation::DeclareUniqueConstraint {
            label: GLOBAL_INTERNER.intern("Cust3506").unwrap(),
            property: GLOBAL_INTERNER.intern("email3506").unwrap(),
        },
        WalOperation::DropUniqueConstraint {
            label: GLOBAL_INTERNER.intern("Cust3506").unwrap(),
            property: GLOBAL_INTERNER.intern("email3506").unwrap(),
        },
    ] {
        let mut buffer = Vec::new();
        serialize_operation_into(LSN(1), test_timestamp(), &op, &mut buffer).unwrap();
        for needle in [b"Cust3506".as_slice(), b"email3506".as_slice()] {
            assert!(
                buffer.windows(needle.len()).any(|w| w == needle),
                "constraint op must embed UTF-8 label/property strings"
            );
        }
    }
}

/// `estimate_entry_capacity` must account for the variable UTF-8 length of a
/// long / multi-byte label — the pre-allocation must be >= the actual
/// serialized size so the hot path never under-allocates (T6).
#[test]
fn estimate_capacity_covers_long_multibyte_label() {
    // A multi-byte (non-ASCII) label longer than the old fixed 4-byte slot.
    let long_label = "Ключ-Étiquette-🏷️-VeryLongLabelName-3506";
    let ops = [
        WalOperation::CreateNode {
            version_id: None,
            node_id: NodeId::new(1).unwrap(),
            label: GLOBAL_INTERNER.intern(long_label).unwrap(),
            properties: PropertyMapBuilder::new().build(),
            valid_from: test_timestamp(),
            provenance: None,
        },
        WalOperation::CreateEdge {
            version_id: None,
            edge_id: EdgeId::new(1).unwrap(),
            source: NodeId::new(1).unwrap(),
            target: NodeId::new(2).unwrap(),
            label: GLOBAL_INTERNER.intern(long_label).unwrap(),
            properties: PropertyMapBuilder::new().build(),
            valid_from: test_timestamp(),
            provenance: None,
        },
        WalOperation::UpdateNode {
            node_id: NodeId::new(1).unwrap(),
            version_id: VersionId::new(1).unwrap(),
            label: GLOBAL_INTERNER.intern(long_label).unwrap(),
            properties: PropertyMapBuilder::new().build(),
            valid_from: test_timestamp(),
            provenance: None,
        },
        WalOperation::UpdateEdge {
            edge_id: EdgeId::new(1).unwrap(),
            version_id: VersionId::new(1).unwrap(),
            label: GLOBAL_INTERNER.intern(long_label).unwrap(),
            properties: PropertyMapBuilder::new().build(),
            valid_from: test_timestamp(),
            provenance: None,
        },
        WalOperation::DeclareUniqueConstraint {
            label: GLOBAL_INTERNER.intern(long_label).unwrap(),
            property: GLOBAL_INTERNER.intern(long_label).unwrap(),
        },
    ];
    for op in ops {
        let estimated = estimate_entry_capacity(&op);
        let mut buffer = Vec::new();
        serialize_operation_into(LSN(1), test_timestamp(), &op, &mut buffer).unwrap();
        // estimate_entry_capacity includes the 24-byte fixed overhead
        // (LSN+ts+checksum) that serialize_operation_into also writes.
        assert!(
            estimated >= buffer.len(),
            "estimate {estimated} must cover actual serialized size {} for {op:?}",
            buffer.len()
        );
    }
}

/// Issue #3506 — write-side corruption guard: serializing a label whose
/// interner id does not resolve (a foreign / dangling `InternedString`) must
/// fail with a structured `InconsistentState` error naming the offending id,
/// rather than silently emitting a garbage label into the WAL.
#[test]
fn serialize_operation_rejects_unresolvable_label() {
    // A raw id far beyond anything the process-global interner has allocated;
    // `resolve_with` returns `None`, driving `serialize_label_str`'s error arm.
    let bogus = InternedString::from_raw(u32::MAX);
    let op = WalOperation::CreateNode {
        version_id: None,
        node_id: NodeId::new(1).unwrap(),
        label: bogus,
        properties: PropertyMapBuilder::new().build(),
        valid_from: test_timestamp(),
        provenance: None,
    };
    let mut buffer = Vec::new();
    let err = serialize_operation_into(LSN(1), test_timestamp(), &op, &mut buffer)
        .expect_err("unresolvable label must fail serialization");
    match err {
        crate::core::error::Error::Storage(
            crate::core::error::StorageError::InconsistentState { reason },
        ) => {
            assert!(
                reason.contains("not found in interner") && reason.contains(&u32::MAX.to_string()),
                "unexpected InconsistentState reason: {reason}"
            );
        }
        other => panic!("expected InconsistentState, got {other:?}"),
    }
}

/// Issue #3506 — the constraint ops carry two labels; an unresolvable
/// *property* id (second label slot) must also surface the write-side
/// `InconsistentState` guard, and `label_serialized_size` must fall back to
/// its `4` length-prefix estimate for such an id without panicking.
#[test]
fn serialize_constraint_rejects_unresolvable_property_and_size_falls_back() {
    let good_label = GLOBAL_INTERNER.intern("Cust3506Guard").unwrap();
    let bogus_property = InternedString::from_raw(u32::MAX);

    // label_serialized_size falls back to `4` (bare length prefix) for an
    // unresolvable id — the pre-allocation hint must not panic.
    assert_eq!(label_serialized_size(bogus_property), 4);

    let op = WalOperation::DeclareUniqueConstraint {
        label: good_label,
        property: bogus_property,
    };
    let mut buffer = Vec::new();
    let err = serialize_operation_into(LSN(1), test_timestamp(), &op, &mut buffer)
        .expect_err("unresolvable constraint property must fail serialization");
    assert!(
        matches!(
            err,
            crate::core::error::Error::Storage(
                crate::core::error::StorageError::InconsistentState { .. }
            )
        ),
        "expected InconsistentState, got {err:?}"
    );
}
