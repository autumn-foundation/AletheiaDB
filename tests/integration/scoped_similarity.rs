//! A similarity search in a namespace, or for a label, must give the best hits
//! of the full ranking that are in the scope: the same nodes with the same
//! scores. How the search finds them (it widens an index search, or it scores
//! the nodes of a small scope) must not show in the answer.

use aletheiadb::api::transaction::WriteRequestOptions;
use aletheiadb::index::vector::{DistanceMetric, HnswConfig, Quantization};
use aletheiadb::prelude::*;
use aletheiadb::{Namespace, NamespaceScope};
use proptest::prelude::*;
use std::collections::BTreeMap;

const NAMESPACES: [&str; 3] = ["default", "agent:a", "agent:b"];
const LABELS: [&str; 2] = ["Fact", "Note"];

#[derive(Debug, Clone)]
struct Item {
    namespace: usize,
    label: usize,
    vector: Option<Vec<f32>>,
}

#[derive(Debug, Clone)]
enum Write {
    Embed(usize, Vec<f32>),
    Clear(usize),
    Delete(usize),
}

fn vector() -> impl Strategy<Value = Vec<f32>> {
    // Few values, so that some scores are equal. No zero vector.
    prop::collection::vec((-3i32..4).prop_map(|v| v as f32 * 0.5), 4)
        .prop_filter("zero vector", |v| v.iter().any(|x| *x != 0.0))
}

fn items() -> impl Strategy<Value = Vec<Item>> {
    let namespace = prop_oneof![6 => Just(0usize), 3 => Just(1), 1 => Just(2)];
    let label = prop_oneof![5 => Just(0usize), 1 => Just(1)];
    let item = (namespace, label, prop::option::weighted(0.85, vector())).prop_map(
        |(namespace, label, vector)| Item {
            namespace,
            label,
            vector,
        },
    );
    prop::collection::vec(item, 1..60)
}

fn writes() -> impl Strategy<Value = Vec<Write>> {
    prop::collection::vec(
        prop_oneof![
            3 => (0usize..60, vector()).prop_map(|(i, v)| Write::Embed(i, v)),
            1 => (0usize..60).prop_map(Write::Clear),
            1 => (0usize..60).prop_map(Write::Delete),
        ],
        0..20,
    )
}

struct Store {
    db: AletheiaDB,
    /// Namespace and label of each live node.
    live: BTreeMap<NodeId, (usize, usize)>,
    /// The embedding of each live node that has one.
    vectors: BTreeMap<NodeId, Vec<f32>>,
    metric: DistanceMetric,
}

fn build(config: HnswConfig, items: &[Item], writes: &[Write]) -> Store {
    let db = AletheiaDB::new().expect("db");
    let metric = config.metric;
    db.enable_vector_index("embedding", config).expect("index");
    for namespace in &NAMESPACES[1..] {
        db.create_namespace(namespace, None).expect("namespace");
    }
    let mut live = BTreeMap::new();
    let mut vectors = BTreeMap::new();
    let mut ids = Vec::new();
    for item in items {
        let mut props = PropertyMapBuilder::new().insert("n", ids.len() as i64);
        if let Some(v) = &item.vector {
            props = props.insert_vector("embedding", v);
        }
        let options = WriteRequestOptions::new()
            .with_namespace(Namespace::new(NAMESPACES[item.namespace]).expect("name"));
        let id = db
            .create_node_with_options(LABELS[item.label], props.build(), options)
            .expect("create");
        ids.push(id);
        if let Some(v) = &item.vector {
            vectors.insert(id, v.clone());
        }
        live.insert(id, (item.namespace, item.label));
    }
    for write in writes {
        let (Write::Embed(i, _) | Write::Clear(i) | Write::Delete(i)) = write;
        let id = ids[i % ids.len()];
        if !live.contains_key(&id) {
            continue;
        }
        match write {
            Write::Embed(_, v) => {
                vectors.insert(id, v.clone());
                let props = PropertyMapBuilder::new().insert_vector("embedding", v);
                db.write(|tx| tx.update_node(id, props.build()))
            }
            Write::Clear(_) => {
                vectors.remove(&id);
                let props = PropertyMapBuilder::new().insert("embedding", PropertyValue::Null);
                db.write(|tx| tx.update_node(id, props.build()))
            }
            Write::Delete(_) => {
                live.remove(&id);
                vectors.remove(&id);
                db.write(|tx| tx.delete_node(id))
            }
        }
        .expect("write");
    }
    Store {
        db,
        live,
        vectors,
        metric,
    }
}

/// What a search for one query vector can give.
struct Expected {
    /// The nodes that the unscoped index search finds, best first. After many
    /// updates and deletes the HNSW graph can lose a node, so one can be missing.
    ranking: Vec<(NodeId, f32)>,
    /// The score of every node with an embedding, from the test's own vectors.
    scores: BTreeMap<NodeId, f32>,
}

fn expected(store: &Store, query: &[f32]) -> Expected {
    let dot = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>();
    let score = |v: &[f32]| match store.metric {
        DistanceMetric::Cosine => dot(query, v) / (dot(query, query) * dot(v, v)).sqrt(),
        DistanceMetric::DotProduct => dot(query, v),
        _ => -query
            .iter()
            .zip(v)
            .map(|(x, y)| (x - y).powi(2))
            .sum::<f32>(),
    };
    Expected {
        ranking: store
            .db
            .find_similar_by_embedding_in_scoped("embedding", query, 1_000, &NamespaceScope::All)
            .expect("search"),
        scores: store
            .vectors
            .iter()
            .map(|(id, v)| (*id, score(v)))
            .collect(),
    }
}

