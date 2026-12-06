use super::*;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_node_header_has_id_and_label() {
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let header = NodeHeader {
        id: NodeId::new(42).unwrap(),
        label,
    };
    assert_eq!(header.id, NodeId::new(42).unwrap());
    assert_eq!(header.label, label);
}

#[test]
fn test_node_header_from_node() {
    let label = GLOBAL_INTERNER.intern("Company").unwrap();
    let node = Node::new(
        NodeId::new(7).unwrap(),
        label,
        PropertyMapBuilder::new().insert("name", "Acme").build(),
        VersionId::new(1).unwrap(),
    );
    let header = NodeHeader::from(&node);
    assert_eq!(header.id, node.id);
    assert_eq!(header.label, node.label);
}

#[test]
fn test_node_header_is_copy() {
    let label = GLOBAL_INTERNER.intern("Event").unwrap();
    let h1 = NodeHeader {
        id: NodeId::new(1).unwrap(),
        label,
    };
    let h2 = h1; // Copy, not move
    assert_eq!(h1.id, h2.id);
}

#[test]
fn test_node_header_size_is_small() {
    // NodeHeader must be smaller than a full Node. Node has PropertyMap (Arc),
    // VersionId, and VersionMetadata on top of id + label.
    assert!(
        std::mem::size_of::<NodeHeader>() < std::mem::size_of::<Node>(),
        "NodeHeader ({} bytes) should be smaller than Node ({} bytes)",
        std::mem::size_of::<NodeHeader>(),
        std::mem::size_of::<Node>(),
    );
    // NodeHeader is exactly NodeId(u64) + InternedString(u32) + padding = 16 bytes
    assert!(
        std::mem::size_of::<NodeHeader>() <= 16,
        "NodeHeader should fit in at most 16 bytes, got {}",
        std::mem::size_of::<NodeHeader>()
    );
}
