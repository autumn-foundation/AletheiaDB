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
        version_leaf(ChainHashAlgorithm::Sha256, &a),
        version_leaf(ChainHashAlgorithm::Sha256, &b),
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
        version_leaf(ChainHashAlgorithm::Sha256, &a),
        version_leaf(ChainHashAlgorithm::Sha256, &b),
        "an edge endpoint rewire must change the leaf (Issue #3351 finding 1)"
    );
    let mut c = a.clone();
    c.source = Some(99); // rewire source
    assert_ne!(
        version_leaf(ChainHashAlgorithm::Sha256, &a),
        version_leaf(ChainHashAlgorithm::Sha256, &c)
    );
}

#[test]
fn tombstone_flag_produces_distinct_leaves() {
    let a = base();
    let mut b = base();
    b.is_tombstone = true;
    assert_ne!(
        version_leaf(ChainHashAlgorithm::Sha256, &a),
        version_leaf(ChainHashAlgorithm::Sha256, &b),
        "the tombstone flag must change the leaf (Issue #3351 finding 2)"
    );
}

#[test]
fn distinct_property_values_produce_distinct_leaves() {
    let a = base();
    let mut b = base();
    b.properties = vec![("name".to_string(), PropertyValue::string("Bob"))];
    assert_ne!(
        version_leaf(ChainHashAlgorithm::Sha256, &a),
        version_leaf(ChainHashAlgorithm::Sha256, &b)
    );
}

#[test]
fn distinct_provenance_produces_distinct_leaves() {
    let a = base();
    let mut b = base();
    b.provenance = Some(ProvenanceHashInput {
        source: Some("csv".to_string()),
        ..Default::default()
    });
    assert_ne!(
        version_leaf(ChainHashAlgorithm::Sha256, &a),
        version_leaf(ChainHashAlgorithm::Sha256, &b)
    );
}

#[test]
fn distinct_bitemporal_coords_produce_distinct_leaves() {
    let a = base();
    let mut b = base();
    b.valid_to = Some(999); // was open (None)
    assert_ne!(
        version_leaf(ChainHashAlgorithm::Sha256, &a),
        version_leaf(ChainHashAlgorithm::Sha256, &b)
    );

    let mut c = base();
    c.transaction_from = Some(101);
    assert_ne!(
        version_leaf(ChainHashAlgorithm::Sha256, &a),
        version_leaf(ChainHashAlgorithm::Sha256, &c)
    );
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
        version_leaf(ChainHashAlgorithm::Sha256, &a),
        version_leaf(ChainHashAlgorithm::Sha256, &b),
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
    assert_ne!(
        version_leaf(ChainHashAlgorithm::Sha256, &a),
        version_leaf(ChainHashAlgorithm::Sha256, &b)
    );
}

#[test]
fn tx_digest_is_order_and_count_dependent() {
    let l1 = version_leaf(ChainHashAlgorithm::Sha256, &base());
    let mut other = base();
    other.version_id = 2;
    let l2 = version_leaf(ChainHashAlgorithm::Sha256, &other);

    let d_12 = tx_digest(ChainHashAlgorithm::Sha256, 500, 7, &[l1, l2]);
    let d_21 = tx_digest(ChainHashAlgorithm::Sha256, 500, 7, &[l2, l1]);
    let d_1 = tx_digest(ChainHashAlgorithm::Sha256, 500, 7, &[l1]);
    assert_ne!(d_12, d_21, "leaf order must matter");
    assert_ne!(d_12, d_1, "leaf count must matter");

    // The full HLC commit timestamp (wallclock micros AND logical counter)
    // is bound into the digest; the tx id is not (Issue #3351 finding 4).
    assert_ne!(
        d_12,
        tx_digest(ChainHashAlgorithm::Sha256, 501, 7, &[l1, l2])
    );
    assert_ne!(
        d_12,
        tx_digest(ChainHashAlgorithm::Sha256, 500, 8, &[l1, l2])
    );
}

