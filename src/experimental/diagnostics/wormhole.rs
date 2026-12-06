//! Wormhole: Detecting Semantic-Structural Gaps.
//!
//! "Mind the Gap."
//!
//! The Wormhole Detector identifies pairs of nodes that are **semantically similar** (close in vector space)
//! but **structurally distant** (or disconnected) in the graph.
//! These represent "latent edges" or "missing links" in the knowledge graph.
//!
//! # Use Cases
//! - **Link Prediction**: Suggesting new edges based on semantic similarity.
//! - **Anomaly Detection**: Finding nodes that "should be connected" but aren't.
//! - **Serendipity**: Discovering unexpected relationships.
//!
//! # Example
//! ```rust,no_run
//! use aletheiadb::AletheiaDB;
//! use aletheiadb::experimental::wormhole::WormholeDetector;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let db = AletheiaDB::new()?;
//! # let node_id_1 = db.create_node("Node", Default::default())?;
//! # let node_id_2 = db.create_node("Node", Default::default())?;
//! let detector = WormholeDetector::new(&db);
//!
//! // Find candidates for wormholes (e.g., all Person nodes)
//! let candidates = vec![node_id_1, node_id_2]; // Populate with actual IDs
//!
//! // Find wormholes: Top 10 similar nodes, max 2 hops structural distance
//! let wormholes = detector.find_wormholes(&candidates, 10, 2)?;
//!
//! for w in wormholes {
//!     println!("Found wormhole from {} to {} (similarity: {}, distance: {:?})",
//!         w.source, w.target, w.similarity, w.structural_distance);
//! }
//! # Ok(())
//! # }
//! ```

use crate::AletheiaDB;
use crate::core::error::Result;
use crate::core::id::NodeId;
use std::collections::{HashSet, VecDeque};

/// A detected wormhole (semantic shortcut).
#[derive(Debug, Clone, PartialEq)]
pub struct Wormhole {
    /// The source node of the wormhole.
    pub source: NodeId,
    /// The target node (semantically close to source).
    pub target: NodeId,
    /// The semantic similarity score (e.g., cosine similarity).
    pub similarity: f32,
    /// The shortest path distance in the graph.
    /// `None` if no path exists within `max_hops`.
    pub structural_distance: Option<usize>,
}

/// Detector for finding semantic wormholes.
pub struct WormholeDetector<'a> {
    db: &'a AletheiaDB,
}

impl<'a> WormholeDetector<'a> {
    /// Create a new WormholeDetector.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Find wormholes for a set of candidate nodes.
    ///
    /// For each candidate:
    /// 1. Finds `k` most similar nodes in vector space.
    /// 2. Checks structural distance to each similar node using BFS up to `max_hops`.
    /// 3. Returns pairs where distance is `None` (disconnected or > max_hops).
    ///
    /// # Arguments
    ///
    /// * `candidates` - List of source nodes to check.
    /// * `k` - Number of nearest semantic neighbors to consider.
    /// * `max_hops` - Maximum graph distance to search before considering it a wormhole.
    pub fn find_wormholes(
        &self,
        candidates: &[NodeId],
        k: usize,
        max_hops: usize,
    ) -> Result<Vec<Wormhole>> {
        let mut wormholes = Vec::new();

        for &source in candidates {
            // Find semantic neighbors using the default vector index.
            // Note: the similarity search excludes the query node itself.
            let semantic_neighbors = self
                .db
                .similarity_search(crate::SimilarityQuery::from_node(source).k(k))?;

            for (target, similarity) in semantic_neighbors {
                // Check structural distance
                let distance = self.bfs_distance(source, target, max_hops)?;

                // If distance is None, it means no path within max_hops was found.
                // This is a candidate for a wormhole (strong semantic link, weak/no structural link).
                if distance.is_none() {
                    wormholes.push(Wormhole {
                        source,
                        target,
                        similarity,
                        structural_distance: None,
                    });
                }
            }
        }

        Ok(wormholes)
    }

    /// Calculate shortest path distance using BFS up to max_depth.
    ///
    /// Returns:
    /// - `Ok(Some(d))` if path found with length `d <= max_depth`.
    /// - `Ok(None)` if no path found within `max_depth`.
    fn bfs_distance(&self, start: NodeId, end: NodeId, max_depth: usize) -> Result<Option<usize>> {
        if start == end {
            return Ok(Some(0));
        }

        let mut queue = VecDeque::new();
        queue.push_back((start, 0));

        let mut visited = HashSet::new();
        visited.insert(start);

        while let Some((current, depth)) = queue.pop_front() {
            if depth >= max_depth {
                // If we reached max depth and haven't found target,
                // we stop this branch. If queue empties, we return None.
                continue;
            }

            // Iterate over outgoing edges
            let edges_iter = self.db.current.get_outgoing_edges_iter(current);
            for edge_id in edges_iter {
                // Resolve target node (zero-copy)
                let target = self.db.current.get_edge_target(edge_id)?;

                if target == end {
                    return Ok(Some(depth + 1));
                }

                if visited.insert(target) {
                    queue.push_back((target, depth + 1));
                }
            }
        }

        Ok(None)
    }
}

#[cfg(test)]
mod tests;
