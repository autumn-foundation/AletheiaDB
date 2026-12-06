use super::*;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_node_creation() {
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let props = PropertyMapBuilder::new()
        .insert("name", "Alice")
        .insert("age", 30i64)
        .build();

    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        props,
        VersionId::new(100).unwrap(),
    );

    assert_eq!(node.id, NodeId::new(1).unwrap());
    assert_eq!(node.label, label);
    assert_eq!(node.current_version, VersionId::new(100).unwrap());
    assert_eq!(
        node.get_property("name").and_then(|v| v.as_str()),
        Some("Alice")
    );
    assert_eq!(node.get_property("age").and_then(|v| v.as_int()), Some(30));
    assert_eq!(node.metadata, VersionMetadata::default());
}

#[test]
fn test_node_has_label() {
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let other_label = GLOBAL_INTERNER.intern("Company").unwrap();

    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    assert!(node.has_label(label));
    assert!(!node.has_label(other_label));
}

#[test]
fn test_edge_creation() {
    let label = GLOBAL_INTERNER.intern("KNOWS").unwrap();
    let props = PropertyMapBuilder::new().insert("since", 2020i64).build();

    let edge = Edge::new(
        EdgeId::new(1).unwrap(),
        label,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        props,
        VersionId::new(100).unwrap(),
    );

    assert_eq!(edge.id, EdgeId::new(1).unwrap());
    assert_eq!(edge.label, label);
    assert_eq!(edge.source, NodeId::new(1).unwrap());
    assert_eq!(edge.target, NodeId::new(2).unwrap());
    assert_eq!(edge.current_version, VersionId::new(100).unwrap());
    assert_eq!(
        edge.get_property("since").and_then(|v| v.as_int()),
        Some(2020)
    );
    assert_eq!(edge.metadata, VersionMetadata::default());
}

