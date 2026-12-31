//! Scores for the nodes of a known set, one by one.
//!
//! An HNSW search cannot start inside a namespace or a label. It returns the
//! nearest nodes of the whole index, and a filtered search asks for more until
//! enough of them are in the set. For a set of 30 nodes in an index of 20,000
//! that reads most of the index, several times. A score for each of the 30 nodes
//! is exact and reads 30 vectors.

use crate::core::id::NodeId;

/// The nodes that the predicate of a filtered search can accept.
pub(crate) struct Members<'a> {
    /// Upper bound of the number of nodes. It must be cheap to compute.
    pub(crate) count: usize,
    /// Lists the nodes, without repeats. The list can hold nodes that the
    /// predicate rejects and nodes without a vector. The search calls this only
    /// when it scores the nodes.
    pub(crate) ids: &'a dyn Fn() -> Vec<NodeId>,
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::NodeId;
    use crate::core::error::{Error, Result, VectorError};
    use crate::index::vector::hnsw::{FilterCallbackGuard, HnswIndex};
    use crate::index::vector::temporal::search::{exact_supported, index_score, top_k};

    impl HnswIndex {
        /// Whether a score for each of `count` nodes costs no more than an index
        /// search for `candidates` nodes. `searchable` is the number of nodes
        /// that a search can return.
        ///
        /// One node costs about the same in both
        /// (`docs/performance/ledger/scoped-search.md`). A set of more than half
        /// of the index does not need the scores: the search finds enough of its
        /// nodes at once.
        ///
        /// Always false when only the index can compute its scores (a quantized
        /// index, or a metric without an exact form).
        pub(in crate::index::vector::hnsw) fn scoring_is_cheaper(
            &self,
            count: usize,
            candidates: usize,
            searchable: usize,
        ) -> bool {
            // A search never reads fewer than `ef_search` nodes.
            count <= candidates.max(self.get_ef_search())
                && count <= searchable / 2
                && exact_supported(&self.config)
        }

        /// The `k` nodes of `ids` nearest to `query` that `predicate` accepts,
        /// best first, then by id.
        ///
        /// The vectors come from the index, so this gives the nodes and the
        /// scores that a search of the whole index gives.
        pub(in crate::index::vector::hnsw) fn score_members<F>(
            &self,
            query: &[f32],
            k: usize,
            ids: &[NodeId],
            predicate: &F,
        ) -> Result<Vec<(NodeId, f32)>>
        where
            F: Fn(&NodeId) -> bool,
        {
            // `add` can wait for `inner` while it holds an entry of `id_mapping`,
            // so take every key before `inner`.
            let keys: Vec<(NodeId, u64)> = ids
                .iter()
                .filter(|id| {
                    let _guard = FilterCallbackGuard::new();
                    predicate(id)
                })
                .filter_map(|id| Some((*id, *self.id_mapping.get(id)?)))
                .collect();

            let mut vector = vec![0.0f32; self.config.dimensions];
            let mut hits = Vec::with_capacity(keys.len());
            let index = self.inner.read();
            for (id, key) in keys {
                let found = index.get(key, &mut vector).map_err(|e| {
                    Error::Vector(VectorError::IndexError(format!(
                        "Failed to read a vector: {e}"
                    )))
                })?;
                // A concurrent delete can remove the vector after the key read.
                if found > 0 {
                    hits.push((id, index_score(self.config.metric, query, &vector)));
                }
            }
            drop(index);
            Ok(top_k(hits, k))
        }
    }
}

#[cfg(test)]
mod tests;
