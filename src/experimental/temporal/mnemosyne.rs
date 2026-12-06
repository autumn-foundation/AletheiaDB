//! Mnemosyne: Semantic Memory Consolidation.
//!
//! "What matters is what changed."
//!
//! Mnemosyne scans the history of a node and consolidates it into "Key Frames"
//! based on significant semantic shifts (vector distance) or structural changes.
//! This is useful for creating compressed histories for LLM context windows.
//!
//! # Concepts
//! - **Key Frame**: A version of the node where a significant change occurred.
//! - **Semantic Drift**: Accumulation of small vector changes that eventually become significant.
//! - **Consolidation**: Filtering out intermediate states that are just "noise".
//!
//! # Example
//! ```rust,no_run
//! use aletheiadb::AletheiaDB;
//! use aletheiadb::experimental::mnemosyne::{Mnemosyne, MemoryFrame};
//! use aletheiadb::core::id::NodeId;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let db = AletheiaDB::new()?;
//! # let node_id = db.create_node("N", Default::default())?;
//! let mnemosyne = Mnemosyne::new(&db);
//!
//! // Consolidate memory with a semantic threshold of 0.5
//! let frames = mnemosyne.consolidate_memory(node_id, "embedding", 0.5)?;
//!
//! for frame in frames {
//!     println!("[{}] {}", frame.timestamp, frame.reason);
//! }
//! # Ok(())
//! # }
//! ```

use crate::AletheiaDB;
use crate::core::error::Result;
use crate::core::id::{NodeId, VersionId};
use crate::core::property::PropertyMap;
use crate::core::vector::ops::euclidean_distance;

/// A consolidated memory snapshot.
#[derive(Debug, Clone)]
pub struct MemoryFrame {
    /// Timestamp of this frame (transaction time).
    pub timestamp: i64,
    /// The version ID corresponding to this frame.
    pub version_id: VersionId,
    /// The reason this frame was kept (e.g., "Initial", "Vector Shift: 0.8").
    pub reason: String,
    /// The properties at this point in time.
    pub properties: PropertyMap,
}

/// The Memory Consolidator engine.
pub struct Mnemosyne<'a> {
    db: &'a AletheiaDB,
}