#[test]
fn test_edge_connects() {
    let edge = Edge::new(
        EdgeId::new(1).unwrap(),
        GLOBAL_INTERNER.intern("KNOWS").unwrap(),
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    assert!(edge.connects(NodeId::new(1).unwrap(), NodeId::new(2).unwrap()));
    assert!(!edge.connects(NodeId::new(2).unwrap(), NodeId::new(1).unwrap()));
    assert!(!edge.connects(NodeId::new(1).unwrap(), NodeId::new(3).unwrap()));
}

#[test]
fn test_node_has_label_str() {
    // Create a node with a "Person" label
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    // Test 1: Should return true for matching label (already interned)
    assert!(
        node.has_label_str("Person"),
        "Should return true for matching label"
    );

    // Test 2: Should return false for non-matching label (but previously interned)
    GLOBAL_INTERNER.intern("Company").unwrap();
    assert!(
        !node.has_label_str("Company"),
        "Should return false for non-matching label"
    );

    // Test 3: Should return false for label that was never interned
    // This is the key behavior - we don't pollute the interner
    assert!(
        !node.has_label_str("NeverInterned"),
        "Should return false for label that was never interned"
    );

    // Test 4: Verify the interner was NOT polluted
    assert!(
        GLOBAL_INTERNER.get_id("NeverInterned").is_none(),
        "Interner should not contain 'NeverInterned' after has_label_str call"
    );
}

#[test]
fn test_edge_has_label_str() {
    // Create an edge with a "KNOWS" label
    let label = GLOBAL_INTERNER.intern("KNOWS").unwrap();
    let edge = Edge::new(
        EdgeId::new(1).unwrap(),
        label,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    // Test 1: Should return true for matching label (already interned)
    assert!(
        edge.has_label_str("KNOWS"),
        "Should return true for matching label"
    );

    // Test 2: Should return false for non-matching label (but previously interned)
    GLOBAL_INTERNER.intern("LIKES").unwrap();
    assert!(
        !edge.has_label_str("LIKES"),
        "Should return false for non-matching label"
    );

    // Test 3: Should return false for label that was never interned
    // This is the key behavior - we don't pollute the interner
    assert!(
        !edge.has_label_str("NeverInternedEdge"),
        "Should return false for label that was never interned"
    );

    // Test 4: Verify the interner was NOT polluted
    assert!(
        GLOBAL_INTERNER.get_id("NeverInternedEdge").is_none(),
        "Interner should not contain 'NeverInternedEdge' after has_label_str call"
    );
}

#[test]
fn test_node_debug() {
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        label,
        PropertyMapBuilder::new().insert("name", "Alice").build(),
        VersionId::new(1).unwrap(),
    );

    let debug_str = format!("{:?}", node);
    assert!(
        debug_str.contains("Person"),
        "Debug output should contain resolved label"
    );
    assert!(
        debug_str.contains("Alice"),
        "Debug output should contain property value"
    );
}

#[test]
fn test_node_debug_fallback() {
    // Create a Node with a raw InternedString that doesn't exist in the interner
    // InternedString(u32::MAX) is extremely unlikely to exist
    let raw_label = InternedString::from_raw(u32::MAX);
    let node = Node::new(
        NodeId::new(99).unwrap(),
        raw_label,
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    let debug_str = format!("{:?}", node);
    // Should fallback to InternedString(4294967295)
    assert!(
        debug_str.contains("InternedString(4294967295)"),
        "Debug output should fallback to raw ID for unknown label"
    );
}

#[test]
fn test_edge_debug() {
    let label = GLOBAL_INTERNER.intern("KNOWS").unwrap();
    let edge = Edge::new(
        EdgeId::new(10).unwrap(),
        label,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMapBuilder::new().insert("since", 2024).build(),
        VersionId::new(1).unwrap(),
    );

    let debug_str = format!("{:?}", edge);
    assert!(
        debug_str.contains("KNOWS"),
        "Debug output should contain resolved label"
    );
    assert!(
        debug_str.contains("2024"),
        "Debug output should contain property value"
    );
}

#[test]
fn test_edge_debug_fallback() {
    // Create an Edge with a raw InternedString that doesn't exist
    let raw_label = InternedString::from_raw(u32::MAX - 1);
    let edge = Edge::new(
        EdgeId::new(10).unwrap(),
        raw_label,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    let debug_str = format!("{:?}", edge);
    assert!(
        debug_str.contains("InternedString(4294967294)"),
        "Debug output should fallback to raw ID for unknown label"
    );
}

#[test]
fn test_node_with_metadata() {
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let props = PropertyMapBuilder::new().build();
    let metadata = VersionMetadata::new(
        crate::core::id::TxId::new(123),
        crate::core::temporal::Timestamp::from(456),
    );

    let node = Node::with_metadata(
        NodeId::new(1).unwrap(),
        label,
        props,
        VersionId::new(1).unwrap(),
        metadata,
    );

    assert_eq!(node.metadata, metadata);
    assert_ne!(node.metadata, VersionMetadata::default());
}

#[test]
fn test_edge_with_metadata() {
    let label = GLOBAL_INTERNER.intern("KNOWS").unwrap();
    let props = PropertyMapBuilder::new().build();
    let metadata = VersionMetadata::new(
        crate::core::id::TxId::new(789),
        crate::core::temporal::Timestamp::from(999),
    );

    let edge = Edge::with_metadata(
        EdgeId::new(1).unwrap(),
        label,
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        props,
        VersionId::new(1).unwrap(),
        metadata,
    );

    assert_eq!(edge.metadata, metadata);
    assert_ne!(edge.metadata, VersionMetadata::default());
}

#[test]
fn test_edge_connects_source_mismatch() {
    let edge = Edge::new(
        EdgeId::new(1).unwrap(),
        GLOBAL_INTERNER.intern("KNOWS").unwrap(),
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    // Correct: source 1, target 2
    assert!(edge.connects(NodeId::new(1).unwrap(), NodeId::new(2).unwrap()));

    // Mismatch source, match target
    assert!(
        !edge.connects(NodeId::new(3).unwrap(), NodeId::new(2).unwrap()),
        "Should return false when source mismatches even if target matches"
    );
}

#[test]
fn test_edge_connects_exhaustive() {
    // 🛡️ Sentry Test: Kill mutants replacing `==` with `!=` or returning `true`/`false` or mutating `&&` to `||` in `connects`.
    let edge = Edge::new(
        EdgeId::new(1).unwrap(),
        GLOBAL_INTERNER.intern("KNOWS").unwrap(),
        NodeId::new(10).unwrap(),
        NodeId::new(20).unwrap(),
        PropertyMapBuilder::new().build(),
        VersionId::new(1).unwrap(),
    );

    // Match both
    assert!(
        edge.connects(NodeId::new(10).unwrap(), NodeId::new(20).unwrap()),
        "Should return true for exact match"
    );

    // Mismatch both
    assert!(
        !edge.connects(NodeId::new(11).unwrap(), NodeId::new(21).unwrap()),
        "Should return false for complete mismatch"
    );

    // Match source, mismatch target
    assert!(
        !edge.connects(NodeId::new(10).unwrap(), NodeId::new(21).unwrap()),
        "Should return false when target mismatches"
    );

    // Mismatch source, match target
    assert!(
        !edge.connects(NodeId::new(11).unwrap(), NodeId::new(20).unwrap()),
        "Should return false when source mismatches"
    );
}
