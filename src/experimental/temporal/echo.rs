//! Temporal Resonance Engine ("Echo").
//!
//! # The Spark
//! The "Echo" engine generates a `TemporalFingerprint` for a node based on its
//! mutation history (when it was updated) and compares these fingerprints
//! to find "resonant" nodes.
//!
//! # The Details
//! This module implements "Temporal Resonance", a way to find nodes that share
//! similar historical activity patterns.
//!
//! # The Hook
//! "Find me every sensor that failed with the same stuttering pattern as Sensor X."

use crate::AletheiaDB;
use crate::core::error::Result;
use crate::core::history::EntityHistory;
use crate::core::id::NodeId;
use crate::core::temporal::time;

/// A normalized representation of a node's temporal activity.
///
/// # The Details
/// Temporal fingerprints are used to compute the similarity of update histories between nodes.
///
/// # Examples
///
/// ```
/// # #[cfg(feature = "semantic-temporal")]
/// # fn main() {
/// use aletheiadb::experimental::echo::TemporalFingerprint;
///
/// let fp1 = TemporalFingerprint { bins: vec![1.0, 0.0], resolution_us: 1000 };
/// let fp2 = TemporalFingerprint { bins: vec![0.0, 1.0], resolution_us: 1000 };
/// let fp3 = TemporalFingerprint { bins: vec![1.0, 0.0], resolution_us: 1000 };
///
/// // fp1 and fp2 are orthogonal
/// assert!(fp1.similarity(&fp2) < 0.01);
///
/// // fp1 and fp3 are identical
/// assert!(fp1.similarity(&fp3) > 0.99);
/// # }
/// # #[cfg(not(feature = "semantic-temporal"))]
/// # fn main() {}
/// ```
#[derive(Debug, Clone)]
pub struct TemporalFingerprint {
    /// Normalized activity bins (sum of squares = 1.0 for cosine similarity).
    pub bins: Vec<f32>,
    /// The resolution of each bin in microseconds.
    pub resolution_us: i64,
}

impl TemporalFingerprint {
    /// Compute the Cosine Similarity between this fingerprint and another.
    /// Returns a score between 0.0 (orthogonal) and 1.0 (identical).
    ///
    /// # Panics
    /// Panics if fingerprints have different lengths.
    pub fn similarity(&self, other: &Self) -> f32 {
        if self.bins.len() != other.bins.len() {
            // In a real system we might handle this gracefully, but for Nova we expect
            // the Resonator to produce consistent fingerprints.
            panic!(
                "Fingerprint length mismatch: {} vs {}",
                self.bins.len(),
                other.bins.len()
            );
        }

        let dot_product: f32 = self
            .bins
            .iter()
            .zip(other.bins.iter())
            .map(|(a, b)| a * b)
            .sum();

        // Since bins are pre-normalized (unit vectors), cosine similarity is just the dot product.
        // We clamp to [0.0, 1.0] to handle floating point errors.
        dot_product.clamp(0.0, 1.0)
    }
}

/// Trait for generating temporal fingerprints from entity history.
pub trait Resonator {
    /// Generate a fingerprint from the given history.
    fn resonate(&self, history: &EntityHistory) -> TemporalFingerprint;
}

/// A resonator that measures activity density over a fixed time window.
///
/// # The Details
/// It looks at the "Last N" microseconds of history and bins updates into
/// a histogram.
///
/// # Examples
///
/// ```
/// # #[cfg(feature = "semantic-temporal")]
/// # fn main() {
/// use aletheiadb::experimental::echo::{ActivityDensityResonator, Resonator};
///
/// let resonator = ActivityDensityResonator {
///     window_size_us: 3600 * 1_000_000, // 1 hour
///     num_bins: 60,                     // 1 minute resolution
/// };
/// # }
/// # #[cfg(not(feature = "semantic-temporal"))]
/// # fn main() {}
/// ```
pub struct ActivityDensityResonator {
    /// Total time window to consider (in microseconds).
    pub window_size_us: i64,
    /// Number of bins to divide the window into.
    pub num_bins: usize,
}

impl Default for ActivityDensityResonator {
    fn default() -> Self {
        Self {
            window_size_us: 3600 * 1_000_000, // 1 hour
            num_bins: 60,                     // 1 minute resolution
        }
    }
}

impl Resonator for ActivityDensityResonator {
    fn resonate(&self, history: &EntityHistory) -> TemporalFingerprint {
        let mut bins = vec![0.0; self.num_bins];
        let bin_size_us = self.window_size_us / self.num_bins as i64;

        // We anchor the window to "now" (or the latest possible time).
        // Actually, to be deterministic for historical data, let's anchor to the *latest version*
        // in the history, OR use `time::now()`.
        // Using `time::now()` makes it sensitive to *when* you run the query (decaying echo).
        // Using `latest version` makes it relative to the entity's own timeline.
        //
        // "Echo" implies matching patterns in absolute time usually (e.g. "did everything crash at 2pm?").
        // So let's anchor to `time::now()`.
        let now = time::now().wallclock();
        let start_time = now - self.window_size_us;

        for version in &history.versions {
            let ts = version.temporal.valid_time().start().wallclock();

            if ts >= start_time && ts <= now {
                let offset = ts - start_time;
                let bin_idx = (offset / bin_size_us) as usize;
                if bin_idx < self.num_bins {
                    bins[bin_idx] += 1.0;
                }
            }
        }

        // Normalize (L2 Norm)
        let magnitude: f32 = bins.iter().map(|x| x * x).sum::<f32>().sqrt();
        if magnitude > 0.0 {
            for x in &mut bins {
                *x /= magnitude;
            }
        }

        TemporalFingerprint {
            bins,
            resolution_us: bin_size_us,
        }
    }
}

