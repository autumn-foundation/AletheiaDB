//! Hindsight: Counterfactual Graph Analysis Engine.
//!
//! "Stop guessing. Start simulating."
//!
//! Hindsight allows you to create a lightweight, in-memory overlay on top of
//! your database state. You can simulate adding, modifying, or removing nodes
//! and edges, then run complex queries (pathfinding, vector search) on the
//! virtual graph without mutating the actual data.
//!
//! # Use Cases
//! - **LLM Reasoning**: "What if this fact were true?"
//! - **Impact Analysis**: "If I delete this edge, is the graph disconnected?"
//! - **Planning**: "If I add these 5 steps, does it create a valid plan?"

#![allow(clippy::collapsible_if)]

use crate::AletheiaDB;
use crate::core::error::{Result, StorageError};
use crate::core::graph::{Edge, Node};
use crate::core::id::{EdgeId, MAX_VALID_ID, NodeId, VersionId};
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::{PropertyMap, PropertyMapBuilder};
use crate::core::temporal::Timestamp;
use std::collections::{HashMap, HashSet, VecDeque};

/// A scenario representing a set of hypothetical changes to the graph.
///
/// This structure holds all the virtual modifications (additions, updates, deletions)
/// that are applied as an overlay on top of the base database state.

#[derive(Debug, Clone)]
pub struct Scenario {
    /// Nodes added in this scenario.
    pub added_nodes: HashMap<NodeId, Node>,
    /// Properties modified on existing nodes (Patch semantics).
    pub modified_nodes: HashMap<NodeId, PropertyMap>,
    /// Nodes removed in this scenario.
    pub removed_nodes: HashSet<NodeId>,

    /// Edges added in this scenario.
    pub added_edges: HashMap<EdgeId, Edge>,
    /// Edges removed in this scenario.
    pub removed_edges: HashSet<EdgeId>,

    /// Adjacency index for added edges (Source -> [EdgeId]).
    pub added_outgoing: HashMap<NodeId, Vec<EdgeId>>,

    /// Counter for generating temporary node IDs.
    next_node_id: u64,
    /// Counter for generating temporary edge IDs.
    next_edge_id: u64,
}

impl Default for Scenario {
    fn default() -> Self {
        Self {
            added_nodes: HashMap::new(),
            modified_nodes: HashMap::new(),
            removed_nodes: HashSet::new(),
            added_edges: HashMap::new(),
            removed_edges: HashSet::new(),
            added_outgoing: HashMap::new(),
            next_node_id: MAX_VALID_ID + 1,
            next_edge_id: MAX_VALID_ID + 1,
        }
    }
}

impl Scenario {
    /// Create a new empty scenario.
    pub fn new() -> Self {
        Self::default()
    }
}

/// A report of the differences between the scenario and the base state.
///
/// This allows you to inspect exactly what changes would be made if the scenario
/// were committed to the actual database.

#[derive(Debug, Clone)]
pub struct HindsightDiff {
    /// Nodes added in this scenario.
    pub added_nodes: HashMap<NodeId, Node>,
    /// Nodes removed in this scenario.
    pub removed_nodes: HashSet<NodeId>,
    /// Nodes modified in this scenario, with their property patches.
    /// Note: This excludes nodes that were modified and subsequently removed.
    pub modified_nodes: HashMap<NodeId, PropertyMap>,
}

/// The Hindsight engine wrapping the database and a scenario.
///
/// # Examples
///
/// ```rust
/// # #[cfg(feature = "semantic-reasoning")]
/// # fn main() -> aletheiadb::core::error::Result<()> {
/// use aletheiadb::AletheiaDB;
/// use aletheiadb::experimental::hindsight::Hindsight;
/// use aletheiadb::core::property::PropertyMapBuilder;
///
/// let db = AletheiaDB::new()?;
/// let mut engine = Hindsight::new(&db);
///
/// // Simulate adding a new node without modifying the actual database
/// let props = PropertyMapBuilder::new().build();
/// let v_id = engine.add_node("TestLabel", props)?;
///
/// // Query the virtual graph
/// let node = engine.get_node(v_id)?;
/// # Ok(())
/// # }
/// # #[cfg(not(feature = "semantic-reasoning"))]
/// # fn main() {}
/// ```
pub struct Hindsight<'a> {
    db: &'a AletheiaDB,
    scenario: Scenario,
    /// Optional base time for temporal simulation.
    /// If None, simulation runs against current state.
    /// If Some((valid_time, tx_time)), simulation runs against historical state.
    base_time: Option<(Timestamp, Timestamp)>,
}

