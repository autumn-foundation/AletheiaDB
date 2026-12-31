use super::Members;
use crate::core::id::NodeId;
use crate::index::VectorIndex;
use crate::index::vector::hnsw::{HnswConfig, HnswIndex};
use crate::index::vector::{DistanceMetric, Quantization};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

fn node(i: u64) -> NodeId {
    NodeId::new(i).expect("valid id")
}

/// Nodes `1..=n` on a quarter circle: a higher id is further from `[1, 0]`.
fn arc(n: u64) -> HnswIndex {
    let index = HnswIndex::new(HnswConfig::new(2, DistanceMetric::Cosine)).expect("index");
    for i in 1..=n {
        let angle = std::f32::consts::FRAC_PI_2 * i as f32 / n as f32;
        index
            .add(node(i), &[angle.cos(), angle.sin()])
            .expect("add");
    }
    index
}

const QUERY: [f32; 2] = [1.0, 0.0];

fn ids(hits: &[(NodeId, f32)]) -> Vec<u64> {
    hits.iter().map(|(id, _)| id.as_u64()).collect()
}

/// Searches among `members`, and counts how often the search lists them.
fn among(index: &HnswIndex, k: usize, members: &[u64], count: usize) -> (Vec<u64>, usize) {
    let listed = Cell::new(0);
    let list = || {
        listed.set(listed.get() + 1);
        members.iter().copied().map(node).collect()
    };
    let hits = index
        .search_among(
            &QUERY,
            k,
            |id| members.contains(&id.as_u64()),
            Some(Members { count, ids: &list }),
        )
        .expect("search");
    (ids(&hits), listed.get())
}

#[test]
fn scoring_is_cheaper_up_to_the_nodes_that_a_search_reads() {
    let config = HnswConfig::new(2, DistanceMetric::Cosine).with_ef_search(50);
    let index = HnswIndex::new(config).expect("index");
    // A search reads `ef_search` nodes when it returns fewer.
    for candidates in [1, 50] {
        assert!(index.scoring_is_cheaper(50, candidates, 1_000));
        assert!(!index.scoring_is_cheaper(51, candidates, 1_000));
    }
    assert!(index.scoring_is_cheaper(100, 100, 1_000));
    assert!(!index.scoring_is_cheaper(101, 100, 1_000));
}

#[test]
fn most_of_an_index_is_not_scored() {
    let index = HnswIndex::new(HnswConfig::new(2, DistanceMetric::Cosine)).expect("index");
    assert!(index.scoring_is_cheaper(20, 10, 40));
    assert!(!index.scoring_is_cheaper(21, 10, 40));
}

#[test]
fn only_an_index_with_an_exact_score_can_score_members() {
    let quantized = HnswConfig::new(2, DistanceMetric::Cosine).with_quantization(Quantization::I8);
    let index = HnswIndex::new(quantized).expect("index");
    assert!(!index.scoring_is_cheaper(1, 10_000, 10_000));
    let haversine = HnswConfig::new(2, DistanceMetric::Haversine);
    let index = HnswIndex::new(haversine).expect("index");
    assert!(!index.scoring_is_cheaper(1, 10_000, 10_000));
}

#[test]
fn a_small_set_is_scored_and_a_large_one_is_searched() {
    let index = arc(600);
    let far = [600, 580, 590];
    assert_eq!(among(&index, 2, &far, far.len()), (vec![580, 590], 1));
    // The search never lists a set that it finds by widening.
    let all: Vec<u64> = (1..=600).collect();
    assert_eq!(among(&index, 3, &all, all.len()), (vec![1, 2, 3], 0));
}

#[test]
fn a_search_that_widens_too_far_changes_to_scores() {
    let index = arc(3_000);
    // Too many members to score at first, and all of them far from the query.
    let far: Vec<u64> = (2_501..=3_000).collect();
    assert!(far.len() > index.get_ef_search());
    let (hits, listed) = among(&index, 5, &far, far.len());
    assert_eq!(hits, far[..5]);
    assert_eq!(listed, 1);
}

