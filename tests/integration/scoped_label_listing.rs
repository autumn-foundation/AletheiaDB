//! `list_nodes_scoped` with a label returns the nodes that have the label and
//! live in the scope, whichever of the two sets is the smaller one.

use aletheiadb::core::id::NodeId;
use aletheiadb::{AletheiaDB, Namespace, NamespaceScope, PropertyMapBuilder};
use proptest::prelude::*;

const LABELS: [&str; 3] = ["ListedA", "ListedB", "ListedC"];
const NAMESPACES: [&str; 3] = ["default", "agent:a", "agent:b"];

#[derive(Debug, Clone)]
struct NodeSpec {
    label: usize,
    namespace: usize,
    deleted: bool,
}

/// Labels and namespaces are skewed, so that both a rare label in a large
/// namespace and a common label in a small one occur.
fn node_spec() -> impl Strategy<Value = NodeSpec> {
    let skewed = || prop_oneof![8 => Just(0_usize), 2 => Just(1), 1 => Just(2)];
    (skewed(), skewed(), prop::bool::weighted(0.2)).prop_map(|(label, namespace, deleted)| {
        NodeSpec {
            label,
            namespace,
            deleted,
        }
    })
}

/// Every scope over [`NAMESPACES`], as the indexes that it holds.
fn scopes() -> Vec<(NamespaceScope, Vec<usize>)> {
    let ns = |i: usize| Namespace::new(NAMESPACES[i]).unwrap();
    let list = |of: &[usize]| {
        let names = of.iter().map(|&i| ns(i)).collect();
        (NamespaceScope::list(names).unwrap(), of.to_vec())
    };
    vec![
        (NamespaceScope::All, vec![0, 1, 2]),
        (NamespaceScope::single(ns(0)), vec![0]),
        (NamespaceScope::single(ns(1)), vec![1]),
        (NamespaceScope::single(ns(2)), vec![2]),
        list(&[0, 1]),
        list(&[2, 1]),
        // A repeated namespace does not repeat its nodes.
        list(&[1, 2, 1]),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn a_label_listing_is_the_label_and_the_scope(
        specs in prop::collection::vec(node_spec(), 0..40),
    ) {
        let db = AletheiaDB::new().unwrap();
        for namespace in &NAMESPACES[1..] {
            db.create_namespace(namespace, None).unwrap();
        }
        let nodes: Vec<(NodeId, &NodeSpec)> = specs
            .iter()
            .map(|spec| {
                let props = PropertyMapBuilder::new().build();
                let id = db
                    .create_node_in_namespace(LABELS[spec.label], props, NAMESPACES[spec.namespace])
                    .unwrap();
                (id, spec)
            })
            .collect();
        for (id, _) in nodes.iter().filter(|(_, spec)| spec.deleted) {
            db.delete_node_with_valid_time(*id, None).unwrap();
        }

        for (scope, members) in scopes() {
            for (label, name) in LABELS.iter().enumerate() {
                // Ids go up in creation order, so this is sorted.
                let expected: Vec<NodeId> = nodes
                    .iter()
                    .filter(|(_, spec)| {
                        !spec.deleted && spec.label == label && members.contains(&spec.namespace)
                    })
                    .map(|(id, _)| *id)
                    .collect();
                let listed = db.list_nodes_scoped(Some(name), &scope).unwrap();
                prop_assert_eq!(listed, expected, "label {} in {:?}", name, scope);
            }
        }
    }
}