impl<'a> Hindsight<'a> {
    /// Create a new Hindsight engine.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self {
            db,
            scenario: Scenario::new(),
            base_time: None,
        }
    }

    /// Set the base time for the simulation (Time Travel).
    ///
    /// The virtual graph will be based on the state of the database at the specified
    /// valid_time and transaction_time.
    pub fn at(mut self, valid_time: Timestamp, tx_time: Timestamp) -> Self {
        self.base_time = Some((valid_time, tx_time));
        self
    }

    /// Get the current scenario.
    pub fn scenario(&self) -> &Scenario {
        &self.scenario
    }

    /// Compute the difference between the scenario and the base state.
    pub fn diff(&self) -> Result<HindsightDiff> {
        // Filter out modified nodes that are also in removed_nodes
        let mut modified = self.scenario.modified_nodes.clone();
        modified.retain(|id, _| !self.scenario.removed_nodes.contains(id));

        Ok(HindsightDiff {
            added_nodes: self.scenario.added_nodes.clone(),
            removed_nodes: self.scenario.removed_nodes.clone(),
            modified_nodes: modified,
        })
    }

    /// Generate a temporary NodeId.
    fn next_node_id(&mut self) -> NodeId {
        let id = self.scenario.next_node_id;
        self.scenario.next_node_id += 1;
        NodeId::new_unchecked(id)
    }

    /// Generate a temporary EdgeId.
    fn next_edge_id(&mut self) -> EdgeId {
        let id = self.scenario.next_edge_id;
        self.scenario.next_edge_id += 1;
        EdgeId::new_unchecked(id)
    }

    // ==================== Mutation Methods ====================

    /// Simulate adding a node.
    pub fn add_node(&mut self, label: &str, properties: PropertyMap) -> Result<NodeId> {
        let id = self.next_node_id();
        let interned_label = GLOBAL_INTERNER.intern(label)?;
        let node = Node::new(
            id,
            interned_label,
            properties,
            VersionId::new_unchecked(0), // Dummy version
        );
        self.scenario.added_nodes.insert(id, node);
        Ok(id)
    }

    /// Simulate adding an edge.
    pub fn add_edge(
        &mut self,
        source: NodeId,
        target: NodeId,
        label: &str,
        properties: PropertyMap,
    ) -> Result<EdgeId> {
        let id = self.next_edge_id();
        let interned_label = GLOBAL_INTERNER.intern(label)?;
        let edge = Edge::new(
            id,
            interned_label,
            source,
            target,
            properties,
            VersionId::new_unchecked(0), // Dummy version
        );

        self.scenario.added_edges.insert(id, edge);
        self.scenario
            .added_outgoing
            .entry(source)
            .or_default()
            .push(id);

        Ok(id)
    }

    /// Simulate removing a node.
    pub fn remove_node(&mut self, id: NodeId) {
        if self.scenario.added_nodes.contains_key(&id) {
            // Revert addition
            self.scenario.added_nodes.remove(&id);
            // Also need to clean up added_outgoing if we want to be thorough,
            // but filtered access handles it.
        } else {
            self.scenario.removed_nodes.insert(id);
        }
    }

    /// Simulate removing an edge.
    pub fn remove_edge(&mut self, id: EdgeId) {
        if self.scenario.added_edges.contains_key(&id) {
            // Revert addition
            if let Some(edge) = self.scenario.added_edges.remove(&id) {
                // Remove from adjacency
                if let Some(list) = self.scenario.added_outgoing.get_mut(&edge.source) {
                    list.retain(|&e| e != id);
                }
            }
        } else {
            self.scenario.removed_edges.insert(id);
        }
    }

    /// Simulate updating a node (Patch).
    pub fn update_node(&mut self, id: NodeId, properties: PropertyMap) -> Result<()> {
        if let Some(node) = self.scenario.added_nodes.get_mut(&id) {
            // Merge properties into the added node
            let mut builder = PropertyMapBuilder::new();
            for (k, v) in node.properties.iter() {
                if let Some(key_str) = GLOBAL_INTERNER.resolve_with(*k, |s| s.to_string()) {
                    builder = builder.insert(&key_str, v.clone());
                }
            }

            // Apply updates
            for (k, v) in properties.iter() {
                if let Some(key_str) = GLOBAL_INTERNER.resolve_with(*k, |s| s.to_string()) {
                    builder = builder.insert(&key_str, v.clone());
                }
            }

            node.properties = builder.build();
        } else {
            // Record patch for existing node
            // If there's already a patch, we need to merge it.
            if let Some(existing_patch) = self.scenario.modified_nodes.get_mut(&id) {
                let mut builder = PropertyMapBuilder::new();
                // Rebuild from existing patch
                for (k, v) in existing_patch.iter() {
                    if let Some(key_str) = GLOBAL_INTERNER.resolve_with(*k, |s| s.to_string()) {
                        builder = builder.insert(&key_str, v.clone());
                    }
                }
                // Apply new updates
                for (k, v) in properties.iter() {
                    if let Some(key_str) = GLOBAL_INTERNER.resolve_with(*k, |s| s.to_string()) {
                        builder = builder.insert(&key_str, v.clone());
                    }
                }
                *existing_patch = builder.build();
            } else {
                self.scenario.modified_nodes.insert(id, properties);
            }
        }
        Ok(())
    }

    // ==================== Read Methods ====================

    /// Get a node from the virtual graph.
    pub fn get_node(&self, id: NodeId) -> Result<Node> {
        // 1. Check if removed
        if self.scenario.removed_nodes.contains(&id) {
            return Err(crate::core::error::Error::Storage(
                StorageError::NodeNotFound(id),
            ));
        }

        // 2. Check if added
        if let Some(node) = self.scenario.added_nodes.get(&id) {
            return Ok(node.clone());
        }

        // 3. Fetch from DB
        let mut node = if let Some((vt, tt)) = self.base_time {
            self.db.get_node_at_time(id, vt, tt)?
        } else {
            self.db.get_node(id)?
        };

        // 4. Apply modifications
        if let Some(patch) = self.scenario.modified_nodes.get(&id) {
            // Merge properties
            let mut builder = PropertyMapBuilder::new();

            // Base properties
            for (k, v) in node.properties.iter() {
                if let Some(key_str) = GLOBAL_INTERNER.resolve_with(*k, |s| s.to_string()) {
                    builder = builder.insert(&key_str, v.clone());
                }
            }

            // Patch properties
            for (k, v) in patch.iter() {
                if let Some(key_str) = GLOBAL_INTERNER.resolve_with(*k, |s| s.to_string()) {
                    builder = builder.insert(&key_str, v.clone());
                }
            }

            node.properties = builder.build();
        }

        Ok(node)
    }

    /// Get an edge from the virtual graph.
    pub fn get_edge(&self, id: EdgeId) -> Result<Edge> {
        // 1. Check if removed
        if self.scenario.removed_edges.contains(&id) {
            return Err(crate::core::error::Error::Storage(
                StorageError::EdgeNotFound(id),
            ));
        }

        // 2. Check if added
        if let Some(edge) = self.scenario.added_edges.get(&id) {
            return Ok(edge.clone());
        }

        // 3. Fetch from DB
        let edge = if let Some((vt, tt)) = self.base_time {
            self.db.get_edge_at_time(id, vt, tt)?
        } else {
            self.db.get_edge(id)?
        };

        // Check if endpoints are removed (implicitly removes edge)
        if self.scenario.removed_nodes.contains(&edge.source)
            || self.scenario.removed_nodes.contains(&edge.target)
        {
            return Err(crate::core::error::Error::Storage(
                StorageError::EdgeNotFound(id),
            ));
        }

        Ok(edge)
    }

    /// Get outgoing edges from a node in the virtual graph.
    pub fn get_outgoing_edges(&self, id: NodeId) -> Vec<EdgeId> {
        // 1. Check if node removed
        if self.scenario.removed_nodes.contains(&id) {
            return Vec::new();
        }

        let mut edges = Vec::new();

        // 2. Get edges from DB (if node is not purely virtual)
        if !self.scenario.added_nodes.contains_key(&id) {
            // It's a DB node
            let db_edges = if let Some((vt, tt)) = self.base_time {
                self.db.get_outgoing_edges_at_time(id, vt, tt)
            } else {
                self.db.current.get_outgoing_edges(id)
            };

            for edge_id in db_edges {
                // Also check if target is removed.
                if self.scenario.removed_edges.contains(&edge_id) {
                    continue;
                }

                // Resolve target to check if it's removed
                let target_opt = if let Some((vt, tt)) = self.base_time {
                    self.db
                        .get_edge_at_time(edge_id, vt, tt)
                        .map(|e| e.target)
                        .ok()
                } else {
                    self.db.current.get_edge_target(edge_id).ok()
                };

                if let Some(target) = target_opt
                    && !self.scenario.removed_nodes.contains(&target)
                {
                    edges.push(edge_id);
                }
            }
        }

        // 3. Add added edges
        if let Some(added) = self.scenario.added_outgoing.get(&id) {
            for &edge_id in added {
                // Check if target is removed (if target was existing node)
                // For added edges, we have them in memory
                if let Some(edge) = self.scenario.added_edges.get(&edge_id)
                    && !self.scenario.removed_nodes.contains(&edge.target)
                {
                    edges.push(edge_id);
                }
            }
        }

        edges
    }

    // ==================== Analysis Methods ====================

    /// Find a path between two nodes using Breadth-First Search on the virtual graph.
    pub fn find_path_bfs(&self, start: NodeId, end: NodeId) -> Option<Vec<EdgeId>> {
        // Check if start or end are removed
        if self.scenario.removed_nodes.contains(&start)
            || self.scenario.removed_nodes.contains(&end)
        {
            return None;
        }

        if start == end {
            return Some(Vec::new());
        }

        let mut queue = VecDeque::new();
        queue.push_back((start, Vec::new()));

        let mut visited = HashSet::new();
        visited.insert(start);

        // Safety break to prevent infinite loops in malformed graphs or extremely large traversals
        let max_depth = 1000;

        while let Some((current, path)) = queue.pop_front() {
            if path.len() > max_depth {
                continue;
            }

            if current == end {
                return Some(path);
            }

            for edge_id in self.get_outgoing_edges(current) {
                // Resolve target
                let target_opt = if let Some(edge) = self.scenario.added_edges.get(&edge_id) {
                    Some(edge.target)
                } else {
                    // DB edge
                    if let Some((vt, tt)) = self.base_time {
                        self.db
                            .get_edge_at_time(edge_id, vt, tt)
                            .map(|e| e.target)
                            .ok()
                    } else {
                        self.db.current.get_edge_target(edge_id).ok()
                    }
                };

                if let Some(target) = target_opt
                    && !visited.contains(&target)
                {
                    visited.insert(target);
                    let mut new_path = path.clone();
                    new_path.push(edge_id);
                    queue.push_back((target, new_path));
                }
            }
        }

        None
    }

    /// Find nodes with similar vector embeddings, respecting the scenario.
    ///
    /// This performs a hybrid search:
    /// 1. Searches the database (filtering out removed/modified nodes).
    /// 2. Scans added/modified nodes in the scenario.
    /// 3. Merges and sorts the results.
    pub fn find_similar(
        &self,
        property: &str,
        vector: &[f32],
        k: usize,
    ) -> Result<Vec<(NodeId, f32)>> {
        // 1. Identify virtual candidates (Added nodes + Modified nodes with vector update)
        let mut candidates = Vec::new();

        // Scan added nodes
        for (id, node) in &self.scenario.added_nodes {
            if let Some(val) = node.properties.get(property)
                && let Some(vec) = val.as_vector()
            {
                let score = crate::core::vector::cosine_similarity(vector, vec)?;
                candidates.push((*id, score));
            }
        }

        // Scan modified nodes (if they have the vector property, they override DB)
        for (id, patch) in &self.scenario.modified_nodes {
            if self.scenario.removed_nodes.contains(id) {
                continue;
            }

            if let Some(val) = patch.get(property)
                && let Some(vec) = val.as_vector()
            {
                let score = crate::core::vector::cosine_similarity(vector, vec)?;
                candidates.push((*id, score));
            }
        }

        // 2. Search DB with predicate
        // Build set of IDs to exclude from DB search
        let mut exclude_ids = self.scenario.removed_nodes.clone();
        for (id, patch) in &self.scenario.modified_nodes {
            if patch.contains_key(property) {
                exclude_ids.insert(*id);
            }
        }

        let db_results = if self.db.has_vector_index(property) {
            if let Some((vt, _)) = self.base_time {
                // Temporal vector search does not support predicates, so we over-fetch and filter
                let fetch_k = k.saturating_add(exclude_ids.len());
                let results = self
                    .db
                    .find_similar_as_of_in(property, vector, fetch_k, vt)?;

                results
                    .into_iter()
                    .filter(|(id, _)| !exclude_ids.contains(id))
                    .collect()
            } else {
                // Current vector search supports predicates
                self.db
                    .find_similar_with_predicate(property, vector, k, |id| {
                        !exclude_ids.contains(id)
                    })?
            }
        } else {
            Vec::new() // Or error? Let's be robust and just return virtual results if no index.
        };

        // 3. Merge
        candidates.extend(db_results);

        // 4. Sort and Top-K
        // Sort descending by score
        candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        candidates.truncate(k);

        Ok(candidates)
    }
}

#[cfg(test)]
mod tests;
