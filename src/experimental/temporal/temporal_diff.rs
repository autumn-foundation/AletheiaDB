//! Temporal Diff Engine.
//!
//! Computes the structural and semantic difference between two points in time.

use crate::AletheiaDB;
use crate::core::error::Result;
use crate::core::id::{EdgeId, EntityId, NodeId, VersionId};
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMap;
use crate::core::temporal::Timestamp;
use std::collections::HashMap;

/// A report of changes between two timestamps.
#[derive(Debug, Clone)]
pub struct DiffReport {
    /// The first timestamp (baseline).
    pub t1: Timestamp,
    /// The second timestamp (comparison).
    pub t2: Timestamp,
    /// The list of changes detected.
    pub changes: Vec<EntityChange>,
}

impl Default for DiffReport {
    fn default() -> Self {
        // Use a safe default (e.g. epoch 0) since Timestamp doesn't impl Default
        let ts = Timestamp::from(0);
        Self {
            t1: ts,
            t2: ts,
            changes: Vec::new(),
        }
    }
}

/// A change to a single entity.
#[derive(Debug, Clone)]
pub enum EntityChange {
    /// A node changed.
    Node {
        /// The ID of the node.
        id: NodeId,
        /// The type of change.
        change: ChangeType,
    },
    /// An edge changed.
    Edge {
        /// The ID of the edge.
        id: EdgeId,
        /// The type of change.
        change: ChangeType,
    },
}

/// The type of change.
#[derive(Debug, Clone)]
pub enum ChangeType {
    /// Entity exists at T2 but not at T1.
    Added,
    /// Entity exists at T1 but not at T2.
    Removed,
    /// Entity exists at both but properties differ.
    Modified {
        /// The difference in properties.
        diff: PropertyDiff,
    },
}

/// Difference in properties.
#[derive(Debug, Clone, Default)]
pub struct PropertyDiff {
    /// Keys added in the new version.
    pub added: Vec<String>,
    /// Keys removed in the new version.
    pub removed: Vec<String>,
    /// Keys changed. Maps key -> (old_value, new_value).
    pub changed: HashMap<String, (String, String)>,
}

/// The Temporal Diff Engine.
pub struct TemporalDiff<'a> {
    db: &'a AletheiaDB,
}

impl<'a> TemporalDiff<'a> {
    /// Create a new TemporalDiff engine.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Compute the difference between the graph state at `t1` and `t2`.
    ///
    /// This compares the set of valid entities and their properties.
    /// It uses `valid_time` = T and `transaction_time` = T for both points,
    /// effectively comparing "What we knew at T1 about T1" vs "What we knew at T2 about T2".
    /// This is the standard "Snapshot Diff".
    ///
    /// # Arguments
    /// * `t1`: The first timestamp (baseline).
    /// * `t2`: The second timestamp (comparison).
    /// * `limit`: Optional maximum number of entities to process. If None, processes all entities.
    ///   **Warning**: Without a limit, this operation is O(N) and may consume significant memory.
    pub fn compute_diff(
        &self,
        t1: Timestamp,
        t2: Timestamp,
        limit: Option<usize>,
    ) -> Result<DiffReport> {
        let iterator = self.db.temporal_indexes.entity_ids();
        let mut changes = Vec::new();

        // Apply limit if provided, otherwise iterate all
        let entity_iter: Box<dyn Iterator<Item = EntityId>> = if let Some(limit) = limit {
            Box::new(iterator.take(limit))
        } else {
            Box::new(iterator)
        };

        for entity_id in entity_iter {
            // Find version visible at t1
            let v1 = self.find_version(entity_id, t1);
            // Find version visible at t2
            let v2 = self.find_version(entity_id, t2);

            let change = match (v1, v2) {
                (None, None) => continue, // Not visible at either time
                (None, Some(_)) => Some(ChangeType::Added),
                (Some(_), None) => Some(ChangeType::Removed),
                (Some(ver1), Some(ver2)) => {
                    if ver1 == ver2 {
                        // Same version ID means no change in properties
                        None
                    } else {
                        // Different versions, check properties
                        let props1 = self.get_properties(entity_id, ver1)?;
                        let props2 = self.get_properties(entity_id, ver2)?;

                        let diff = self.diff_properties(&props1, &props2);
                        if diff.is_empty() {
                            None
                        } else {
                            Some(ChangeType::Modified { diff })
                        }
                    }
                }
            };

            if let Some(change_type) = change {
                match entity_id {
                    EntityId::Node(id) => changes.push(EntityChange::Node {
                        id,
                        change: change_type,
                    }),
                    EntityId::Edge(id) => changes.push(EntityChange::Edge {
                        id,
                        change: change_type,
                    }),
                }
            }
        }

        Ok(DiffReport { t1, t2, changes })
    }

    fn find_version(&self, entity_id: EntityId, time: Timestamp) -> Option<VersionId> {
        match entity_id {
            EntityId::Node(id) => {
                let versions = self
                    .db
                    .temporal_indexes
                    .find_node_version_at_point(id, time, time);
                versions.first().copied()
            }
            EntityId::Edge(id) => {
                let versions = self
                    .db
                    .temporal_indexes
                    .find_edge_version_at_point(id, time, time);
                versions.first().copied()
            }
        }
    }

    fn get_properties(&self, entity_id: EntityId, version_id: VersionId) -> Result<PropertyMap> {
        let historical = self.db.historical.read();
        match entity_id {
            EntityId::Node(_) => {
                // Reconstruct properties (handles deltas).
                // This will return an error if the version is not found.
                historical.reconstruct_node_properties(version_id)
            }
            EntityId::Edge(_) => {
                // Reconstruct properties (handles deltas).
                // This will return an error if the version is not found.
                historical.reconstruct_edge_properties(version_id)
            }
        }
    }

    fn diff_properties(&self, p1: &PropertyMap, p2: &PropertyMap) -> PropertyDiff {
        let mut added = Vec::new();
        let mut removed = Vec::new();
        let mut changed = HashMap::new();

        // Check for removed or changed
        for (key, val1) in p1.iter() {
            match p2.get_by_interned_key(key) {
                None => {
                    if let Some(s) = GLOBAL_INTERNER.resolve_with(*key, |s| s.to_string()) {
                        removed.push(s);
                    }
                }
                Some(val2) => {
                    // Simple comparison using PartialEq
                    if val1 != val2
                        && let Some(s) = GLOBAL_INTERNER.resolve_with(*key, |s| s.to_string())
                    {
                        changed.insert(s, (format!("{:?}", val1), format!("{:?}", val2)));
                    }
                }
            }
        }

        // Check for added
        for (key, _) in p2.iter() {
            if !p1.contains_interned_key(key)
                && let Some(s) = GLOBAL_INTERNER.resolve_with(*key, |s| s.to_string())
            {
                added.push(s);
            }
        }

        PropertyDiff {
            added,
            removed,
            changed,
        }
    }
}

impl PropertyDiff {
    /// Check if the difference is empty (no changes).
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

#[cfg(test)]
mod tests;
