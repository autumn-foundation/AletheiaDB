//! "The Cartographer" - Semantic Graph Clustering
//!
//! This module implements functionality to analyze the vector space of the graph,
//! identify natural clusters, and reify them as explicit "Region" nodes.
//!
//! # Overview
//!
//! The Cartographer uses K-Means clustering to group nodes based on their vector embeddings.
//! It can then "reify" these clusters by creating new "Region" nodes in the graph and
//! connecting the original nodes to their assigned regions.
//!
//! This transforms implicit semantic relationships (similarity in vector space) into
//! explicit structural relationships (edges in the graph), allowing for hybrid queries
//! that combine semantic and structural reasoning.
//!
//! # Example
//!
//! ```rust
//! # use aletheiadb::{AletheiaDB, PropertyMapBuilder};
//! # use aletheiadb::index::vector::{HnswConfig, DistanceMetric};
//! # use aletheiadb::semantic_search::cartographer::Cartographer;
//! #
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! // 1. Setup database and vectors
//! let db = AletheiaDB::new()?;
//! db.enable_vector_index("embedding", HnswConfig::new(2, DistanceMetric::Euclidean))?;
//!
//! // Create nodes (Cluster 1: near origin)
//! db.create_node("Point", PropertyMapBuilder::new().insert_vector("embedding", &[0.0, 0.0]).build())?;
//! db.create_node("Point", PropertyMapBuilder::new().insert_vector("embedding", &[0.1, 0.1]).build())?;
//!
//! // Create nodes (Cluster 2: far away)
//! db.create_node("Point", PropertyMapBuilder::new().insert_vector("embedding", &[10.0, 10.0]).build())?;
//! db.create_node("Point", PropertyMapBuilder::new().insert_vector("embedding", &[10.1, 10.1]).build())?;
//!
//! // 2. Analyze
//! let cartographer = Cartographer::new(&db);
//! let clusters = cartographer.analyze("embedding", 2)?;
//!
//! // 3. Reify (Create "Region" nodes)
//! let region_ids = cartographer.reify(&clusters)?;
//! assert_eq!(region_ids.len(), 2);
//!
//! // 4. Check results
//! // Use scan with label filter properly
//! let regions = db.query()
//!     .scan_label("Region")
//!     .execute(&db)?;
//!
//! let count = regions.count();
//! println!("Created {} regions", count);
//! assert_eq!(count, 2);
//! # Ok(())
//! # }
//! ```

use crate::core::NodeId;
use crate::{AletheiaDB, PropertyMapBuilder, WriteOps};
use std::collections::HashMap;

/// The result of a clustering operation.
#[derive(Debug, Clone)]
pub struct ClusteringResult {
    /// The centroids of the clusters.
    pub centroids: Vec<Vec<f32>>,
    /// Mapping of node ID to cluster index.
    pub assignments: HashMap<NodeId, usize>,
}

/// The Cartographer maps the semantic landscape of the graph.
///
/// It provides methods to perform K-Means clustering on node embeddings
/// and to materialize those clusters as nodes in the graph.
pub struct Cartographer<'a> {
    pub(crate) db: &'a AletheiaDB,
}

impl<'a> Cartographer<'a> {
    /// Create a new Cartographer instance.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Analyzes the graph to find clusters based on the given vector property.
    ///
    /// This performs K-Means clustering on the vectors found in the specified property.
    ///
    /// # Arguments
    ///
    /// * `property` - The property name containing the vector embeddings (e.g., "embedding").
    /// * `k` - The number of clusters to find.
    ///
    /// # Returns
    ///
    /// A `ClusteringResult` containing centroids and node assignments.
    pub fn analyze(
        &self,
        property: &str,
        k: usize,
    ) -> crate::core::error::Result<ClusteringResult> {
        // Step 1: Harvest vectors
        // We use the query engine to scan all nodes.
        let results = self
            .db
            .query()
            .scan(None) // Scan all nodes
            .execute(self.db)?;

        let mut data: Vec<(NodeId, Vec<f32>)> = Vec::new();

        for row_result in results {
            let row = row_result?;
            #[allow(clippy::collapsible_if)]
            if let Some(node) = row.entity.as_node() {
                if let Some(prop_val) = node.get_property(property) {
                    if let Some(vector) = prop_val.as_vector() {
                        // We need to own the vector for clustering
                        data.push((node.id, vector.to_vec()));
                    }
                }
            }
        }

        // Step 2: Cluster
        let kmeans = KMeans::new(k);
        let result = kmeans.train(&data);

        Ok(result)
    }

