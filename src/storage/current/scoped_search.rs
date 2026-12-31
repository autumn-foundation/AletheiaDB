//! Similarity search in a namespace scope, with an optional label.

use crate::core::error::Result;
use crate::core::id::NodeId;
use crate::core::interning::InternedString;
use crate::core::namespace::NamespaceScope;
use crate::index::vector::hnsw::Members;
use crate::storage::current::CurrentStorage;

impl CurrentStorage {
    /// The `k` nodes nearest to `embedding` that are in `scope` and have
    /// `label`, best first. `None` is the default vector property, or any label.
    ///
    /// The answer has fewer than `k` nodes only when the scope does.
    pub(crate) fn find_similar_by_embedding_in_scope(
        &self,
        property: Option<&str>,
        embedding: &[f32],
        k: usize,
        scope: &NamespaceScope,
        label: Option<InternedString>,
    ) -> Result<Vec<(NodeId, f32)>> {
        let (_, index, config) = self.get_vector_index_internal(property)?;
        Self::validate_embedding_dimensions(embedding, &config)?;
        self.search_scope(&index, embedding, k, scope, label, None)
    }

    /// The `k` nodes in `scope` nearest to the vector of `node`, without `node`
    /// itself.
    pub(crate) fn find_similar_by_node_in_scope(
        &self,
        property: Option<&str>,
        node: NodeId,
        k: usize,
        scope: &NamespaceScope,
    ) -> Result<Vec<(NodeId, f32)>> {
        let (property, index, _) = self.get_vector_index_internal(property)?;
        let vector = self.get_node_vector(node, &property)?;
        self.search_scope(&index, &vector, k, scope, None, Some(node))
    }

    fn search_scope(
        &self,
        index: &crate::index::vector::hnsw::HnswIndex,
        query: &[f32],
        k: usize,
        scope: &NamespaceScope,
        label: Option<InternedString>,
        exclude: Option<NodeId>,
    ) -> Result<Vec<(NodeId, f32)>> {
        // Test each candidate instead of a list of the members of the scope,
        // which made each query O(members) (10,000 nodes in the default
        // namespace put MCP `find_similar` at 2.6x its p50 baseline). The index
        // asks for the list only when the scope is small.
        let resolved = scope.resolve();
        let accepts = |id: &NodeId| {
            exclude != Some(*id)
                && resolved.contains_by(|ns| self.node_in_namespace_id(*id, ns))
                && label.is_none_or(|label| self.node_has_label_ungated(*id, label))
        };

        let namespaces = scope.explicit_namespaces();
        let in_namespaces = namespaces
            .as_ref()
            .map(|list| list.iter().map(|ns| self.namespace_node_count(ns)).sum());
        let with_label = label.map(|label| self.indexes.label_node_count(label));
        let count: Option<usize> = match (in_namespaces, with_label) {
            (Some(a), Some(b)) => Some(std::cmp::min::<usize>(a, b)),
            (a, b) => a.or(b),
        };
        let ids = || match (label, &namespaces) {
            (Some(label), _) => self.label_candidates(label, namespaces.as_deref()),
            (None, Some(namespaces)) => self.member_node_ids(namespaces),
            (None, None) => Vec::new(),
        };
        let members = count.map(|count| Members { count, ids: &ids });
        index.search_among(query, k, accepts, members)
    }
}

#[cfg(test)]
mod tests;