/// Every hit is a node of the scope with its own score, best first, and the
/// hits are at least as good as those of the full ranking.
fn check(
    hits: &[(NodeId, f32)],
    expected: &Expected,
    k: usize,
    in_scope: impl Fn(&NodeId) -> bool,
) -> std::result::Result<(), TestCaseError> {
    let ranked: Vec<f32> = expected
        .ranking
        .iter()
        .filter(|(id, _)| in_scope(id))
        .map(|(_, score)| *score)
        .take(k)
        .collect();
    prop_assert!(hits.len() <= k);
    prop_assert!(
        hits.len() >= ranked.len(),
        "{} hits, not {}",
        hits.len(),
        ranked.len()
    );
    let mut seen = std::collections::BTreeSet::new();
    for (id, score) in hits {
        prop_assert!(in_scope(id), "{id:?} is out of scope");
        prop_assert!(seen.insert(*id), "{id:?} is there twice");
        let own = expected.scores.get(id).copied();
        prop_assert!(
            own.is_some_and(|own| (own - score).abs() < 1e-4),
            "{id:?} has the score {own:?}, not {score}"
        );
    }
    prop_assert!(hits.is_sorted_by(|a, b| a.1 >= b.1), "{hits:?}");
    // Nodes with equal scores can come in any order, so compare scores.
    for ((_, score), best) in hits.iter().zip(&ranked) {
        prop_assert!(*score > best - 1e-4, "{score} is worse than {best}");
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn a_scoped_search_gives_the_best_hits_of_the_scope(
        items in items(),
        writes in writes(),
        query in vector(),
        k in 1usize..12,
        metric in prop_oneof![
            3 => Just(DistanceMetric::Cosine),
            1 => Just(DistanceMetric::Euclidean),
            1 => Just(DistanceMetric::DotProduct),
        ],
        quantized in prop::bool::weighted(0.2),
    ) {
        let mut config = HnswConfig::new(4, metric);
        if quantized {
            config = config.with_quantization(Quantization::F16);
        }
        let store = build(config, &items, &writes);
        let db = &store.db;
        let ranking = expected(&store, &query);
        let ns = |i: usize| Namespace::new(NAMESPACES[i]).expect("name");

        for scope in [vec![0], vec![1], vec![2], vec![1, 2], vec![0, 2], vec![0, 1, 2]] {
            let in_scope = |id: &NodeId| store.live.get(id).is_some_and(|(n, _)| scope.contains(n));
            let names = NamespaceScope::List(scope.iter().map(|&i| ns(i)).collect());

            let hits = db
                .find_similar_by_embedding_in_scoped("embedding", &query, k, &names)
                .expect("search");
            check(&hits, &ranking, k, in_scope)?;
            let hits = db
                .find_similar_by_embedding_scoped(&query, k, &names)
                .expect("search");
            check(&hits, &ranking, k, in_scope)?;

            // From a node: the node itself is never a hit.
            if let Some(&(source, _)) = ranking.ranking.first() {
                let vector = db.get_node(source).expect("node");
                let vector = vector.get_property("embedding").and_then(|v| v.as_vector())
                    .expect("vector").to_vec();
                let from_source = expected(&store, &vector);
                let others = |id: &NodeId| *id != source && in_scope(id);
                let hits = db.find_similar_scoped(source, k, &names).expect("search");
                check(&hits, &from_source, k, others)?;
                let hits = db
                    .find_similar_in_scoped("embedding", source, k, &names)
                    .expect("search");
                check(&hits, &from_source, k, others)?;
            }
        }
    }
}

/// The label filter of the MCP `hybrid_query` tool, with and without a
/// namespace.
#[cfg(feature = "mcp-server")]
mod labels {
    use super::*;
    use aletheiadb::mcp::AletheiaMcpServer;
    use serde_json::{Value, json};
    use std::sync::Arc;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn a_labelled_search_gives_the_best_hits_with_the_label(
            items in items(),
            writes in writes(),
            query in vector(),
            k in 1usize..12,
        ) {
            let store = build(HnswConfig::new(4, DistanceMetric::Cosine), &items, &writes);
            let ranking = expected(&store, &query);
            let Store { db, live, .. } = store;
            let server = AletheiaMcpServer::new(Arc::new(db));
            let scopes = [
                (json!("default"), vec![0]),
                (json!(["agent:a", "agent:b"]), vec![1, 2]),
                (json!("all"), vec![0, 1, 2]),
            ];
            for (namespace, members) in scopes {
                for (l, label) in LABELS.iter().enumerate() {
                    let response = server.dispatch_tool_json("hybrid_query", json!({
                        "query_embedding": query, "filter_label": label, "top_k": k,
                        "namespace": namespace,
                    }));
                    let body: Value = serde_json::from_str(&response).expect("JSON");
                    let hits: Vec<(NodeId, f32)> = body["results"]
                        .as_array()
                        .unwrap_or_else(|| panic!("{response}"))
                        .iter()
                        .map(|r| (
                            NodeId::new(r["node"]["id"].as_u64().expect("id")).expect("valid"),
                            r["similarity_score"].as_f64().expect("score") as f32,
                        ))
                        .collect();
                    check(&hits, &ranking, k, |id| {
                        live.get(id).is_some_and(|(n, own)| members.contains(n) && *own == l)
                    })?;
                }
            }
        }
    }
}