#[test]
fn genesis_digest_is_deterministic_and_input_sensitive() {
    assert_eq!(
        genesis_digest(ChainHashAlgorithm::Sha256, 10, 1000),
        genesis_digest(ChainHashAlgorithm::Sha256, 10, 1000)
    );
    assert_ne!(
        genesis_digest(ChainHashAlgorithm::Sha256, 10, 1000),
        genesis_digest(ChainHashAlgorithm::Sha256, 11, 1000)
    );
    assert_ne!(
        genesis_digest(ChainHashAlgorithm::Sha256, 10, 1000),
        genesis_digest(ChainHashAlgorithm::Sha256, 10, 1001)
    );
}

#[test]
fn hex_round_trip() {
    let d = version_leaf(ChainHashAlgorithm::Sha256, &base());
    let s = to_hex(d);
    assert_eq!(s.len(), 64);
    assert_eq!(from_hex(&s), Some(d));
    assert_eq!(from_hex("nothex"), None);
    assert_eq!(from_hex("ab"), None); // too short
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
    assert_ne!(
        version_leaf(ChainHashAlgorithm::Sha256, &node),
        version_leaf(ChainHashAlgorithm::Sha256, &edge)
    );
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
        version_leaf(ChainHashAlgorithm::Sha256, &input),
        version_leaf(ChainHashAlgorithm::Sha256, &VersionHashInput::from(&v))
    );
}

// ---- SHA-384 (ADR-0073 Phase 3) ----

#[test]
fn chain_digests_carry_their_algorithm() {
    let sha256 = genesis_digest(ChainHashAlgorithm::Sha256, 1, 2);
    let sha384 = genesis_digest(ChainHashAlgorithm::Sha384, 1, 2);
    assert_eq!(sha256.as_bytes().len(), 32);
    assert_eq!(sha384.as_bytes().len(), 48);
    assert_eq!(sha256.algorithm(), ChainHashAlgorithm::Sha256);
    assert_eq!(sha384.algorithm(), ChainHashAlgorithm::Sha384);
    assert_ne!(sha256.as_bytes(), &sha384.as_bytes()[..32]);

    // A step keeps the hash of its predecessor.
    let txd = tx_digest(ChainHashAlgorithm::Sha384, 5, 0, &[]);
    assert_eq!(
        chain_step(&sha384, &txd).algorithm(),
        ChainHashAlgorithm::Sha384
    );

    // Hex round trips for both lengths; other lengths are refused.
    for digest in [sha256, sha384] {
        assert_eq!(from_hex(&to_hex(digest)), Some(digest));
    }
    assert_eq!(from_hex(&"ab".repeat(33)), None);
    assert_eq!(ChainDigest::from_slice(&[0u8; 64]), None);
    assert_eq!(
        ChainDigest::zero(ChainHashAlgorithm::Sha384).as_bytes(),
        &[0u8; 48]
    );
    assert!(format!("{sha384:?}").contains(&to_hex(sha384)));
}

#[test]
fn sha384_leaves_use_the_same_canonical_encoding() {
    let input = base();
    let leaf = version_leaf(ChainHashAlgorithm::Sha384, &input);
    let expected = crate::crypto_profile::DigestAlgorithm::Sha384
        .digest(&[CHAIN_LEAF_DOMAIN, &version_canonical(&input)]);
    assert_eq!(leaf.as_bytes(), expected.as_slice());
}

#[test]
fn chain_hash_algorithm_follows_the_profile_digest() {
    use crate::crypto_profile::{CryptoProfile, DigestAlgorithm};
    assert_eq!(
        ChainHashAlgorithm::for_digest(CryptoProfile::Default.preferred_digest()),
        ChainHashAlgorithm::Sha256
    );
    assert_eq!(
        ChainHashAlgorithm::for_digest(CryptoProfile::Cnsa2.preferred_digest()),
        ChainHashAlgorithm::Sha384
    );
    assert_eq!(
        ChainHashAlgorithm::for_digest(DigestAlgorithm::Sha512),
        ChainHashAlgorithm::Sha384
    );
    assert_eq!(ChainHashAlgorithm::Sha384.to_string(), "sha384");
    assert_eq!(ChainHashAlgorithm::default(), ChainHashAlgorithm::Sha256);
}
