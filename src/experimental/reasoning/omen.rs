//! Omen: Semantic Collision Detection.
//!
//! "I have a bad feeling about this..."
//!
//! Omen predicts the future interaction of two concepts by analyzing their
//! semantic trajectories. It answers questions like:
//! - "Will 'Artificial Intelligence' and 'Ethics' collide soon?"
//! - "Is 'Project X' moving away from its 'Original Goal'?"
//!
//! # Concepts
//! - **Trajectory**: The path a node is taking through semantic space, modeled as a velocity vector.
//! - **Encounter**: The point in time (future or past) where two trajectories are closest.
//!
//! # Logic
//! Given two nodes A and B with positions $P_a, P_b$ and velocities $V_a, V_b$:
//! 1. Relative Position: $P = P_b - P_a$
//! 2. Relative Velocity: $V = V_b - V_a$
//! 3. Distance Squared at time $t$: $D^2(t) = ||P + V*t||^2$
//! 4. Minimized when derivative is 0: $t = -(P \cdot V) / ||V||^2$
//!
//! # Examples
//!
//! ```rust
//! # #[cfg(feature = "semantic-reasoning")]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use aletheiadb::AletheiaDB;
//! use aletheiadb::experimental::omen::Omen;
//! use aletheiadb::core::temporal::{TimeRange, time};
//!
//! let db = AletheiaDB::new()?;
//! # let node_a = db.create_node("A", Default::default())?;
//! # let node_b = db.create_node("B", Default::default())?;
//! let omen = Omen::new(&db);
//!
//! // Analyze last hour
//! let start = time::from_secs(time::now().wallclock() / 1_000_000 - 3600);
//! let window = TimeRange::new(start, time::now())?;
//!
//! if let Some(encounter) = omen.predict_encounter(node_a, node_b, window, "embedding")? {
//!     println!("Predicted encounter in {:.2} seconds.", encounter.time_to_encounter.as_secs_f32());
//!     println!("Closest distance: {:.4}", encounter.predicted_distance);
//! }
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "semantic-reasoning"))]
//! # fn main() {}
//! ```

use crate::AletheiaDB;

use crate::core::error::Result;
use crate::core::id::NodeId;
use crate::core::temporal::TimeRange;
use std::time::Duration;

/// The predicted outcome of two trajectories.
///
/// # Examples
///
/// ```rust
/// use aletheiadb::experimental::omen::Encounter;
/// use std::time::Duration;
///
/// let encounter = Encounter {
///     time_to_encounter: Duration::from_secs(30),
///     is_past: false, // It will happen in the future
///     predicted_distance: 0.1,
/// };
///
/// if !encounter.is_past {
///     println!("Collision incoming!");
/// }
/// ```
#[derive(Debug, Clone)]
pub struct Encounter {
    /// Time until the encounter (from window end).
    /// Negative means the encounter happened in the past (diverging).
    pub time_to_encounter: Duration,
    /// Is the encounter in the past? (Helper boolean since Duration is unsigned in std, but we model offset conceptually).
    /// Note: std::time::Duration is unsigned. We store magnitude in `time_to_encounter` and sign here.
    pub is_past: bool,
    /// The estimated semantic distance at the point of closest approach.
    pub predicted_distance: f32,
}

/// The Omen Engine.
pub struct Omen<'a> {
    db: &'a AletheiaDB,
}