impl<'a> Mnemosyne<'a> {
    /// Create a new Mnemosyne instance.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Consolidate the history of a node into key frames.
    ///
    /// This method iterates through the node's history and keeps only versions that:
    /// 1. Are the initial version.
    /// 2. Have a vector distance > `threshold` from the last *kept* frame.
    /// 3. Have non-vector property changes (added/removed/modified).
    ///
    /// # Arguments
    /// * `node_id` - The node to analyze.
    /// * `vector_prop` - The property name for the vector embedding.
    /// * `threshold` - The semantic distance threshold (Euclidean).
    pub fn consolidate_memory(
        &self,
        node_id: NodeId,
        vector_prop: &str,
        threshold: f32,
    ) -> Result<Vec<MemoryFrame>> {
        let history = self.db.get_node_history(node_id)?;
        let mut frames = Vec::new();

        // State for tracking "last kept" context
        let mut last_kept_vector: Option<Vec<f32>> = None;
        let mut last_kept_props: Option<PropertyMap> = None;

        for (i, version) in history.versions.iter().enumerate() {
            let current_props = &version.properties;
            let current_vector = current_props
                .get(vector_prop)
                .and_then(|v| v.as_vector())
                .map(|v| v.to_vec());

            let timestamp = version.temporal.transaction_time().start().wallclock();

            // 1. Always keep the first version
            if i == 0 {
                frames.push(MemoryFrame {
                    timestamp,
                    version_id: version.version_id,
                    reason: "Initial State".to_string(),
                    properties: current_props.clone(),
                });
                last_kept_vector = current_vector;
                last_kept_props = Some(current_props.clone());
                continue;
            }

            // 2. Check for Semantic Drift (Vector Change)
            let mut semantic_change = false;
            let mut distance = 0.0;

            if let (Some(last_vec), Some(curr_vec)) = (&last_kept_vector, &current_vector) {
                // Calculate distance from LAST KEPT frame, not just previous version.
                // This captures slow drift.
                match euclidean_distance(last_vec, curr_vec) {
                    Ok(d) => {
                        distance = d;
                        if distance > threshold {
                            semantic_change = true;
                        }
                    }
                    Err(_) => {
                        // Dimension mismatch or other vector error.
                        // Treat as a significant structural change.
                        semantic_change = true;
                        distance = f32::INFINITY;
                    }
                }
            } else if last_kept_vector.is_some() != current_vector.is_some() {
                // Vector added or removed
                semantic_change = true;
                distance = f32::INFINITY; // Symbolic infinite distance
            }

            // 3. Check for Structural/Property Changes (ignoring the vector prop itself if it changed slightly)
            // We want to capture if OTHER properties changed.
            let mut property_change = false;
            if let Some(last_props) = &last_kept_props {
                // Simple check: are keys different? or values different?
                // We can use VersionDiff logic manually or just check equality.
                // Ideally we'd use VersionDiff but we are comparing arbitrary PropertyMaps (Last Kept vs Current),
                // and VersionDiff takes VersionIds which might imply direct ancestry in storage logic.
                // Let's just iterate keys.

                // Check for added/removed/modified keys excluding vector_prop (unless it was added/removed)
                for (k, v) in current_props.iter() {
                    // resolve key string to check if it matches vector_prop
                    // Optimization: check interned ID if we had it, but vector_prop is &str.
                    // We'll rely on property map iteration.
                    // A safer way is to assume any change in PropertyMap that isn't JUST a small vector shift is significant.
                    // But wait, if the vector changed (small shift), the PropertyMap *has* changed.
                    // So `last_props != current_props` will be true.
                    // We need to exclude the vector property from this check if we want to ignore small shifts.

                    // Implementation:
                    // 1. Check if non-vector properties changed.
                    // 2. If vector property changed, is it significant? (Handled by Step 2).

                    // Actually, we can just say:
                    // If semantic_change is true -> Keep.
                    // Else, if ANY other property changed -> Keep.

                    // How to check "any other property"?
                    // Compare maps excluding `vector_prop`.
                    // This requires resolving `vector_prop` to interned ID or resolving all keys.
                    // Let's resolve keys for now, it's safer.
                    if let Some(key_str) =
                        crate::core::GLOBAL_INTERNER.resolve_with(*k, |s| s.to_string())
                    {
                        if key_str == vector_prop {
                            continue;
                        }

                        // Check if value changed
                        match last_props.get(key_str.as_str()) {
                            Some(last_val) => {
                                if !last_val.semantically_equal(v) {
                                    property_change = true;
                                    break;
                                }
                            }
                            None => {
                                property_change = true; // Added
                                break;
                            }
                        }
                    }
                }

                if !property_change {
                    // Check for removed keys
                    for (k, _) in last_props.iter() {
                        if let Some(key_str) =
                            crate::core::GLOBAL_INTERNER.resolve_with(*k, |s| s.to_string())
                        {
                            if key_str == vector_prop {
                                continue;
                            }
                            if !current_props.contains_key(&key_str) {
                                property_change = true; // Removed
                                break;
                            }
                        }
                    }
                }
            } else {
                property_change = true; // Should be covered by Initial State, but for safety.
            }

            // Decide to keep
            let reason = if semantic_change && property_change {
                format!("Vector Shift ({:.4}) + Property Change", distance)
            } else if semantic_change {
                format!("Vector Shift ({:.4})", distance)
            } else if property_change {
                "Property Change".to_string()
            } else {
                String::new()
            };

            if !reason.is_empty() {
                frames.push(MemoryFrame {
                    timestamp,
                    version_id: version.version_id,
                    reason,
                    properties: current_props.clone(),
                });
                last_kept_vector = current_vector;
                last_kept_props = Some(current_props.clone());
            }
        }

        Ok(frames)
    }
}

#[cfg(test)]
mod tests;
