//! As-of search over a snapshot.
//!
//! A snapshot holds vectors, not an HNSW. A search uses one of two paths:
//!
//! - **Exact.** Scan each vector. Use this path for a small snapshot when
//!   this module scores the metric the same as the HNSW.
//! - **HNSW.** Build an HNSW of an anchor snapshot (the first of its group of
//!   `full_snapshot_interval` snapshots), then search the changes since the
//!   anchor in a small HNSW and merge.
//!
//! A bounded LRU cache keeps the built searchers.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use super::timeline::VectorMap;
use crate::core::error::{Result, VectorError};
use crate::core::id::NodeId;
use crate::core::vector::validation::validate_vector;
use crate::index::vector::hnsw::{HnswConfig, HnswIndex};
use crate::index::vector::{DistanceMetric, Quantization, VectorIndex};

/// True if [`exact_search`] scores the same as the HNSW for `config`.
pub(crate) fn exact_supported(config: &HnswConfig) -> bool {
    config.custom_metric.is_none()
        && config.quantization == Quantization::F32
        && matches!(
            config.metric,
            DistanceMetric::Cosine | DistanceMetric::Euclidean | DistanceMetric::DotProduct
        )
}

/// Score of `v` for `query`, as the HNSW gives it (higher is closer).
pub(crate) fn index_score(metric: DistanceMetric, query: &[f32], v: &[f32]) -> f32 {
    match metric {
        DistanceMetric::Euclidean => -query
            .iter()
            .zip(v)
            .map(|(a, b)| (a - b) * (a - b))
            .sum::<f32>(),
        DistanceMetric::Cosine => {
            let (mut dot, mut qq, mut vv) = (0.0f32, 0.0f32, 0.0f32);
            for (a, b) in query.iter().zip(v) {
                dot += a * b;
                qq += a * a;
                vv += b * b;
            }
            let sim = dot / (qq.sqrt() * vv.sqrt());
            if sim.is_nan() {
                0.0
            } else {
                sim.clamp(-1.0, 1.0)
            }
        }
        _ => query.iter().zip(v).map(|(a, b)| a * b).sum(),
    }
}

/// Sort by score (best first), then by node id. Keep the first `k`.
fn top_k(mut hits: Vec<(NodeId, f32)>, k: usize) -> Vec<(NodeId, f32)> {
    hits.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    hits.truncate(k);
    hits
}

/// Scan each vector of `state`.
pub(crate) fn exact_search(
    config: &HnswConfig,
    state: &VectorMap,
    query: &[f32],
    k: usize,
) -> Result<Vec<(NodeId, f32)>> {
    validate_vector(query)?;
    if query.len() != config.dimensions {
        return Err(VectorError::DimensionMismatch {
            expected: config.dimensions,
            actual: query.len(),
        }
        .into());
    }
    let hits = state
        .iter()
        .map(|(node, v)| (*node, index_score(config.metric, query, v)))
        .collect();
    Ok(top_k(hits, k))
}

/// Build an HNSW of `vectors`.
pub(crate) fn build_hnsw<'a>(
    config: &HnswConfig,
    vectors: impl IntoIterator<Item = (&'a NodeId, &'a Arc<[f32]>)>,
) -> Result<HnswIndex> {
    let index = HnswIndex::new(config.clone())?;
    for (node, vector) in vectors {
        index.add(*node, vector)?;
    }
    Ok(index)
}

/// A ready searcher for one snapshot.
pub(crate) enum Searcher {
    /// Scan the full state.
    Exact(Arc<VectorMap>),
    /// Search an anchor HNSW and the changes since the anchor.
    Hnsw {
        anchor: Arc<HnswIndex>,
        /// Vectors added or changed since the anchor.
        added: Option<Arc<HnswIndex>>,
        /// Nodes that changed since the anchor. The anchor result skips them.
        shadowed: Arc<HashSet<NodeId>>,
    },
}

impl Searcher {
    pub(crate) fn search(
        &self,
        config: &HnswConfig,
        query: &[f32],
        k: usize,
    ) -> Result<Vec<(NodeId, f32)>> {
        match self {
            Searcher::Exact(state) => exact_search(config, state, query, k),
            Searcher::Hnsw {
                anchor,
                added,
                shadowed,
            } => {
                if shadowed.is_empty() {
                    return anchor.search(query, k);
                }
                // Ask for more: the filter can skip some anchor hits.
                let search_k = k.saturating_mul(2).max(k + 10);
                let mut hits = match added {
                    Some(added) => added.search(query, search_k)?,
                    None => Vec::new(),
                };
                let skip = Arc::clone(shadowed);
                hits.extend(
                    anchor.search_with_filter(query, search_k, move |id| !skip.contains(id))?,
                );
                let mut seen = HashSet::new();
                hits.retain(|(id, _)| seen.insert(*id));
                Ok(top_k(hits, k))
            }
        }
    }
}

/// Key of a cache entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CacheKey {
    /// The searcher of the snapshot with this id.
    Snapshot(usize),
    /// The anchor HNSW of the snapshot with this id.
    Anchor(usize),
}

impl CacheKey {
    fn id(self) -> usize {
        match self {
            CacheKey::Snapshot(id) | CacheKey::Anchor(id) => id,
        }
    }
}

/// A cache entry.
#[derive(Clone)]
pub(crate) enum CacheValue {
    Searcher(Arc<Searcher>),
    Anchor(Arc<HnswIndex>),
}

/// LRU cache with a fixed number of entries.
pub(crate) struct SearchCache {
    capacity: usize,
    /// Most recently used first.
    entries: VecDeque<(CacheKey, CacheValue)>,
}

impl SearchCache {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: VecDeque::new(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn get(&mut self, key: CacheKey) -> Option<CacheValue> {
        let i = self.entries.iter().position(|(k, _)| *k == key)?;
        let entry = self.entries.remove(i)?;
        let value = entry.1.clone();
        self.entries.push_front(entry);
        Some(value)
    }

    pub(crate) fn insert(&mut self, key: CacheKey, value: CacheValue) {
        self.entries.retain(|(k, _)| *k != key);
        self.entries.push_front((key, value));
        self.entries.truncate(self.capacity);
    }

    /// Remove the entries of snapshots before the snapshot with id `oldest`.
    /// Snapshot ids only go up, so an id is never used again.
    pub(crate) fn retain_from(&mut self, oldest: Option<usize>) {
        match oldest {
            Some(oldest) => self.entries.retain(|(k, _)| k.id() >= oldest),
            None => self.entries.clear(),
        }
    }
}

#[cfg(test)]
mod tests;