#[test]
fn scores_are_those_of_a_search() {
    for metric in [
        DistanceMetric::Cosine,
        DistanceMetric::Euclidean,
        DistanceMetric::DotProduct,
    ] {
        let index = HnswIndex::new(HnswConfig::new(3, metric)).expect("index");
        for i in 1..=40u64 {
            let x = i as f32;
            index
                .add(node(i), &[x.sin() * x, x.cos(), 0.1 * x])
                .expect("add");
        }
        let query = [0.3, -0.7, 0.4];
        let searched = index.search(&query, 40).expect("search");
        let all: Vec<NodeId> = (1..=40).map(node).collect();
        let scored = index
            .score_members(&query, 40, &all, &|_: &NodeId| true)
            .expect("score");
        assert_eq!(ids(&searched), ids(&scored), "{metric:?}");
        for ((_, a), (_, b)) in searched.iter().zip(&scored) {
            assert!(
                (a - b).abs() <= 1e-5 * a.abs().max(1.0),
                "{metric:?}: {a} {b}"
            );
        }
    }
}

#[test]
fn scores_skip_what_a_search_does_not_return() {
    let index = arc(10);
    index.remove(node(2)).expect("remove");
    // Node 2 is gone, node 50 never had a vector, and the filter rejects 4.
    let members = [5, 4, 50, 3, 2].map(node);
    let hits = index
        .score_members(&QUERY, 10, &members, &|id: &NodeId| *id != node(4))
        .expect("score");
    assert_eq!(ids(&hits), [3, 5]);
}

#[test]
fn equal_scores_come_by_id() {
    let index = HnswIndex::new(HnswConfig::new(2, DistanceMetric::Cosine)).expect("index");
    for i in [4, 2, 3, 1] {
        index.add(node(i), &[0.5, 0.5]).expect("add");
    }
    let hits = index
        .score_members(&QUERY, 3, &[3, 1, 4, 2].map(node), &|_: &NodeId| true)
        .expect("score");
    assert_eq!(ids(&hits), [1, 2, 3]);
}

#[test]
fn a_filter_cannot_search_while_members_are_scored() {
    let index = arc(10);
    let refused = AtomicUsize::new(0);
    let list = || vec![node(1), node(2)];
    let hits = index
        .search_among(
            &QUERY,
            2,
            |_| {
                refused.fetch_add(
                    usize::from(index.search(&QUERY, 1).is_err()),
                    Ordering::Relaxed,
                );
                true
            },
            Some(Members {
                count: 2,
                ids: &list,
            }),
        )
        .expect("search");
    assert_eq!(ids(&hits), [1, 2]);
    assert_eq!(refused.load(Ordering::Relaxed), 2);
    // The flag is clear again.
    assert!(index.search(&QUERY, 1).is_ok());
}

#[test]
fn a_bad_query_is_refused_before_any_score() {
    let index = arc(10);
    let list = || -> Vec<NodeId> { panic!("listed") };
    let search = |query: &[f32], k| {
        index.search_among(
            query,
            k,
            |_| true,
            Some(Members {
                count: 1,
                ids: &list,
            }),
        )
    };
    assert!(search(&[1.0], 3).is_err());
    assert!(search(&[f32::NAN, 0.0], 3).is_err());
    assert!(search(&QUERY, 0).expect("empty").is_empty());
}

#[test]
fn each_answer_counts_as_one_search() {
    let index = arc(600);
    let before = index.stats.searches_performed.load(Ordering::Relaxed);
    among(&index, 2, &[600], 1);
    among(&index, 2, &(1..=600).collect::<Vec<_>>(), 600);
    let after = index.stats.searches_performed.load(Ordering::Relaxed);
    assert_eq!(after - before, 2);
}
