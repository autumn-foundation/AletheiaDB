#![allow(clippy::collapsible_if)]

//! Aura: Semantic Essence over Time 🌟
//!
//! "Who are you, really?"
//!
//! The Aura Engine calculates the "Aura" of a node—an exponentially time-weighted
//! average of its semantic vector over its entire history. While a node's *current*
//! vector represents what it is thinking or doing *right now*, its Aura represents
//! its long-term identity or essence.
//!
//! # Concepts
//! - **Aura Vector**: The historical, time-weighted average vector. Recent states
//!   have more weight, but deep history still exerts a gravitational pull.
//! - **Divergence**: The distance between a node's Aura and its current vector.
//!   A high divergence means the node is acting "out of character".
//!
//! # Use Cases
//! - **Identity Hijack Detection**: An LLM agent suddenly starts outputting vectors
//!   that are highly divergent from its established Aura.
//! - **Core Concept Extraction**: Distilling a concept down to its most stable,
//!   enduring semantic meaning, filtering out recent noise.
//!
//! # Example
//! ```rust
//! // Requires features = ["nova"]
//! use aletheiadb::{AletheiaDB, PropertyMapBuilder};
//! use aletheiadb::experimental::aura::AuraEngine;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let db = AletheiaDB::new()?;
//! let subject_node = db.create_node(
//!     "Subject",
//!     PropertyMapBuilder::new()
//!         .insert_vector("embedding", &[1.0, 0.0])
//!         .build(),
//! )?;
//!
//! let engine = AuraEngine::new(&db);
//! // Calculate the Aura using a half-life of 7 days
//! let half_life_us = 7 * 24 * 3600 * 1_000_000;
//! let result = engine.calculate_aura(subject_node, "embedding", half_life_us)?;
//!
//! if let Some(aura) = result.aura_vector {
//!     println!("Aura Divergence: {}", result.divergence_score);
//! }
//! # Ok(())
//! # }
//! ```

use crate::AletheiaDB;
use crate::core::error::Result;
use crate::core::id::NodeId;
use crate::core::temporal::time;
use crate::core::vector::ops;

/// The result of an Aura calculation.
#[derive(Debug, Clone)]
pub struct AuraResult {
    /// The calculated Aura vector. None if the node has no history for the property.
    pub aura_vector: Option<Vec<f32>>,
    /// The current vector of the node. None if it doesn't currently exist.
    pub current_vector: Option<Vec<f32>>,
    /// The cosine distance (1.0 - similarity) between the Aura and the current vector.
    /// Range [0.0, 2.0]. 0.0 means perfectly aligned.
    pub divergence_score: f32,
}

/// The Aura Engine.
pub struct AuraEngine<'a> {
    db: &'a AletheiaDB,
}

impl<'a> AuraEngine<'a> {
    /// Create a new Aura Engine.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Calculate the Aura vector and its divergence from the current state.
    ///
    /// # Arguments
    /// * `node_id` - The node to analyze.
    /// * `property_name` - The vector property to use for semantic analysis.
    /// * `half_life_us` - The half-life for the exponential decay in microseconds.
    ///   Older versions decay in weight. A larger half-life gives
    ///   more weight to distant history.
    pub fn calculate_aura(
        &self,
        node_id: NodeId,
        property_name: &str,
        half_life_us: i64,
    ) -> Result<AuraResult> {
        let history = self.db.get_node_history(node_id)?;

        if history.versions.is_empty() {
            return Ok(AuraResult {
                aura_vector: None,
                current_vector: None,
                divergence_score: 0.0,
            });
        }

        let now = time::now().wallclock();
        let mut weighted_sum: Option<Vec<f32>> = None;
        let mut total_weight = 0.0;
        let mut current_vector: Option<Vec<f32>> = None;

        // Iterate through history to calculate the weighted average
        for version in history.versions.iter() {
            if let Some(prop) = version.properties.get(property_name) {
                if let Some(vec) = prop.as_vector() {
                    let ts = version.temporal.valid_time().start().wallclock();

                    // We treat the "current" state as the latest one encountered
                    current_vector = Some(vec.to_vec());

                    // Calculate weight based on exponential decay
                    // age = now - ts. If ts > now (future?), weight is 1.0 (or higher, but clamped).
                    let age_us = (now - ts).max(0);

                    // Weight formula: W = 0.5 ^ (age / half_life)
                    let weight = if half_life_us > 0 {
                        0.5_f64.powf(age_us as f64 / half_life_us as f64) as f32
                    } else {
                        // If half_life is 0, only the most recent (age=0) matters conceptually,
                        // but let's just treat all as equal weight or fallback to 1.0 to avoid div by zero.
                        1.0_f32
                    };

                    total_weight += weight;

                    match &mut weighted_sum {
                        Some(sum) => {
                            // Ensure dimensions match before adding
                            if sum.len() == vec.len() {
                                for i in 0..sum.len() {
                                    sum[i] += vec[i] * weight;
                                }
                            }
                        }
                        None => {
                            let mut initial_sum = vec.to_vec();
                            for v in &mut initial_sum {
                                *v *= weight;
                            }
                            weighted_sum = Some(initial_sum);
                        }
                    }
                }
            }
        }

        let mut aura_vector = None;
        let mut divergence_score = 0.0;

        if let Some(mut sum) = weighted_sum {
            if total_weight > 0.0 {
                for v in &mut sum {
                    *v /= total_weight;
                }

                // Normalize the Aura vector for proper cosine comparison
                ops::normalize_in_place(&mut sum);

                if let Some(current) = &current_vector {
                    if sum.len() == current.len() {
                        let mut curr_normalized = current.clone();
                        ops::normalize_in_place(&mut curr_normalized);

                        let sim = ops::cosine_similarity(&sum, &curr_normalized)?;
                        // Divergence is distance: 1.0 - similarity
                        divergence_score = (1.0 - sim).max(0.0);
                    } else {
                        // Dimension mismatch implies a complete semantic shift
                        divergence_score = 1.0;
                    }
                }

                aura_vector = Some(sum);
            }
        }

        Ok(AuraResult {
            aura_vector,
            current_vector,
            divergence_score,
        })
    }
}

#[cfg(test)]
mod tests;
