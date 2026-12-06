#![allow(clippy::collapsible_if)]
//! Alchemy: Semantic Graph Transformation Engine.
//!
//! "Turn lead into gold."
//!
//! Alchemy allows you to define "Semantic Reactions" that automatically evolve your
//! knowledge graph. It unifies Analysis (finding patterns) with Evolution (modifying the graph).
//!
//! # Features
//! - **Crystallize Wormholes**: Turns potential "wormholes" (semantic gaps) into real edges.
//! - **Fuse Synonyms**: Merges nodes that are semantically identical.
//!

//! # Example
//! ```rust,no_run
//! use aletheiadb::AletheiaDB;

//! use aletheiadb::experimental::alchemy::Alchemist;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let db = AletheiaDB::new()?;
//! let alchemist = Alchemist::new(&db);
//!
//! // Turn semantic gaps into "RELATED" edges
//! let count = alchemist.crystallize_wormholes(
//!     &vec![], // candidates (empty = none)
//!     0.9,     // similarity threshold
//!     2,       // max hops (must be disconnected or > 2 hops)
//!     "RELATED"
//! )?;
//! println!("Created {} new edges.", count);
//! # Ok(())
//! # }
//! ```

use crate::AletheiaDB;
use crate::api::transaction::{ReadOps, WriteOps};
use crate::core::error::Result;
use crate::core::id::NodeId;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;
use crate::experimental::wormhole::WormholeDetector;

/// The Alchemist engine for graph transformation.
pub struct Alchemist<'a> {
    db: &'a AletheiaDB,
}

impl<'a> Alchemist<'a> {
    /// Create a new Alchemist instance.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Turn semantic gaps (wormholes) into real edges.
    ///
    /// This method identifies pairs of nodes that are semantically similar but structurally
    /// distant (or disconnected), and creates an edge between them.
    ///
    /// # Arguments
    /// * `candidates` - List of source nodes to check.
    /// * `similarity_threshold` - Minimum cosine similarity (0.0 to 1.0) to justify an edge.
    /// * `max_hops` - Max structural distance to consider "disconnected" (e.g. 2).
    /// * `edge_label` - The label for the new edges (e.g. "RELATED").
    ///
    /// # Returns
    /// The number of edges created.
    pub fn crystallize_wormholes(
        &self,
        candidates: &[NodeId],
        similarity_threshold: f32,
        max_hops: usize,
        edge_label: &str,
    ) -> Result<usize> {
        if candidates.is_empty() {
            return Ok(0);
        }

        let detector = WormholeDetector::new(self.db);
        // Use k=10 neighbors as a reasonable default for semantic search
        let wormholes = detector.find_wormholes(candidates, 10, max_hops)?;

        let created_count = self.db.write(|tx| {
            let mut count = 0;
            for wormhole in wormholes {
                if wormhole.similarity >= similarity_threshold {
                    // Create edge with metadata
                    let props = PropertyMapBuilder::new()
                        .insert("similarity", wormhole.similarity as f64)
                        .insert("crystallized", true)
                        .build();

                    tx.create_edge(wormhole.source, wormhole.target, edge_label, props)?;
                    count += 1;
                }
            }
            Ok::<_, crate::core::error::Error>(count)
        })?;

        Ok(created_count)
    }

    /// Merges highly similar nodes into a single node ("Semantic Fusion").
    ///
    /// This method:
    /// 1. Finds pairs of nodes in `candidates` that exceed `similarity_threshold`.
    /// 2. Designates the node with the lower ID as the "Survivor" and the other as "Victim".
    /// 3. Moves all edges from Victim to Survivor.
    /// 4. Deletes the Victim node.
    ///
    /// # Arguments
    /// * `candidates` - List of nodes to check.
    /// * `similarity_threshold` - Minimum similarity to consider nodes as synonyms.
    ///
    /// # Returns
    /// The number of nodes merged (deleted).
    pub fn fuse_synonyms(&self, candidates: &[NodeId], similarity_threshold: f32) -> Result<usize> {
        use std::collections::HashSet;

        if candidates.len() < 2 {
            return Ok(0);
        }

        // Optimization: Create a set for fast lookup of valid merge targets
        let candidate_set: HashSet<NodeId> = candidates.iter().cloned().collect();

        // 1. Identify pairs to merge
        // We use a simple greedy scan: for each candidate, find similar nodes.
        // We track processed nodes to avoid duplicates or chains in one pass.
        let mut pairs = Vec::new();
        let mut processed = HashSet::new();

        // Limit search to K=5 neighbors to avoid excessive scanning
        for &node_id in candidates {
            if processed.contains(&node_id) {
                continue;
            }

            // Find similar nodes (excludes self)
            // Note: the search might return nodes outside candidates list
            let neighbors = self
                .db
                .similarity_search(crate::SimilarityQuery::from_node(node_id).k(5))?;

            for (neighbor, sim) in neighbors {
                if sim >= similarity_threshold
                    && candidate_set.contains(&neighbor)
                    && !processed.contains(&neighbor)
                {
                    // Found a valid pair within candidates
                    pairs.push((node_id, neighbor));
                    processed.insert(node_id);
                    processed.insert(neighbor);
                    // Greedy match: take the first good match and move on
                    break;
                }
            }
        }

        if pairs.is_empty() {
            return Ok(0);
        }

        // 2. Perform merge in transaction
        let merged_count = self.db.write(|tx| {
            let mut count = 0;
            for (n1, n2) in pairs {
                // Determine Survivor (lower ID implies created earlier, usually "canonical")
                // This is a heuristic; real app might use PageRank or degree centrality.
                let (survivor, victim) = if n1 < n2 { (n1, n2) } else { (n2, n1) };

                // 2a. Move Outgoing Edges
                // Collect edge data first to avoid borrow issues while mutating
                // Actually ReadOps allows reading while WriteTx is active
                let outgoing = tx.get_outgoing_edges(victim)?;
                for edge_id in outgoing {
                    if let Ok(edge) = tx.get_edge(edge_id) {
                        // Resolve label to string for creation
                        let label_str = GLOBAL_INTERNER
                            .resolve_with(edge.label, |s| s.to_string())
                            .unwrap_or_else(|| "UNKNOWN".to_string());

                        // Create new edge from Survivor -> Target
                        // Avoid self-loops if target happens to be the survivor (merging adjacent nodes)
                        if edge.target != survivor {
                            tx.create_edge(
                                survivor,
                                edge.target,
                                &label_str,
                                edge.properties.clone(),
                            )?;
                        }
                    }
                }

                // 2b. Move Incoming Edges
                let incoming = tx.get_incoming_edges(victim)?;
                for edge_id in incoming {
                    if let Ok(edge) = tx.get_edge(edge_id) {
                        let label_str = GLOBAL_INTERNER
                            .resolve_with(edge.label, |s| s.to_string())
                            .unwrap_or_else(|| "UNKNOWN".to_string());

                        // Create new edge from Source -> Survivor
                        if edge.source != survivor {
                            tx.create_edge(
                                edge.source,
                                survivor,
                                &label_str,
                                edge.properties.clone(),
                            )?;
                        }
                    }
                }

                // 2c. Delete Victim
                // delete_node_cascade removes the victim and cleans up its old edges
                tx.delete_node_cascade(victim)?;
                count += 1;
            }
            Ok::<_, crate::core::error::Error>(count)
        })?;

        Ok(merged_count)
    }
}

#[cfg(test)]
#[allow(clippy::collapsible_if)]
mod tests;
