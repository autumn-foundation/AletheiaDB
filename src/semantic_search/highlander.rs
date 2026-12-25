//! Highlander: Semantic Entity Resolution.
//!
//! "There can be only one."
//!
//! This module provides tools to identify and merge duplicate nodes in the graph.
//! It uses vector similarity to find candidates and graph transactions to merge them.
//!
//! # Use Cases
//! - **Entity Resolution**: "J. Smith" vs "John Smith".
//! - **Deduplication**: Cleaning up data ingestion errors.
//! - **Knowledge Fusion**: Merging two knowledge graphs.

use crate::AletheiaDB;
use crate::api::transaction::{ReadOps, WriteOps};
use crate::core::id::NodeId;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;
use crate::{Error, Result, StorageError};

/// Detector for finding potential duplicate nodes.
///
/// # Example
///
/// ```rust,no_run
/// use aletheiadb::AletheiaDB;
/// use aletheiadb::semantic_search::highlander::HighlanderDetector;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let db = AletheiaDB::new()?;
/// let detector = HighlanderDetector::new(&db);
///
/// // Find candidates similar to node_id
/// // let candidates = detector.find_duplicates(node_id, 0.9, 5)?;
/// # Ok(())
/// # }
/// ```
pub struct HighlanderDetector<'a> {
    db: &'a AletheiaDB,
}

impl<'a> HighlanderDetector<'a> {
    /// Create a new HighlanderDetector.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Find potential duplicates for a given node.
    ///
    /// Compares embeddings of the default (alphabetically first) vector index.
    /// Use [`find_duplicates_in`](Self::find_duplicates_in) when the database
    /// has more than one.
    ///
    /// # Arguments
    /// * `target` - The node to check.
    /// * `threshold` - Minimum similarity score (0.0 to 1.0).
    /// * `limit` - Maximum number of candidates.
    pub fn find_duplicates(
        &self,
        target: NodeId,
        threshold: f32,
        limit: usize,
    ) -> Result<Vec<(NodeId, f32)>> {
        self.db
            .similarity_search(crate::SimilarityQuery::from_node(target).k(limit))
            .map(|candidates| at_or_above(candidates, threshold))
    }

    /// Find potential duplicates for a given node by the embeddings under
    /// `property`, which must have a vector index.
    pub fn find_duplicates_in(
        &self,
        property: &str,
        target: NodeId,
        threshold: f32,
        limit: usize,
    ) -> Result<Vec<(NodeId, f32)>> {
        self.db
            .find_similar_in(property, target, limit)
            .map(|candidates| at_or_above(candidates, threshold))
    }
}

fn at_or_above(mut candidates: Vec<(NodeId, f32)>, threshold: f32) -> Vec<(NodeId, f32)> {
    candidates.retain(|&(_, score)| score >= threshold);
    candidates
}

/// Merger for combining two nodes into one.
pub struct EntityMerger<'a> {
    db: &'a AletheiaDB,
}

impl<'a> EntityMerger<'a> {
    /// Create a new EntityMerger.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Merge a victim node into a survivor node.
    ///
    /// This moves all edges from the victim to the survivor, merges properties,
    /// and deletes the victim.
    ///
    /// # Arguments
    /// * `survivor` - The node that will remain.
    /// * `victim` - The node that will be merged and deleted.
    ///
    /// # Errors
    /// Returns `Error::Other` if `survivor` and `victim` are the same node.
    pub fn merge(&self, survivor: NodeId, victim: NodeId) -> Result<()> {
        if survivor == victim {
            return Err(Error::other(
                "Cannot merge a node into itself (survivor == victim)",
            ));
        }

        self.db.write(|tx| {
            // 1. Move Edges
            // We collect all edges connected to the victim.
            // Note: Self-loops appear in both outgoing and incoming lists.
            // We handle them by deduplicating or checking ID.
            let mut edges_processed = std::collections::HashSet::new();

            // Outgoing: Victim -> Target
            let outgoing = tx.get_outgoing_edges(victim)?;
            for edge_id in outgoing {
                if edges_processed.insert(edge_id) {
                    let edge = tx.get_edge(edge_id)?;
                    let new_target = if edge.target == victim {
                        survivor // Handle self-loop: Victim->Victim becomes Survivor->Survivor
                    } else {
                        edge.target
                    };
                    // Resolve label
                    let label = GLOBAL_INTERNER
                        .resolve_with(edge.label, |s| s.to_string())
                        .ok_or_else(|| {
                            Error::Storage(StorageError::InconsistentState {
                                reason: format!(
                                    "Edge label with ID {} not found in interner",
                                    edge.label.as_u32()
                                ),
                            })
                        })?;

                    // Create edge from Survivor -> New Target
                    tx.create_edge(survivor, new_target, &label, edge.properties)?;
                    // Delete old edge
                    tx.delete_edge(edge_id)?;
                }
            }

            // Incoming: Source -> Victim
            let incoming = tx.get_incoming_edges(victim)?;
            for edge_id in incoming {
                if edges_processed.insert(edge_id) {
                    let edge = tx.get_edge(edge_id)?;
                    let new_source = if edge.source == victim {
                        survivor // Handle self-loop (should be caught above, but for safety)
                    } else {
                        edge.source
                    };
                    // Resolve label
                    let label = GLOBAL_INTERNER
                        .resolve_with(edge.label, |s| s.to_string())
                        .ok_or_else(|| {
                            Error::Storage(StorageError::InconsistentState {
                                reason: format!(
                                    "Edge label with ID {} not found in interner",
                                    edge.label.as_u32()
                                ),
                            })
                        })?;

                    // Create edge from New Source -> Survivor
                    tx.create_edge(new_source, survivor, &label, edge.properties)?;
                    // Delete old edge
                    tx.delete_edge(edge_id)?;
                }
            }

            // 2. Merge Properties
            // Strategy: Survivor Wins. We only add properties from Victim that Survivor lacks.
            let victim_node = tx.get_node(victim)?;
            let survivor_node = tx.get_node(survivor)?;

            let mut props_to_add = PropertyMapBuilder::new();
            let mut has_changes = false;

            for (key, val) in victim_node.properties.iter() {
                // Optimized check using interned keys
                if !survivor_node.properties.contains_interned_key(key) {
                    props_to_add = props_to_add.try_insert_by_key(*key, val.clone())?;
                    has_changes = true;
                }
            }

            if has_changes {
                tx.update_node(survivor, props_to_add.build())?;
            }

            // 3. Delete Victim
            // We have manually deleted all edges, so use delete_node to avoid cascade issues with self-loops
            tx.delete_node(victim)?;

            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;
