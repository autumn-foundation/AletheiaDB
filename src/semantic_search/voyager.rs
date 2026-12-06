//! Voyager: Maximal Novelty Traversal Engine.
//!
//! "To boldly go where the semantics haven't."
//!
//! Most pathfinding and recommendation systems in AletheiaDB (and graph DBs in general)
//! rely on *similarity* — finding nodes that are close in vector space. This creates
//! filter bubbles and predictable trajectories.
//!
//! Voyager takes the opposite approach. It explores the graph by intentionally
//! choosing the connected node that is **most semantically different** from the current one.
//! It's a "semantic chaos" explorer designed to break out of local minimums and
//! find the most surprising connections.
//!
//! # Use Cases
//! - **Creative Brainstorming**: Jump between radically different concepts.
//! - **Story Generation**: Introduce unexpected plot twists by forcing characters into unfamiliar domains.
//! - **Anomaly Discovery**: Find paths that abruptly shift context.

use crate::AletheiaDB;
use crate::core::error::{Error, Result, StorageError, VectorError};
use crate::core::id::NodeId;
use crate::core::vector::ops::cosine_similarity;
use std::collections::HashSet;

/// The Voyager Engine for finding the path of maximal novelty.
pub struct Voyager<'a> {
    db: &'a AletheiaDB,
}

impl<'a> Voyager<'a> {
    /// Create a new Voyager instance.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Traverse the graph starting from a seed node, always choosing the neighbor
    /// with the *lowest* cosine similarity to the current node.
    ///
    /// The traversal stops if:
    /// - `max_steps` is reached.
    /// - The current node has no outgoing edges.
    /// - All neighbors have already been visited (prevents infinite loops).
    /// - A node lacks the specified vector property.
    ///
    /// # Arguments
    /// * `start_node` - The node to start exploring from.
    /// * `vector_property` - The name of the vector property to use for distance.
    /// * `max_steps` - The maximum length of the path to return.
    ///
    /// # Returns
    /// A sequential list of `NodeId`s representing the path taken, starting with `start_node`.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// use aletheiadb::AletheiaDB;
    /// use aletheiadb::semantic_search::voyager::Voyager;
    /// use aletheiadb::core::id::NodeId;
    ///
    /// let db = AletheiaDB::new()?;
    /// let voyager = Voyager::new(&db);
    /// let start_node = NodeId::new(1)?; // Assuming this node exists
    ///
    /// // Traverse up to 10 steps, always picking the most semantically novel neighbor
    /// let path = voyager.traverse(start_node, "embedding", 10)?;
    ///
    /// println!("Voyager explored {} nodes.", path.len());
    /// # Ok(())
    /// # }
    /// ```
    pub fn traverse(
        &self,
        start_node: NodeId,
        vector_property: &str,
        max_steps: usize,
    ) -> Result<Vec<NodeId>> {
        let mut path = Vec::new();
        let mut visited = HashSet::new();

        let mut current = start_node;
        path.push(current);
        visited.insert(current);

        for _ in 0..max_steps {
            // Get current node's vector
            let current_vec = self.get_vector(current, vector_property)?;

            let edges = self.db.get_outgoing_edges(current);
            if edges.is_empty() {
                break; // Dead end
            }

            let mut least_similar_neighbor = None;
            let mut lowest_similarity = f32::MAX;

            for edge_id in edges {
                if let Ok(edge) = self.db.get_edge(edge_id) {
                    let neighbor = edge.target;

                    // Skip visited to prevent cycles
                    if visited.contains(&neighbor) {
                        continue;
                    }

                    // Try to get neighbor's vector. If it doesn't have one, we can either
                    // ignore it or treat it as highly novel. Let's ignore it to keep it semantic.
                    if let Ok(neighbor_vec) = self.get_vector(neighbor, vector_property) {
                        let sim = cosine_similarity(&current_vec, &neighbor_vec)?;

                        if sim < lowest_similarity {
                            lowest_similarity = sim;
                            least_similar_neighbor = Some(neighbor);
                        }
                    }
                }
            }

            match least_similar_neighbor {
                Some(next_node) => {
                    path.push(next_node);
                    visited.insert(next_node);
                    current = next_node;
                }
                None => {
                    // All neighbors visited or lack vectors
                    break;
                }
            }
        }

        Ok(path)
    }

    /// Helper to extract a vector from a node.
    fn get_vector(&self, node_id: NodeId, property: &str) -> Result<Vec<f32>> {
        let node = self
            .db
            .get_node(node_id)
            .map_err(|_| Error::Storage(StorageError::NodeNotFound(node_id)))?;

        let val = node.properties.get(property).ok_or_else(|| {
            Error::Vector(VectorError::IndexError(format!(
                "Property '{}' missing on node {}",
                property, node_id
            )))
        })?;

        let vec = val.as_vector().ok_or_else(|| {
            Error::Vector(VectorError::IndexError(format!(
                "Property '{}' is not a vector on node {}",
                property, node_id
            )))
        })?;

        Ok(vec.to_vec())
    }
}

#[cfg(test)]
mod tests;
