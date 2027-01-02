//! The schema summary against a slow reference: a set of keys per label,
//! filled from one entity read at a time.

use super::*;
use crate::api::transaction::WriteOps;
use crate::core::id::{EdgeId, NodeId};
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::time;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

/// A property map with the keys `k<n>`. More than 64 keys make a hashed table,
/// which does not iterate in key order.
fn props(keys: &BTreeSet<u8>) -> PropertyMap {
    keys.iter()
        .fold(PropertyMapBuilder::new(), |builder, key| {
            builder.insert(&format!("summary_k{key}"), i64::from(*key))
        })
        .build()
}

fn key_set() -> impl Strategy<Value = BTreeSet<u8>> {
    prop_oneof![
        8 => prop::collection::btree_set(0u8..12, 0..6),
        1 => prop::collection::btree_set(0u8..120, 65..90),
    ]
}

#[derive(Default)]
struct Reference(BTreeMap<String, (usize, BTreeSet<String>)>);

impl Reference {
    fn add(&mut self, label: InternedString, properties: &PropertyMap) {
        let entry = self.0.entry(resolve_label(label)).or_default();
        entry.0 += 1;
        entry.1.extend(properties.keys().map(|k| resolve_label(*k)));
    }

    fn rows(self) -> Vec<(String, usize, Vec<String>)> {
        self.0
            .into_iter()
            .map(|(label, (count, keys))| (label, count, keys.into_iter().collect()))
            .collect()
    }
}

fn rows(schema: GraphSchema) -> [Vec<(String, usize, Vec<String>)>; 2] {
    let nodes: Vec<_> = schema
        .node_labels
        .into_iter()
        .map(|l| (l.label, l.count, l.property_keys))
        .collect();
    let edges: Vec<_> = schema
        .edge_types
        .into_iter()
        .map(|t| (t.edge_type, t.count, t.property_keys))
        .collect();
    assert_eq!(
        schema.total_nodes,
        nodes.iter().map(|(_, n, _)| n).sum::<usize>()
    );
    assert_eq!(
        schema.total_edges,
        edges.iter().map(|(_, n, _)| n).sum::<usize>()
    );
    [nodes, edges]
}

/// The schema at `at`, or now, from one read per entity.
fn reference(
    db: &AletheiaDB,
    nodes: &[NodeId],
    edges: &[EdgeId],
    at: Option<Timestamp>,
) -> [Vec<(String, usize, Vec<String>)>; 2] {
    let (mut node_ref, mut edge_ref) = (Reference::default(), Reference::default());
    for &id in nodes {
        let node = match at {
            Some(at) => db.get_node_at_time(id, at, at),
            None => db.get_node(id),
        };
        if let Ok(node) = node {
            node_ref.add(node.label, &node.properties);
        }
    }
    for &id in edges {
        let edge = match at {
            Some(at) => db.get_edge_at_time(id, at, at),
            None => db.get_edge(id),
        };
        if let Ok(edge) = edge {
            edge_ref.add(edge.label, &edge.properties);
        }
    }
    [node_ref.rows(), edge_ref.rows()]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn a_schema_counts_what_one_read_per_entity_finds(
        entities in prop::collection::vec((0u8..4, key_set(), key_set()), 1..14),
        links in prop::collection::vec((0usize..14, 0usize..14, 0u8..3, key_set()), 0..10),
        deleted in prop::collection::vec(0usize..10, 0..3),
    ) {
        let db = AletheiaDB::new().unwrap();
        let nodes: Vec<NodeId> = entities
            .iter()
            .map(|(label, keys, _)| {
                db.create_node(&format!("SummaryN{label}"), props(keys)).unwrap()
            })
            .collect();
        let edges: Vec<EdgeId> = links
            .iter()
            .map(|(from, to, label, keys)| {
                let (from, to) = (nodes[from % nodes.len()], nodes[to % nodes.len()]);
                db.create_edge(from, to, &format!("SUMMARY_E{label}"), props(keys)).unwrap()
            })
            .collect();
        std::thread::sleep(std::time::Duration::from_millis(1));
        let before = time::now();
        std::thread::sleep(std::time::Duration::from_millis(1));

        for (&id, (_, _, keys)) in nodes.iter().zip(&entities) {
            db.write(|tx| tx.update_node(id, props(keys))).unwrap();
        }
        for index in deleted {
            if let Some(&id) = edges.get(index) {
                // A second delete of the same edge fails, which is fine here.
                let _ = db.write(|tx| tx.delete_edge(id));
            }
        }

        let now = time::now();
        prop_assert_eq!(rows(db.schema().unwrap()), reference(&db, &nodes, &edges, None));
        for at in [before, now] {
            let schema = db.schema_as_of(at, at).unwrap();
            prop_assert!(!schema.sampled);
            prop_assert_eq!(rows(schema), reference(&db, &nodes, &edges, Some(at)));
        }
    }
}

/// A past schema reads every entity. Through the reconstruction cache, that
/// would push out what point reads and histories keep there.
#[test]
fn a_past_schema_reads_first_versions_without_the_reconstruction_cache() {
    let db = AletheiaDB::new().unwrap();
    let keys = BTreeSet::from([1, 2]);
    let nodes: Vec<NodeId> = (0..3)
        .map(|_| db.create_node("SummaryCached", props(&keys)).unwrap())
        .collect();
    db.create_edge(nodes[0], nodes[1], "SUMMARY_CACHED", props(&keys))
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1));
    let now = time::now();

    let lookups = || {
        let metrics = db.historical.read().cache_metrics();
        (
            metrics.primary_cache_hits,
            metrics.anchor_cache_hits,
            metrics.full_reconstructions,
        )
    };
    let before = lookups();
    let schema = db.schema_as_of(now, now).unwrap();
    assert_eq!((schema.total_nodes, schema.total_edges), (3, 1));
    assert_eq!(lookups(), before);
}
