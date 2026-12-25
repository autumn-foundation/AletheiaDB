//! Unified vector-similarity query builder (Issue #352).
//!
//! Historically, AletheiaDB exposed several closely-related vector search methods
//! (`find_similar`, `find_similar_with_label`, `find_similar_by_embedding`,
//! `find_similar_by_embedding_with_label`, `find_similar_as_of`) whose names drifted
//! apart and which would multiply combinatorially as new filters were added.
//!
//! [`SimilarityQuery`] replaces that surface with a single extensible builder that is
//! passed to [`AletheiaDB::similarity_search`](crate::AletheiaDB::similarity_search).
//! Adding a new filter (e.g. a score threshold) becomes a new
//! builder method rather than a new top-level database method.
//!
//! # Examples
//!
//! ```ignore
//! use aletheiadb::SimilarityQuery;
//!
//! // Most similar nodes to an existing node.
//! let similar = db.similarity_search(SimilarityQuery::from_node(node_id).k(10))?;
//!
//! // Most similar Documents to a raw embedding.
//! let similar = db.similarity_search(
//!     SimilarityQuery::from_embedding(&embedding)
//!         .k(10)
//!         .with_label("Document"),
//! )?;
//!
//! // Search the index of one property when several are enabled.
//! let similar = db.similarity_search(
//!     SimilarityQuery::from_embedding(&embedding).property("title_embedding").k(10),
//! )?;
//!
//! // Temporal search at a point in time.
//! let similar = db.similarity_search(
//!     SimilarityQuery::from_embedding(&embedding).k(10).at_time(timestamp),
//! )?;
//! ```

use crate::core::id::NodeId;
use crate::core::temporal::Timestamp;

/// Default number of neighbours returned when [`SimilarityQuery::k`] is not set.
pub const DEFAULT_K: usize = 10;

/// The origin of a similarity search: either an existing node or a raw embedding.
#[derive(Debug, Clone, PartialEq)]
pub enum SimilaritySource {
    /// Search for nodes similar to an existing node's indexed embedding.
    Node(NodeId),
    /// Search for nodes similar to an externally-supplied embedding vector.
    Embedding(Vec<f32>),
}

/// A declarative, extensible description of a vector similarity search.
///
/// Construct with [`SimilarityQuery::from_node`] or [`SimilarityQuery::from_embedding`],
/// refine with the fluent setters, then pass it to
/// [`AletheiaDB::similarity_search`](crate::AletheiaDB::similarity_search).
#[must_use = "SimilarityQuery does nothing unless passed to db.similarity_search()"]
#[derive(Debug, Clone, PartialEq)]
pub struct SimilarityQuery {
    source: SimilaritySource,
    k: usize,
    property: Option<String>,
    label: Option<String>,
    timestamp: Option<Timestamp>,
    /// Optional provenance-weighted fusion policy (Issue #3372). When set, pass
    /// the query to
    /// [`AletheiaDB::similarity_search_fused`](crate::AletheiaDB::similarity_search_fused);
    /// the plain [`AletheiaDB::similarity_search`](crate::AletheiaDB::similarity_search)
    /// ignores it, preserving byte-for-byte behavior (AC2).
    #[cfg(feature = "semantic-retrieval-fusion")]
    fusion: Option<crate::db::fusion::FusionPolicy>,
}

impl SimilarityQuery {
    /// Search for nodes similar to an existing node's indexed embedding.
    ///
    /// The query node itself is excluded from the results.
    pub fn from_node(node_id: NodeId) -> Self {
        Self {
            source: SimilaritySource::Node(node_id),
            k: DEFAULT_K,
            property: None,
            label: None,
            timestamp: None,
            #[cfg(feature = "semantic-retrieval-fusion")]
            fusion: None,
        }
    }

    /// Search for nodes similar to an externally-supplied embedding vector.
    ///
    /// Useful for query embeddings that don't correspond to any node in the graph.
    pub fn from_embedding(embedding: impl Into<Vec<f32>>) -> Self {
        Self {
            source: SimilaritySource::Embedding(embedding.into()),
            k: DEFAULT_K,
            property: None,
            label: None,
            timestamp: None,
            #[cfg(feature = "semantic-retrieval-fusion")]
            fusion: None,
        }
    }

    /// Set the maximum number of results to return (defaults to [`DEFAULT_K`]).
    pub fn k(mut self, k: usize) -> Self {
        self.k = k;
        self
    }

    /// Search the vector index of this property.
    ///
    /// Without it, the search uses the default index: the alphabetically first
    /// indexed property. Name the property when the database has more than one
    /// vector index.
    pub fn property(mut self, property: impl Into<String>) -> Self {
        self.property = Some(property.into());
        self
    }

    /// Restrict results to nodes carrying the given label.
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Perform the search against the temporal vector index as of `timestamp`.
    pub fn at_time(mut self, timestamp: impl Into<Timestamp>) -> Self {
        self.timestamp = Some(timestamp.into());
        self
    }

    /// The configured search origin.
    pub(crate) fn source(&self) -> &SimilaritySource {
        &self.source
    }

    /// The configured result limit.
    pub(crate) fn limit(&self) -> usize {
        self.k
    }

    /// The configured vector property, if any.
    pub(crate) fn property_name(&self) -> Option<&str> {
        self.property.as_deref()
    }

    /// The configured label filter, if any.
    pub(crate) fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    /// The configured temporal point, if any.
    pub(crate) fn timestamp(&self) -> Option<Timestamp> {
        self.timestamp
    }

    /// Attach a provenance-weighted [`FusionPolicy`](crate::db::fusion::FusionPolicy)
    /// (Issue #3372).
    ///
    /// The policy is honored only by
    /// [`AletheiaDB::similarity_search_fused`](crate::AletheiaDB::similarity_search_fused);
    /// [`AletheiaDB::similarity_search`](crate::AletheiaDB::similarity_search)
    /// ignores it, so setting it never changes pure-similarity results (AC2).
    #[cfg(feature = "semantic-retrieval-fusion")]
    pub fn fusion(mut self, policy: crate::db::fusion::FusionPolicy) -> Self {
        self.fusion = Some(policy);
        self
    }

    /// The configured fusion policy, if any.
    #[cfg(feature = "semantic-retrieval-fusion")]
    pub(crate) fn fusion_policy(&self) -> Option<&crate::db::fusion::FusionPolicy> {
        self.fusion.as_ref()
    }
}

#[cfg(test)]
mod tests;