    /// Reifies the clusters as "Region" nodes in the graph.
    ///
    /// This method creates a "Region" node for each cluster and links all
    /// member nodes to it with a "LOCATED_IN" edge.
    ///
    /// # Structure Created
    ///
    /// - **Nodes**: `(:Region { name: "Region N", cluster_id: N, centroid: [...] })`
    /// - **Edges**: `(:Node)-[:LOCATED_IN]->(:Region)`
    ///
    /// # Returns
    ///
    /// The NodeIds of the created Region nodes.
    pub fn reify(&self, clustering: &ClusteringResult) -> crate::core::error::Result<Vec<NodeId>> {
        self.db.write(|tx| {
            let mut region_ids = Vec::new();

            // Create Region nodes
            for (cluster_idx, centroid) in clustering.centroids.iter().enumerate() {
                // Create a "Region" node
                // We store the centroid as a property "centroid"
                let props = PropertyMapBuilder::new()
                    .insert("name", format!("Region {}", cluster_idx))
                    .insert("cluster_id", cluster_idx as i64)
                    .insert_vector("centroid", centroid)
                    .build();

                // We use "Region" as the label
                let region_id = tx.create_node("Region", props)?;
                region_ids.push(region_id);
            }

            // Create edges
            for (node_id, cluster_idx) in &clustering.assignments {
                if *cluster_idx < region_ids.len() {
                    let region_id = region_ids[*cluster_idx];

                    // Link node -> region
                    tx.create_edge(
                        *node_id,
                        region_id,
                        "LOCATED_IN",
                        PropertyMapBuilder::new().build(),
                    )?;
                }
            }

            Ok(region_ids)
        })
    }
}

/// Simple K-Means implementation.
pub(crate) struct KMeans {
    k: usize,
    max_iterations: usize,
}

impl KMeans {
    fn new(k: usize) -> Self {
        Self {
            k,
            max_iterations: 100,
        }
    }

    fn train(&self, data: &[(NodeId, Vec<f32>)]) -> ClusteringResult {
        if data.is_empty() {
            return ClusteringResult {
                centroids: Vec::new(),
                assignments: HashMap::new(),
            };
        }

        let dimensions = data[0].1.len();
        // Handle case where k > data.len()
        let effective_k = self.k.min(data.len());
        let mut centroids: Vec<Vec<f32>> = Vec::with_capacity(effective_k);

        // Initialize centroids deterministically to avoid adding `rand` dependency
        // We pick points spaced out in the input list.
        if effective_k > 0 {
            let step = data.len().checked_div(effective_k).unwrap_or(0);
            for i in 0..effective_k {
                let idx = (i * step).min(data.len() - 1);
                centroids.push(data[idx].1.clone());
            }
        }

        let mut assignments: HashMap<NodeId, usize> = HashMap::new();

        for _iteration in 0..self.max_iterations {
            let mut changes = 0;
            let mut new_assignments: HashMap<NodeId, usize> = HashMap::new();
            let mut sums = vec![vec![0.0; dimensions]; effective_k];
            let mut counts = vec![0; effective_k];

            // Assign step
            for (node_id, vector) in data {
                let mut best_cluster = 0;
                let mut best_dist = f32::MAX;

                for (i, centroid) in centroids.iter().enumerate() {
                    let dist = euclidean_distance_sq(vector, centroid);
                    if dist < best_dist {
                        best_dist = dist;
                        best_cluster = i;
                    }
                }

                new_assignments.insert(*node_id, best_cluster);
                if let Some(&old_cluster) = assignments.get(node_id) {
                    if old_cluster != best_cluster {
                        changes += 1;
                    }
                } else {
                    changes += 1;
                }

                // Accumulate for update step
                for (d, val) in vector.iter().enumerate() {
                    sums[best_cluster][d] += val;
                }
                counts[best_cluster] += 1;
            }

            assignments = new_assignments;

            // Update step
            for i in 0..effective_k {
                if counts[i] > 0 {
                    for d in 0..dimensions {
                        centroids[i][d] = sums[i][d] / counts[i] as f32;
                    }
                }
                // If a cluster becomes empty, we could re-initialize it, but for simplicity we leave it.
                // In K-Means, empty clusters can happen.
            }

            if changes == 0 {
                break;
            }
        }

        ClusteringResult {
            centroids,
            assignments,
        }
    }
}

fn euclidean_distance_sq(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| (x - y).powi(2)).sum()
}

#[cfg(test)]
mod tests;
