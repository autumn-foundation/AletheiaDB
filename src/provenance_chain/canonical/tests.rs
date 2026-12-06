use super::*;
use std::sync::Arc;

fn base() -> VersionHashInput {
    VersionHashInput {
        entity_kind: EntityKind::Node,
        entity_id: 1,
        version_id: 1,
        prev_version_id: None,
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
        properties: vec![("name".to_string(), PropertyValue::string("Alice"))],
    }
}

#[test]
fn distinct_label_produces_distinct_leaves() {
    let a = base();
    let mut b = base();
    b.label = "Company".to_string();
    assert_ne!(
        version_leaf(&a),
        version_leaf(&b),
        "a relabel must change the leaf (Issue #3351 finding 1)"
    );
}

#[test]
fn distinct_edge_endpoints_produce_distinct_leaves() {
    let mut a = base();
    a.entity_kind = EntityKind::Edge;
    a.source = Some(10);
    a.target = Some(20);
    let mut b = a.clone();
    b.target = Some(99); // rewire target
    assert_ne!(
        version_leaf(&a),
        version_leaf(&b),
        "an edge endpoint rewire must change the leaf (Issue #3351 finding 1)"
    );
    let mut c = a.clone();
    c.source = Some(99); // rewire source
    assert_ne!(version_leaf(&a), version_leaf(&c));
}

#[test]
fn tombstone_flag_produces_distinct_leaves() {
    let a = base();
    let mut b = base();
    b.is_tombstone = true;
    assert_ne!(
        version_leaf(&a),
        version_leaf(&b),
        "the tombstone flag must change the leaf (Issue #3351 finding 2)"
    );
}

#[test]
fn distinct_property_values_produce_distinct_leaves() {
    let a = base();
    let mut b = base();
    b.properties = vec![("name".to_string(), PropertyValue::string("Bob"))];
    assert_ne!(version_leaf(&a), version_leaf(&b));
}

#[test]
fn distinct_provenance_produces_distinct_leaves() {
    let a = base();
    let mut b = base();
    b.provenance = Some(ProvenanceHashInput {
        source: Some("csv".to_string()),
        ..Default::default()
    });
    assert_ne!(version_leaf(&a), version_leaf(&b));
}

#[test]
fn distinct_bitemporal_coords_produce_distinct_leaves() {
    let a = base();
    let mut b = base();
    b.valid_to = Some(999); // was open (None)
    assert_ne!(version_leaf(&a), version_leaf(&b));

    let mut c = base();
    c.transaction_from = Some(101);
    assert_ne!(version_leaf(&a), version_leaf(&c));
}

#[test]
fn property_order_independence() {
    let mut a = base();
    a.properties = vec![
        ("name".to_string(), PropertyValue::string("Alice")),
        ("age".to_string(), PropertyValue::Int(30)),
        ("city".to_string(), PropertyValue::string("NYC")),
    ];
    let mut b = base();
    b.properties = vec![
        ("city".to_string(), PropertyValue::string("NYC")),
        ("name".to_string(), PropertyValue::string("Alice")),
        ("age".to_string(), PropertyValue::Int(30)),
    ];
    assert_eq!(
        version_leaf(&a),
        version_leaf(&b),
        "reordering the same property map must not change the leaf"
    );
}

#[test]
fn bytes_and_string_with_same_underlying_bytes_differ() {
    // The exact boundary the audit Bytes fallback violated: a byte string and
    // a UTF-8 string over identical bytes must hash differently.
    let mut a = base();
    a.properties = vec![(
        "x".to_string(),
        PropertyValue::Bytes(Arc::from(&b"hello"[..])),
    )];
    let mut b = base();
    b.properties = vec![("x".to_string(), PropertyValue::string("hello"))];
    assert_ne!(version_leaf(&a), version_leaf(&b));
}

#[test]
fn tx_digest_is_order_and_count_dependent() {
    let l1 = version_leaf(&base());
    let mut other = base();
    other.version_id = 2;
    let l2 = version_leaf(&other);

    let d_12 = tx_digest(500, 7, &[l1, l2]);
    let d_21 = tx_digest(500, 7, &[l2, l1]);
    let d_1 = tx_digest(500, 7, &[l1]);
    assert_ne!(d_12, d_21, "leaf order must matter");
    assert_ne!(d_12, d_1, "leaf count must matter");

    // The full HLC commit timestamp (wallclock micros AND logical counter)
    // is bound into the digest; the tx id is not (Issue #3351 finding 4).
    assert_ne!(d_12, tx_digest(501, 7, &[l1, l2]));
    assert_ne!(d_12, tx_digest(500, 8, &[l1, l2]));
}

#[test]
fn genesis_digest_is_deterministic_and_input_sensitive() {
    assert_eq!(genesis_digest(10, 1000), genesis_digest(10, 1000));
    assert_ne!(genesis_digest(10, 1000), genesis_digest(11, 1000));
    assert_ne!(genesis_digest(10, 1000), genesis_digest(10, 1001));
}

#[test]
fn hex_round_trip() {
    let d = version_leaf(&base());
    let s = to_hex(&d);
    assert_eq!(s.len(), 64);
    assert_eq!(from_hex_32(&s), Some(d));
    assert_eq!(from_hex_32("nothex"), None);
    assert_eq!(from_hex_32("ab"), None); // too short
}

#[test]
fn entity_kind_tag_round_trip() {
    assert_eq!(
        EntityKind::from_tag(EntityKind::Node.tag()),
        Some(EntityKind::Node)
    );
    assert_eq!(
        EntityKind::from_tag(EntityKind::Edge.tag()),
        Some(EntityKind::Edge)
    );
    assert_eq!(EntityKind::from_tag(9), None);
}

#[test]
fn node_and_edge_with_same_ids_hash_differently() {
    let mut node = base();
    node.entity_kind = EntityKind::Node;
    let mut edge = base();
    edge.entity_kind = EntityKind::Edge;
    assert_ne!(version_leaf(&node), version_leaf(&edge));
}

#[test]
fn from_node_version_hashes() {
    use crate::core::id::{NodeId, VersionId};
    use crate::core::interning::GLOBAL_INTERNER;
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::BiTemporalInterval;

    let props = PropertyMapBuilder::new().insert("name", "Alice").build();
    let temporal = BiTemporalInterval::current(1000.into());
    let v = NodeVersion::new_anchor(
        VersionId::new(1).unwrap(),
        NodeId::new(10).unwrap(),
        temporal,
        GLOBAL_INTERNER.intern("Person").unwrap(),
        props,
    );
    let input = VersionHashInput::from(&v);
    assert_eq!(input.entity_kind, EntityKind::Node);
    assert_eq!(input.entity_id, 10);
    assert_eq!(input.properties.len(), 1);
    // Leaf is stable across repeated conversions.
    assert_eq!(
        version_leaf(&input),
        version_leaf(&VersionHashInput::from(&v))
    );
}