#[cfg(feature = "semantic-temporal")]
/// The Echo Chamber finds resonant nodes.
///
/// # The Details
/// Finds other nodes that have similar temporal update patterns (e.g., nodes that
/// are frequently updated at the same times).
///
/// # Examples
///
/// ```
/// # #[cfg(feature = "semantic-temporal")]
/// # fn main() {
/// use aletheiadb::AletheiaDB;
/// use aletheiadb::experimental::echo::EchoChamber;
/// use aletheiadb::core::id::NodeId;
///
/// let db = AletheiaDB::new().unwrap();
/// let chamber = EchoChamber::new(&db);
///
/// let target_node = NodeId::new(1).unwrap();
/// let candidates = vec![NodeId::new(2).unwrap(), NodeId::new(3).unwrap()];
///
/// // chamber.find_echoes(target_node, &candidates);
/// # }
/// # #[cfg(not(feature = "semantic-temporal"))]
/// # fn main() {}
/// ```
/// A simulator for testing semantic drift and reinforcement loops.
///
/// # Why?
/// In recommender systems, repeatedly suggesting content similar to a user's
/// previous interactions creates an echo chamber. This struct simulates that
/// process over time to measure the degradation of content diversity.
pub struct EchoChamber<'a> {
    db: &'a AletheiaDB,
    resonator: Box<dyn Resonator>,
}

#[cfg(not(feature = "semantic-temporal"))]
/// The Echo Chamber finds resonant nodes.
///
/// # The Details
/// Finds other nodes that have similar temporal update patterns (e.g., nodes that
/// are frequently updated at the same times).
///
/// # Examples
///
/// ```
/// # #[cfg(feature = "semantic-temporal")]
/// # fn main() {
/// use aletheiadb::AletheiaDB;
/// use aletheiadb::experimental::echo::EchoChamber;
/// use aletheiadb::core::id::NodeId;
///
/// let db = AletheiaDB::new().unwrap();
/// let chamber = EchoChamber::new(&db);
///
/// let target_node = NodeId::new(1).unwrap();
/// let candidates = vec![NodeId::new(2).unwrap(), NodeId::new(3).unwrap()];
///
/// // chamber.find_echoes(target_node, &candidates);
/// # }
/// # #[cfg(not(feature = "semantic-temporal"))]
/// # fn main() {}
/// ```
#[deprecated(
    note = "EchoChamber requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
)]
/// A simulator for testing semantic drift and reinforcement loops.
///
/// # Why?
/// In recommender systems, repeatedly suggesting content similar to a user's
/// previous interactions creates an echo chamber. This struct simulates that
/// process over time to measure the degradation of content diversity.
pub struct EchoChamber<'a> {
    _marker: std::marker::PhantomData<&'a AletheiaDB>,
}

#[cfg(feature = "semantic-temporal")]
impl<'a> EchoChamber<'a> {
    /// Create a new EchoChamber with default settings.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self {
            db,
            resonator: Box::new(ActivityDensityResonator::default()),
        }
    }

    /// Configure the EchoChamber with a custom resonator.
    pub fn with_resonator<R: Resonator + 'static>(mut self, resonator: R) -> Self {
        self.resonator = Box::new(resonator);
        self
    }

    /// Find nodes that resonate with the target node.
    pub fn find_echoes(&self, target: NodeId, candidates: &[NodeId]) -> Result<Vec<(NodeId, f32)>> {
        // 1. Get Target History & Fingerprint
        let target_history = self.db.get_node_history(target)?;
        let target_fp = self.resonator.resonate(&target_history);

        let mut results = Vec::with_capacity(candidates.len());

        // 2. Scan Candidates
        // Note: In a real implementation, we would want an index for this.
        // For Nova, a linear scan over provided candidates is acceptable.
        for &candidate_id in candidates {
            if candidate_id == target {
                continue;
            }

            // We accept that history might be missing for some candidates
            if let Ok(history) = self.db.get_node_history(candidate_id) {
                let fp = self.resonator.resonate(&history);
                let score = target_fp.similarity(&fp);
                if score > 0.0 {
                    results.push((candidate_id, score));
                }
            }
        }

        // 3. Sort by Score (Descending)
        // unwrap_or is safe because we clamped scores to 0.0-1.0 (no NaNs ideally, but safety first)
        results.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        Ok(results)
    }
}

#[cfg(not(feature = "semantic-temporal"))]
#[allow(deprecated)]
impl<'a> EchoChamber<'a> {
    /// Create a new EchoChamber with default settings.
    ///
    /// # Panics
    ///
    /// This method panics if the `nova` feature is not enabled.
    #[allow(unused_variables)]
    #[track_caller]
    pub fn new(db: &'a AletheiaDB) -> Self {
        panic!(
            "EchoChamber requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
        );
    }

    /// Configure the EchoChamber with a custom resonator.
    ///
    /// # Panics
    ///
    /// This method panics if the `nova` feature is not enabled.
    #[allow(unused_variables)]
    #[track_caller]
    pub fn with_resonator<R: Resonator + 'static>(self, resonator: R) -> Self {
        panic!(
            "EchoChamber requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
        );
    }

    /// Find nodes that resonate with the target node.
    ///
    /// # Panics
    ///
    /// This method panics if the `nova` feature is not enabled.
    #[allow(unused_variables)]
    #[track_caller]
    pub fn find_echoes(&self, target: NodeId, candidates: &[NodeId]) -> Result<Vec<(NodeId, f32)>> {
        panic!(
            "EchoChamber requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
        );
    }
}

#[cfg(all(test, feature = "semantic-temporal"))]
mod tests;

#[cfg(all(test, not(feature = "semantic-temporal")))]
#[allow(deprecated)]
mod stub_tests;
