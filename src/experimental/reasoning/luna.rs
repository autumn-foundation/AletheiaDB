//! Luna: Semantic Subgraph Synthesis.
//!
//! "What holds these ideas together?"
//!
//! Luna explores a set of connected or related concepts (seeds), computes their
//! semantic "center of gravity" (centroid), and dynamically instantiates a new
//! node representing that core concept. It then automatically connects this new
//! core node back to the seeds, thereby structurally materializing a previously
//! implicit relationship.
//!
//! # Concepts
//! - **Synthesis**: The creation of a new "Core" node from the semantic average of seeds.
//! - **Materialization**: Automatically adding structural edges (`CORE_OF`) from the
//!   new node to the original seed nodes.

#![allow(clippy::collapsible_if)]

use crate::AletheiaDB;
use crate::api::transaction::WriteOps;
use crate::core::error::{Error, Result, VectorError};
use crate::core::id::NodeId;
use crate::core::property::PropertyMapBuilder;

/// The Luna Engine for Semantic Synthesis.
pub struct Luna<'a> {
    db: &'a AletheiaDB,
}

#[cfg(feature = "semantic-reasoning")]
impl<'a> Luna<'a> {
    /// Create a new Luna instance.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Synthesize a core concept from a set of seed nodes.
    ///
    /// # Arguments
    /// * `seeds` - The source nodes to synthesize.
    /// * `property` - The vector property to use for calculation and assignment.
    /// * `label` - The label for the newly created core node.
    ///
    /// # Returns
    /// The `NodeId` of the newly synthesized core node.
    pub fn synthesize_core(&self, seeds: &[NodeId], property: &str, label: &str) -> Result<NodeId> {
        if seeds.is_empty() {
            return Err(Error::other(
                "Cannot synthesize from an empty set of seeds.",
            ));
        }

        // 1. Fetch Vectors from seeds
        let mut vectors = Vec::with_capacity(seeds.len());
        for &node_id in seeds {
            let node = self.db.get_node(node_id)?;
            if let Some(val) = node.properties.get(property) {
                if let Some(vec) = val.as_vector() {
                    vectors.push(vec.to_vec());
                }
            }
        }

        if vectors.is_empty() {
            return Err(Error::Vector(VectorError::IndexError(format!(
                "No vectors found in property '{}' for the given seeds.",
                property
            ))));
        }

        // 2. Calculate Centroid
        let dim = vectors[0].len();
        let mut centroid = vec![0.0; dim];
        for vec in &vectors {
            if vec.len() != dim {
                return Err(Error::Vector(VectorError::DimensionMismatch {
                    expected: dim,
                    actual: vec.len(),
                }));
            }
            for (i, val) in vec.iter().enumerate() {
                centroid[i] += val;
            }
        }

        // Normalize the centroid to unit length for directional semantics (Cosine)
        let centroid = crate::core::vector::ops::normalize(&centroid);

        // 3. Materialize: Create new node and edges
        let new_node_id = self.db.write(|tx| {
            // Build properties for the new core node
            let props = PropertyMapBuilder::new()
                .insert_vector(property, &centroid)
                .build();

            // Create the Core Node
            let core_node_id = tx.create_node(label, props)?;

            // Create edges from the Core Node to the Seeds
            let edge_props = PropertyMapBuilder::new().build();
            for &seed_id in seeds {
                // Ensure we don't try to link to a seed that failed to provide a vector?
                // Actually, linking to all requested seeds makes structural sense even if they lacked the vector.
                tx.create_edge(core_node_id, seed_id, "CORE_OF", edge_props.clone())?;
            }

            Ok::<NodeId, Error>(core_node_id)
        })?;

        Ok(new_node_id)
    }
}

#[cfg(all(test, feature = "semantic-reasoning"))]
mod tests;
