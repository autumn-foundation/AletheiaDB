use super::*;
use crate::core::hlc::HybridTimestamp;
use crate::core::id::{EdgeId, NodeId};
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::{PropertyMap, PropertyMapBuilder, PropertyValue};
use proptest::prelude::*;

// Helper to generate InternedString
fn arb_interned_string() -> impl Strategy<Value = InternedString> {
    "[a-zA-Z0-9_]{1,10}".prop_map(|s| GLOBAL_INTERNER.intern(&s).unwrap())
}

// Helper to generate PropertyValue
fn arb_property_value() -> impl Strategy<Value = PropertyValue> {
    prop_oneof![
        Just(PropertyValue::Null),
        any::<bool>().prop_map(PropertyValue::Bool),
        any::<i64>().prop_map(PropertyValue::Int),
        any::<f64>().prop_map(PropertyValue::Float),
        "[a-zA-Z0-9]{0,20}".prop_map(|s| PropertyValue::string(&s)),
    ]
}

// Helper to generate PropertyMap
fn arb_property_map() -> impl Strategy<Value = PropertyMap> {
    prop::collection::vec(
        (
            "[a-z]{1,10}",        // Key
            arb_property_value(), // Value
        ),
        0..10, // Size
    )
    .prop_map(|entries| {
        let mut builder = PropertyMapBuilder::new();
        for (k, v) in entries {
            builder = builder.insert(&k, v);
        }
        builder.build()
    })
}

// Helper to generate Timestamp
fn arb_timestamp() -> impl Strategy<Value = Timestamp> {
    any::<i64>().prop_map(|t| HybridTimestamp::new_unchecked(t, 0))
}

// Helper to generate an OPTIONAL tombstone/retraction version id (Issue
// #3406). Generates both `Some(id)` and `None` so the `u64::MAX` absent
// sentinel is fuzzed alongside real ids. The `Some` range stays well below
// both the sentinel and `MAX_VALID_ID`, so a fuzzed id is never mistaken for
// the sentinel and always survives `VersionId::new` validation on parse.
fn arb_opt_version_id() -> impl Strategy<Value = Option<VersionId>> {
    prop_oneof![
        Just(None),
        (1u64..1_000_000u64).prop_map(|id| Some(VersionId::new_unchecked(id))),
    ]
}

// Helper to generate WalOperation
fn arb_wal_operation() -> impl Strategy<Value = WalOperation> {
    prop_oneof![
        // CreateNode
        (
            (1u64..u64::MAX).prop_map(|id| NodeId::new(id).unwrap()),
            arb_interned_string(),
            arb_property_map(),
            arb_timestamp()
        )
            .prop_map(|(node_id, label, properties, valid_from)| {
                WalOperation::CreateNode {
                    version_id: None,
                    node_id,
                    label,
                    properties,
                    valid_from,
                    provenance: None,
                }
            }),
        // DeleteNode (Issue #3406: fuzz BOTH a logged tombstone id AND the
        // `None`/sentinel case, so the u64::MAX absent encoding is exercised
        // through the estimate/serialize path too).
        (
            (1u64..u64::MAX).prop_map(|id| NodeId::new(id).unwrap()),
            arb_timestamp(),
            arb_opt_version_id(),
        )
            .prop_map(|(node_id, valid_from, version_id)| {
                WalOperation::DeleteNode {
                    node_id,
                    valid_from,
                    version_id,
                    provenance: None,
                }
            }),
        // Checkpoint
        (any::<u64>().prop_map(LSN), arb_timestamp())
            .prop_map(|(lsn, timestamp)| { WalOperation::Checkpoint { lsn, timestamp } }),
        // AbortTx (Issue #3799)
        (any::<u64>(), any::<u64>().prop_map(LSN))
            .prop_map(|(tx_id, begin_lsn)| { WalOperation::AbortTx { tx_id, begin_lsn } }),
        // DeclareUniqueConstraint
        (arb_interned_string(), arb_interned_string()).prop_map(|(label, property)| {
            WalOperation::DeclareUniqueConstraint { label, property }
        }),
        // DropUniqueConstraint
        (arb_interned_string(), arb_interned_string()).prop_map(|(label, property)| {
            WalOperation::DropUniqueConstraint { label, property }
        })
    ]
}

proptest! {
    #[test]
    fn test_estimate_capacity_is_upper_bound(
        op in arb_wal_operation(),
        lsn_val in any::<u64>()
    ) {
        let lsn = LSN(lsn_val);
        let timestamp = HybridTimestamp::new_unchecked(1000, 0); // Dummy timestamp for entry

        // Calculate estimate
        let estimated = estimate_entry_capacity(&op);

        // Perform actual serialization
        let mut buffer = Vec::new();
        serialize_operation_into(lsn, timestamp, &op, &mut buffer).unwrap();
        let actual = buffer.len();

        // Verify estimate >= actual
        // Note: Our estimate might be slightly larger due to conservative sizing, but never smaller
        prop_assert!(estimated >= actual, "Estimate {} < Actual {}", estimated, actual);

        // Verify estimate isn't wildly inaccurate (e.g. > 2x actual + constant overhead)
        // Small payloads might have high constant overhead relative to size, so be lenient
        if actual > 100 {
            prop_assert!(estimated <= actual * 2, "Estimate {} > 2x Actual {}", estimated, actual);
        }
    }

    /// Issue #3406: every delete/retract op's optional tombstone
    /// `version_id` — INCLUDING the `None` case (encoded as the u64::MAX
    /// sentinel) — round-trips serialize -> parse byte-for-byte. Fuzzing
    /// `None` alongside `Some(id)` ensures the sentinel is decoded back to
    /// `None` (not a spurious `Some(u64::MAX)`), and that the parser
    /// consumes exactly the bytes serialized.
    #[test]
    fn delete_retract_version_id_round_trips(
        id in 1u64..1_000_000u64,
        ts in 1i64..1_000_000_000_000i64,
        version_id in arb_opt_version_id(),
    ) {
        use crate::storage::wal::segment_reader::{parse_entry_at, WAL_VERSION_DESTRUCTIVE_PROVENANCE};
        let ts = HybridTimestamp::new_unchecked(ts, 0);
        let ops = [
            WalOperation::DeleteNode {
                node_id: NodeId::new(id).unwrap(),
                valid_from: ts,
                version_id,
                provenance: None,
            },
            WalOperation::DeleteEdge {
                edge_id: EdgeId::new(id).unwrap(),
                valid_from: ts,
                version_id,
                provenance: None,
            },
            WalOperation::RetractNode {
                node_id: NodeId::new(id).unwrap(),
                valid_to: ts,
                version_id,
                provenance: None,
            },
            WalOperation::RetractEdge {
                edge_id: EdgeId::new(id).unwrap(),
                valid_to: ts,
                version_id,
                provenance: None,
            },
        ];
        for op in ops {
            let entry = WalEntry::new(LSN(1), op.clone());
            let mut buffer = Vec::new();
            serialize_entry_into(&entry, &mut buffer).unwrap();
            let (parsed, consumed) =
                parse_entry_at(&buffer, 0, WAL_VERSION_DESTRUCTIVE_PROVENANCE).unwrap();
            prop_assert_eq!(consumed, buffer.len());
            prop_assert_eq!(parsed.operation, op);
        }
    }
}
