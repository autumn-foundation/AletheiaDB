#![allow(clippy::collapsible_if)]

//! Horizon: Semantic Event Horizon.
//!
//! "Where does a concept end?"
//!
//! The Horizon Engine maps the "Semantic Event Horizon" of a seed node.
//! It explores the graph outward using Breadth-First Search (BFS) and stops traversing
//! along a path as soon as the semantic similarity between the seed node and the current
//! node drops below a specified threshold.
//!
//! The nodes just outside this similarity bubble form the "Event Horizon",
//! clearly defining the boundary where a concept fundamentally shifts into something else.
//!
//! # Use Cases
//! - **Concept Boundaries**: Finding where discussions about "Machine Learning" turn into "General AI".
//! - **Topic Segmentation**: Understanding the hard edges of a cluster or community.
//! - **Semantic Reach**: Measuring how far an idea can travel before losing its meaning.
//!
//! # Example
//! ```rust,no_run
//! // Requires features = ["nova"]
//! use aletheiadb::AletheiaDB;
//! use aletheiadb::semantic_search::horizon::HorizonEngine;
//! use aletheiadb::core::id::NodeId;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let db = AletheiaDB::new()?;
//! # let node_id = db.create_node("Concept", Default::default())?;
//! let horizon = HorizonEngine::new(&db);
//!
//! // Find where the similarity drops below 0.6. Max 5 hops.
//! let result = horizon.map_horizon(node_id, "embedding", 0.6, 5)?;
//!
//! println!("Interior nodes: {}", result.interior.len());
//! println!("Horizon nodes (boundary): {}", result.horizon.len());
//! # Ok(())
//! # }
//! ```

use crate::AletheiaDB;
use crate::api::transaction::ReadOps;
use crate::core::error::{Error, Result, StorageError};
use crate::core::id::NodeId;
use crate::core::vector::ops::cosine_similarity;
use std::collections::{HashSet, VecDeque};

/// DoS-protection cap on the number of distinct nodes a single
/// [`HorizonEngine::map_horizon`] call may visit.
///
/// `map_horizon` runs a bidirectional BFS bounded only by `max_depth` (clamped
/// to 20 at the MCP surface) and a visited set. On a dense component even a
/// modest depth can touch an enormous fraction of the graph, so an untrusted
/// caller could force an expensive traversal. Once the visited set exceeds this
/// generous cap the search aborts with a [`StorageError::CapacityExceeded`]
/// resource-limit error rather than continuing. The cap is deliberately large
/// so it never trips on realistic concept-boundary queries; it exists purely to
/// bound adversarial worst cases.
pub const MAX_HORIZON_VISITED_NODES: usize = 100_000;

/// The result of mapping the Semantic Event Horizon.
#[derive(Debug, Clone, PartialEq)]
pub struct HorizonResult {
    /// Nodes that are inside the semantic bubble (similarity >= threshold).
    pub interior: HashSet<NodeId>,
    /// Nodes that represent the boundary (similarity < threshold), where exploration stopped.
    pub horizon: HashSet<NodeId>,
}

/// The Horizon Engine.
pub struct HorizonEngine<'a> {
    db: &'a AletheiaDB,
}

impl<'a> HorizonEngine<'a> {
    /// Create a new Horizon Engine.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Map the semantic event horizon of a seed node.
    ///
    /// Performance Note: Iterating over outgoing and incoming edges uses `.chain()` instead
    /// of collecting into an intermediate vector, eliminating unnecessary heap allocations and improving performance on large graphs.
    ///
    /// # Arguments
    /// * `seed` - The starting node.
    /// * `property_name` - The vector property to use for semantic comparison.
    /// * `threshold` - The similarity threshold (e.g., 0.6). Nodes below this form the horizon.
    /// * `max_depth` - The maximum number of hops to explore.
    pub fn map_horizon(
        &self,
        seed: NodeId,
        property_name: &str,
        threshold: f32,
        max_depth: usize,
    ) -> Result<HorizonResult> {
        let mut interior = HashSet::new();
        let mut horizon = HashSet::new();
        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();

        self.db.read(|tx| {
            // Get seed vector
            let seed_node = tx.get_node(seed)?;
            let seed_vec = match seed_node
                .get_property(property_name)
                .and_then(|p| p.as_vector())
            {
                Some(v) => v,
                None => {
                    return Err(Error::other(format!(
                        "Seed node {} does not have vector property '{}'",
                        seed, property_name
                    )));
                }
            };

            // Start BFS
            queue.push_back((seed, 0));
            visited.insert(seed);
            interior.insert(seed); // Seed is always in the interior

            while let Some((current_node_id, depth)) = queue.pop_front() {
                if depth >= max_depth {
                    continue;
                }

                // Get all neighbors (both outgoing and incoming for true semantic reach)
                let outgoing = tx
                    .get_outgoing_edges(current_node_id)?
                    .into_iter()
                    .filter_map(|e| tx.get_edge(e).ok().map(|edge| edge.target));

                let incoming = tx
                    .get_incoming_edges(current_node_id)?
                    .into_iter()
                    .filter_map(|e| tx.get_edge(e).ok().map(|edge| edge.source));

                for neighbor_id in outgoing.chain(incoming) {
                    if visited.contains(&neighbor_id) {
                        continue;
                    }

                    visited.insert(neighbor_id);

                    // DoS protection: abort if the traversal has touched more
                    // than the visited-node cap (a dense component can otherwise
                    // reach a huge fraction of the graph within max_depth).
                    if visited.len() > MAX_HORIZON_VISITED_NODES {
                        return Err(StorageError::CapacityExceeded {
                            resource: "semantic_horizon visited nodes".to_string(),
                            current: visited.len(),
                            limit: MAX_HORIZON_VISITED_NODES,
                        }
                        .into());
                    }

                    if let Ok(neighbor_node) = tx.get_node(neighbor_id) {
                        if let Some(neighbor_vec) = neighbor_node
                            .get_property(property_name)
                            .and_then(|p| p.as_vector())
                        {
                            // Calculate similarity with the *seed* node
                            let sim = cosine_similarity(seed_vec, neighbor_vec)?;

                            if sim >= threshold {
                                // Still inside the bubble
                                interior.insert(neighbor_id);
                                queue.push_back((neighbor_id, depth + 1));
                            } else {
                                // Crossed the event horizon
                                horizon.insert(neighbor_id);
                            }
                        }
                    }
                }
            }

            Ok::<(), Error>(())
        })?;

        Ok(HorizonResult { interior, horizon })
    }
}

#[cfg(test)]
mod tests;
