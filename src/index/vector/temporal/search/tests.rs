use super::*;

fn id(n: u64) -> NodeId {
    NodeId::new(n).unwrap()
}

fn state(vectors: &[(u64, [f32; 3])]) -> VectorMap {
    vectors
        .iter()
        .map(|(n, v)| (id(*n), Arc::from(&v[..])))
        .collect()
}

fn sample() -> VectorMap {
    state(&[
        (1, [1.0, 0.0, 0.0]),
        (2, [0.9, 0.1, 0.0]),
        (3, [0.0, 1.0, 0.0]),
        (4, [-1.0, 0.0, 0.2]),
        (5, [0.5, 0.5, 0.5]),
    ])
}

#[test]
fn exact_scores_match_the_hnsw() {
    let s = sample();
    let q = [1.0, 0.2, 0.1];
    for metric in [
        DistanceMetric::Cosine,
        DistanceMetric::Euclidean,
        DistanceMetric::DotProduct,
    ] {
        let config = HnswConfig::new(3, metric);
        assert!(exact_supported(&config));
        let exact = exact_search(&config, &s, &q, 5).unwrap();
        let hnsw = build_hnsw(&config, &s).unwrap().search(&q, 5).unwrap();
        let ids = |h: &[(NodeId, f32)]| h.iter().map(|(n, _)| *n).collect::<Vec<_>>();
        assert_eq!(ids(&exact), ids(&hnsw), "{metric:?}");
        for (a, b) in exact.iter().zip(&hnsw) {
            assert!((a.1 - b.1).abs() < 1e-4, "{metric:?}: {} vs {}", a.1, b.1);
        }
    }
}

#[test]
fn exact_is_not_used_for_other_metrics_or_quantization() {
    assert!(!exact_supported(&HnswConfig::new(
        3,
        DistanceMetric::Hamming
    )));
    let mut config = HnswConfig::new(3, DistanceMetric::Cosine);
    config.quantization = Quantization::F16;
    assert!(!exact_supported(&config));
}

#[test]
fn exact_search_checks_the_query() {
    let config = HnswConfig::new(3, DistanceMetric::Cosine);
    let s = sample();
    assert!(exact_search(&config, &s, &[1.0, 0.0], 3).is_err());
    assert!(exact_search(&config, &s, &[f32::NAN, 0.0, 0.0], 3).is_err());
    assert_eq!(
        exact_search(&config, &s, &[1.0, 0.0, 0.0], 2)
            .unwrap()
            .len(),
        2
    );
    let zero = state(&[(1, [0.0, 0.0, 0.0])]);
    assert_eq!(
        exact_search(&config, &zero, &[1.0, 0.0, 0.0], 1).unwrap()[0].1,
        0.0
    );
}

#[test]
fn anchor_and_changes_give_the_new_state() {
    let config = HnswConfig::new(3, DistanceMetric::Cosine);
    let anchor = Arc::new(build_hnsw(&config, &sample()).unwrap());
    // Node 1 moves away, node 2 is removed, node 6 is new.
    let added_state = state(&[(1, [-0.5, 0.0, 1.0]), (6, [1.0, 0.05, 0.0])]);
    let added = Arc::new(build_hnsw(&config, &added_state).unwrap());
    let shadowed: HashSet<NodeId> = [id(1), id(2), id(6)].into_iter().collect();
    let searcher = Searcher::Hnsw {
        anchor,
        added: Some(added),
        shadowed: Arc::new(shadowed),
    };
    let hits = searcher.search(&config, &[1.0, 0.0, 0.0], 3).unwrap();
    let ids: Vec<u64> = hits.iter().map(|(n, _)| n.as_u64()).collect();
    assert_eq!(ids, vec![6, 5, 3]);
}

#[test]
fn cache_is_lru_and_bounded() {
    let mut cache = SearchCache::new(2);
    let value = || CacheValue::Searcher(Arc::new(Searcher::Exact(Arc::new(VectorMap::default()))));
    let key = |id: usize| CacheKey::Snapshot(id);
    cache.insert(key(1), value());
    cache.insert(key(2), value());
    assert!(cache.get(key(1)).is_some());
    cache.insert(key(3), value());
    assert_eq!(cache.len(), 2);
    assert!(cache.get(key(2)).is_none(), "least recently used goes");
    assert!(cache.get(key(1)).is_some());
    cache.insert(key(1), value());
    assert_eq!(cache.len(), 2);
    cache.retain_from(Some(2));
    assert_eq!(cache.len(), 1);
    cache.retain_from(None);
    assert_eq!(cache.len(), 0);
}
