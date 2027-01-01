use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::id::NodeId;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::namespace::{Namespace, NamespaceScope};
use crate::core::property::PropertyMapBuilder;
use crate::db::AletheiaDB;
use crate::index::vector::{DistanceMetric, HnswConfig};

/// `(namespace, label)` of the nodes, in blocks. A later node is further from
/// `[1, 0]`, so a search without a scope finds the last blocks last.
const BLOCKS: [(&str, &str, usize); 5] = [
    ("default", "ScopedFact", 700),
    ("agent:a", "ScopedFact", 300),
    ("default", "ScopedRare", 4),
    ("agent:a", "ScopedRare", 3),
    ("agent:b", "ScopedFact", 5),
];

fn build() -> (AletheiaDB, Vec<Vec<NodeId>>) {
    let db = AletheiaDB::new().expect("db");
    db.enable_vector_index("v", HnswConfig::new(2, DistanceMetric::Cosine))
        .expect("index");
    let total: usize = BLOCKS.iter().map(|b| b.2).sum();
    let mut i = 0;
    let mut blocks = Vec::new();
    for (namespace, label, size) in BLOCKS {
        let mut ids = Vec::new();
        db.write(|tx| {
            for _ in 0..size {
                let angle = std::f32::consts::FRAC_PI_2 * i as f32 / total as f32;
                i += 1;
                let props = PropertyMapBuilder::new()
                    .insert_vector("v", &[angle.cos(), angle.sin()])
                    .build();
                let options = WriteRequestOptions::new().with_namespace(Namespace::new(namespace)?);
                ids.push(tx.create_node_with_options(label, props, options)?);
            }
            Ok::<_, crate::core::error::Error>(())
        })
        .expect("write");
        blocks.push(ids);
    }
    (db, blocks)
}

fn scope(names: &[&str]) -> NamespaceScope {
    NamespaceScope::List(
        names
            .iter()
            .map(|n| Namespace::new(*n).expect("name"))
            .collect(),
    )
}

fn search(db: &AletheiaDB, scope: &NamespaceScope, label: Option<&str>, k: usize) -> Vec<NodeId> {
    let label = label.map(|l| GLOBAL_INTERNER.intern(l).expect("intern"));
    db.current
        .find_similar_by_embedding_in_scope(Some("v"), &[1.0, 0.0], k, scope, label)
        .expect("search")
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

#[test]
fn a_scope_and_a_label_both_apply() {
    let (db, blocks) = build();
    let [default_fact, a_fact, default_rare, a_rare, b_fact] = &blocks[..] else {
        unreachable!()
    };
    let default = scope(&["default"]);
    let a = scope(&["agent:a"]);
    let b = scope(&["agent:b"]);

    // Small namespace, with fewer nodes than `k`.
    assert_eq!(search(&db, &b, None, 10), *b_fact);
    assert_eq!(search(&db, &b, Some("ScopedRare"), 10), []);
    // Rare label: in one namespace, in two, and in all of them.
    assert_eq!(
        search(&db, &default, Some("ScopedRare"), 3),
        default_rare[..3]
    );
    assert_eq!(search(&db, &a, Some("ScopedRare"), 10), *a_rare);
    let both = [&default_rare[..], &a_rare[..]].concat();
    let union = scope(&["default", "agent:a"]);
    assert_eq!(search(&db, &union, Some("ScopedRare"), 10), both);
    let all = NamespaceScope::All;
    assert_eq!(search(&db, &all, Some("ScopedRare"), 10), both);
    // Large sets.
    assert_eq!(search(&db, &a, Some("ScopedFact"), 5), a_fact[..5]);
    assert_eq!(search(&db, &a, None, 5), a_fact[..5]);
    assert_eq!(search(&db, &default, None, 5), default_fact[..5]);
    assert_eq!(search(&db, &all, None, 5), default_fact[..5]);
}

#[test]
fn a_search_from_a_node_leaves_the_node_out() {
    let (db, blocks) = build();
    let b_fact = &blocks[4];
    // The last node of the arc: the others come nearest first.
    let hits = db
        .current
        .find_similar_by_node_in_scope(None, b_fact[4], 10, &scope(&["agent:b"]))
        .expect("search");
    let hits: Vec<NodeId> = hits.into_iter().map(|(id, _)| id).collect();
    assert_eq!(hits, [b_fact[3], b_fact[2], b_fact[1], b_fact[0]]);
}

#[test]
fn a_query_with_the_wrong_dimension_is_refused() {
    let (db, _) = build();
    let search = |embedding: &[f32]| {
        db.current.find_similar_by_embedding_in_scope(
            Some("v"),
            embedding,
            3,
            &scope(&["agent:b"]),
            None,
        )
    };
    assert!(search(&[1.0]).is_err());
    assert!(search(&[1.0, 0.0]).is_ok());
}