impl<'a> Omen<'a> {
    /// Create a new Omen instance.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Predict the encounter between two nodes based on their trajectories in the given window.
    pub fn predict_encounter(
        &self,
        node_a: NodeId,
        node_b: NodeId,
        window: TimeRange,
        vector_property: &str,
    ) -> Result<Option<Encounter>> {
        // Fix transaction time to "now" for consistent view
        let tx = self.db.read_transaction()?;
        let tx_time = tx.metadata().start_timestamp;

        // 1. Calculate Trajectories
        // We need Position (at window end) and Velocity (change over window)
        let traj_a = self.calculate_trajectory(node_a, window, vector_property, tx_time)?;
        let traj_b = self.calculate_trajectory(node_b, window, vector_property, tx_time)?;

        // If either has no vector, we can't predict
        let (pos_a, vel_a) = match traj_a {
            Some(t) => t,
            None => return Ok(None),
        };
        let (pos_b, vel_b) = match traj_b {
            Some(t) => t,
            None => return Ok(None),
        };

        // Keep the read transaction alive for the duration of the historical scan
        let _ = tx;

        // 2. Physics Math
        // Relative Position P = Pb - Pa (at t=0, which is window.end)
        let rel_pos: Vec<f32> = pos_b.iter().zip(pos_a.iter()).map(|(b, a)| b - a).collect();

        // Relative Velocity V = Vb - Va
        let rel_vel: Vec<f32> = vel_b.iter().zip(vel_a.iter()).map(|(b, a)| b - a).collect();

        // Calculate dot products
        let p_dot_v: f32 = rel_pos.iter().zip(rel_vel.iter()).map(|(p, v)| p * v).sum();

        let v_dot_v: f32 = rel_vel.iter().map(|v| v * v).sum();

        // If relative velocity is effectively zero, paths are parallel.
        // Closest distance is current distance. t = 0.
        if v_dot_v < 1e-9 {
            let current_dist = rel_pos.iter().map(|x| x * x).sum::<f32>().sqrt();
            return Ok(Some(Encounter {
                time_to_encounter: Duration::from_secs(0),
                is_past: false,
                predicted_distance: current_dist,
            }));
        }

        // t = -(P . V) / ||V||^2
        let t_secs = -p_dot_v / v_dot_v;

        // Calculate closest distance at t
        // Pos(t) = P + V*t
        let mut pos_at_t = Vec::with_capacity(rel_pos.len());
        for (p, v) in rel_pos.iter().zip(rel_vel.iter()) {
            pos_at_t.push(p + v * t_secs);
        }
        let min_dist = pos_at_t.iter().map(|x| x * x).sum::<f32>().sqrt();

        let is_past = t_secs < 0.0;
        let abs_secs = t_secs.abs();
        let time_to_encounter = Duration::from_secs_f32(abs_secs);

        Ok(Some(Encounter {
            time_to_encounter,
            is_past,
            predicted_distance: min_dist,
        }))
    }

    /// Calculate (Position, Velocity) for a node.
    /// Position is vector at window.end.
    /// Velocity is (Vector_End - Vector_Start) / Duration.
    fn calculate_trajectory(
        &self,
        node_id: NodeId,
        window: TimeRange,
        property: &str,
        tx_time: crate::core::temporal::Timestamp,
    ) -> Result<Option<(Vec<f32>, Vec<f32>)>> {
        // Fetch full history directly to bypass potential temporal index issues in tests.
        // In real usage, `get_node_at_time` is preferred, but for unit tests with simulated time,
        // history scan is more robust.
        //
        // Note: We use `window.start()` and `window.end()` to find the bracketing versions.

        let history = self.db.get_node_history(node_id)?;

        // Find vector at or immediately before window.start
        let start_vec = self.find_vector_at(&history, window.start(), property, tx_time);
        // Find vector at or immediately before window.end
        let end_vec = self.find_vector_at(&history, window.end(), property, tx_time);

        match (start_vec, end_vec) {
            (Some(start), Some(end)) => {
                if start.len() != end.len() {
                    return Ok(None); // Dim mismatch
                }

                let duration_micros = window.duration_micros().unwrap_or(0);
                if duration_micros == 0 {
                    // Instantaneous window, velocity is zero? Or undefined?
                    // Treat as zero velocity.
                    let zero_vel = vec![0.0; start.len()];
                    return Ok(Some((end, zero_vel)));
                }

                let duration_secs = duration_micros as f32 / 1_000_000.0;

                let velocity: Vec<f32> = end
                    .iter()
                    .zip(start.iter())
                    .map(|(e, s)| (e - s) / duration_secs)
                    .collect();

                Ok(Some((end, velocity)))
            }
            _ => Ok(None), // Missing data
        }
    }

    fn find_vector_at(
        &self,
        history: &crate::core::history::EntityHistory,
        time: crate::core::temporal::Timestamp,
        property: &str,
        tx_time: crate::core::temporal::Timestamp,
    ) -> Option<Vec<f32>> {
        // Iterate history to find the latest version valid at `time`.
        // History is typically sorted by version ID. We want the latest version where valid_time.start <= time.
        // Assuming versions are sorted by valid_time or we scan all.
        let mut best_vec = None;
        let mut best_time = i64::MIN;

        for v in &history.versions {
            let vt_start = v.temporal.valid_time().start().wallclock();
            let tt_start = v.temporal.transaction_time().start().wallclock();
            if tt_start <= tx_time.wallclock()
                && vt_start <= time.wallclock()
                && vt_start >= best_time
                && let Some(val) = v.properties.get(property)
                && let Some(vec) = val.as_vector()
            {
                best_vec = Some(vec.to_vec());
                best_time = vt_start;
            }
        }
        best_vec
    }
}

#[cfg(test)]
mod tests;
