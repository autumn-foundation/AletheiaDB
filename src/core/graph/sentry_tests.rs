use super::*;
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_matches_label_robustness() {
    // Create a Node with a raw InternedString that doesn't exist.
    // This exercises the `unwrap_or(false)` path in `matches_label`.
    let raw_label = InternedString::from_raw(u32::MAX - 5);
    let node = Node::new(
        NodeId::new(1).unwrap(),
        raw_label,
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    // Should return false, not panic or error.
    assert!(
        !node.has_label_str("AnyString"),
        "has_label_str should return false for invalid label ID"
    );
}

#[test]
fn test_matches_label_mismatch() {
    // 🛡️ Sentry Test: Verify `matches_label` correctly returns false when checking a valid
    // label against a different string. This kills the mutant replacing `matches_label`
    // return value with `true`.
    let label = GLOBAL_INTERNER.intern("User").unwrap();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    assert!(
        !node.has_label_str("Admin"),
        "matches_label should return false when checking against a different label"
    );
}

#[test]
fn test_node_with_metadata() {
    // 🛡️ Sentry Test: Verify Node::with_metadata correctly stores metadata.
    // This targets mutants where the metadata argument is ignored and replaced with default.
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let props = PropertyMapBuilder::new().build();
    let tx_id = crate::core::id::TxId::new(123);
    let timestamp = crate::core::temporal::Timestamp::from(456);
    let metadata = crate::core::version::VersionMetadata::new(tx_id, timestamp);

    let node = Node::with_metadata(
        NodeId::new(1).unwrap(),
        label,
        props,
        VersionId::new(10).unwrap(),
        metadata,
    );

    assert_eq!(
        node.metadata, metadata,
        "Node::with_metadata should store the provided metadata"
    );
    assert_eq!(node.metadata.created_by_tx, tx_id);
    assert_eq!(node.metadata.commit_timestamp, Some(timestamp));
}

#[test]
fn test_edge_with_metadata() {
    // 🛡️ Sentry Test: Verify Edge::with_metadata correctly stores metadata.
    // This targets mutants where the metadata argument is ignored and replaced with default.
    let label = GLOBAL_INTERNER.intern("KNOWS").unwrap();
    let props = PropertyMapBuilder::new().build();
    let tx_id = crate::core::id::TxId::new(789);
    let timestamp = crate::core::temporal::Timestamp::from(1000);
    let metadata = crate::core::version::VersionMetadata::new(tx_id, timestamp);

    let edge = Edge::with_metadata(
        EdgeId::new(1).unwrap(),
        label,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        props,
        VersionId::new(1).unwrap(),
        metadata,
    );

    assert_eq!(
        edge.metadata, metadata,
        "Edge::with_metadata should store the provided metadata"
    );
    assert_eq!(edge.metadata.created_by_tx, tx_id);
    assert_eq!(edge.metadata.commit_timestamp, Some(timestamp));
}

#[test]
fn test_get_property_behavior() {
    // 🛡️ Sentry Test: Kill mutants returning `None` or `Some(Default::default())` from `get_property`.
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let mut props = PropertyMapBuilder::new();
    props = props.insert("age", 42);
    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        props.build(),
        VersionId::new(1).unwrap(),
    );

    // Positive check: Must return the exact property value (not a default like 0 or None).
    let age_prop = node
        .get_property("age")
        .expect("Should find 'age' property");
    assert_eq!(
        age_prop.as_int(),
        Some(42),
        "get_property must return the exact stored value"
    );

    // Negative check: Must return None for missing properties.
    assert!(
        node.get_property("missing").is_none(),
        "get_property must return None for missing key"
    );

    let mut edge_props = PropertyMapBuilder::new();
    edge_props = edge_props.insert("weight", 42.5);
    let edge = Edge::new(
        EdgeId::new(1).unwrap(),
        label,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        edge_props.build(),
        VersionId::new(1).unwrap(),
    );

    let weight_prop = edge
        .get_property("weight")
        .expect("Should find 'weight' property");
    assert_eq!(
        weight_prop.as_float(),
        Some(42.5),
        "Edge::get_property must return the exact stored value"
    );
    assert!(
        edge.get_property("missing").is_none(),
        "Edge::get_property must return None for missing key"
    );
}

#[test]
fn test_has_label_behavior() {
    // 🛡️ Sentry Test: Kill mutants replacing `==` with `!=` or returning `true`/`false` in `has_label`.
    let label_a = GLOBAL_INTERNER.intern("TypeA").unwrap();
    let label_b = GLOBAL_INTERNER.intern("TypeB").unwrap();

    let node = Node::new(
        NodeId::new(1).unwrap(),
        label_a,
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    assert!(
        node.has_label(label_a),
        "has_label must return true for exact match"
    );
    assert!(
        !node.has_label(label_b),
        "has_label must return false for mismatch"
    );

    let edge = Edge::new(
        EdgeId::new(1).unwrap(),
        label_a,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    assert!(
        edge.has_label(label_a),
        "Edge::has_label must return true for exact match"
    );
    assert!(
        !edge.has_label(label_b),
        "Edge::has_label must return false for mismatch"
    );
}

#[test]
fn test_has_label_str_behavior() {
    // 🛡️ Sentry Test: Kill mutants returning `true`/`false` in `has_label_str`.
    let label = GLOBAL_INTERNER.intern("TargetLabel").unwrap();

    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    assert!(
        node.has_label_str("TargetLabel"),
        "has_label_str must return true for exact match"
    );
    assert!(
        !node.has_label_str("OtherLabel"),
        "has_label_str must return false for mismatch"
    );

    let edge = Edge::new(
        EdgeId::new(1).unwrap(),
        label,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    assert!(
        edge.has_label_str("TargetLabel"),
        "Edge::has_label_str must return true for exact match"
    );
    assert!(
        !edge.has_label_str("OtherLabel"),
        "Edge::has_label_str must return false for mismatch"
    );
}

#[test]
fn test_matches_label_behavior() {
    // 🛡️ Sentry Test: Kill mutants replacing `==` with `!=` or returning `true`/`false` in `matches_label`.
    let label_id = GLOBAL_INTERNER.intern("MatchMe").unwrap();

    // Direct test of the matches_label function
    assert!(
        super::matches_label(label_id, "MatchMe"),
        "matches_label must return true for match"
    );
    assert!(
        !super::matches_label(label_id, "DoNotMatch"),
        "matches_label must return false for mismatch"
    );
}

#[test]
fn test_debug_format_not_empty() {
    // 🛡️ Sentry Test: Kill mutants replacing `fmt` body with `Ok(Default::default())`.
    let label = GLOBAL_INTERNER.intern("DebugLabel").unwrap();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    let node_debug = format!("{:?}", node);
    assert!(
        !node_debug.is_empty(),
        "Node debug format must not be empty"
    );
    // Ok(Default::default()) results in an empty string from format!("{:?}") or similar empty state
    // We explicitly assert length > 0
    assert!(
        node_debug.len() > 10,
        "Node debug format must contain structured data"
    );

    let edge = Edge::new(
        EdgeId::new(1).unwrap(),
        label,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    let edge_debug = format!("{:?}", edge);
    assert!(
        !edge_debug.is_empty(),
        "Edge debug format must not be empty"
    );
    assert!(
        edge_debug.len() > 10,
        "Edge debug format must contain structured data"
    );
}
