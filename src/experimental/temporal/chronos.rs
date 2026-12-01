//! Chronos: Temporal Graph Analysis & Pathfinding.
//!
//! This module implements tools for analyzing the graph's evolution over time
//! and navigating it at specific historical snapshots.
//!
//! # Features
//! - **Snapshot Pathfinding**: Find paths as they existed at a specific point in time
//!   using BFS on a consistent graph snapshot.
//! - **Volatility Analysis**: Measure how frequently a node changes (updates/sec).
//! - **Path Stability**: Calculate the percentage of time a path remains fully valid
//!   over a given window by intersecting the validity intervals of all edges.
//!
//! # Algorithm: Path Stability
//!
//! To calculate path stability over a window `W`:
//! 1. For each edge `e` in the path:
//!    - Retrieve its history.
//!    - Compute the set of valid time intervals `I_e` where the edge existed within `W`.
//! 2. Compute the intersection of all interval sets: `I_path = ⋂ I_e`.
//!    - This results in a set of disjoint intervals where *every* edge in the path was valid.
//! 3. Sum the duration of intervals in `I_path` and divide by the duration of `W`.
//!
//! # Example: The Time-Traveling Detective 🕵️
//!
//! > ⚠️ **REQUIRES FEATURE 'NOVA'**
//!
//! ```rust
//! # #[cfg(feature = "semantic-temporal")]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! use aletheiadb::{AletheiaDB, properties, ReadOps, WriteOps, Error};
//! use aletheiadb::core::temporal::time;
//! use aletheiadb::experimental::chronos::Chronos;
//!
//! let db = AletheiaDB::new()?;
//!
//! // 1. Establish the scene
//! let (alice, bob, charlie) = db.write(|tx| {
//!     let a = tx.create_node("Person", properties! { "name" => "Alice" })?;
//!     let b = tx.create_node("Person", properties! { "name" => "Bob" })?;
//!     let c = tx.create_node("Person", properties! { "name" => "Charlie" })?;
//!
//!     // Path: Alice -> Bob -> Charlie
//!     tx.create_edge(a, b, "KNOWS", properties! {})?;
//!     tx.create_edge(b, c, "KNOWS", properties! {})?;
//!     Ok::<_, Error>((a, b, c))
//! })?;
//!
//! // Capture the moment "Then" (T1)
//! let t1 = time::now();
//!
//! // 2. Time passes... The bridge burns
//! std::thread::sleep(std::time::Duration::from_millis(10));
//! let t2 = time::now();
//!
//! db.write(|tx| {
//!     // Delete the link between Bob and Charlie
//!     let edges = tx.get_outgoing_edges(bob)?;
//!     for e in edges { tx.delete_edge(e)?; }
//!     Ok::<_, Error>(())
//! })?;
//!
//! // 3. Analyze history with Chronos
//! let chronos = Chronos::new(&db);
//!
//! // At T2 (present), the path is broken
//! let path_now = chronos.find_path_at_time(alice, charlie, time::now(), time::now())?;
//! assert!(path_now.is_none());
//!
//! // At T1 (past), the path existed!
//! let path_then = chronos.find_path_at_time(alice, charlie, t1, t1)?;
//! assert_eq!(path_then.unwrap(), vec![alice, bob, charlie]);
//!
//! println!("🕵️ Chronos confirmed: The connection existed in the past!");
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "semantic-temporal"))]
//! # fn main() {}
//! ```

// Panics are bugs in library code. Tests may unwrap.
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use crate::AletheiaDB;
use crate::core::error::Result;
use crate::core::id::{EdgeId, NodeId};
use crate::core::temporal::{TimeRange, Timestamp};
#[cfg(feature = "semantic-temporal")]
use std::collections::{HashSet, VecDeque};

#[cfg(feature = "semantic-temporal")]
/// The Time Lord of the Graph.
/// An experimental engine for advanced temporal analytics.
///
/// # The Spark
/// While AletheiaDB provides basic `valid_time` filtering, the `Chronos` module
/// explores complex temporal patterns, such as finding nodes that were connected
/// *only* during specific overlapping windows.
pub struct Chronos<'a> {
    db: &'a AletheiaDB,
}

#[cfg(not(feature = "semantic-temporal"))]
/// The Time Lord of the Graph.
#[deprecated(
    note = "Chronos requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
)]
/// An experimental engine for advanced temporal analytics.
///
/// # The Spark
/// While AletheiaDB provides basic `valid_time` filtering, the `Chronos` module
/// explores complex temporal patterns, such as finding nodes that were connected
/// *only* during specific overlapping windows.
pub struct Chronos<'a> {
    _marker: std::marker::PhantomData<&'a AletheiaDB>,
}

#[cfg(feature = "semantic-temporal")]
impl<'a> Chronos<'a> {
    /// Create a new Chronos instance.
    pub fn new(db: &'a AletheiaDB) -> Self {
        Self { db }
    }

    /// Find a path from `start` to `end` that existed at `valid_time`.
    ///
    /// This performs a Breadth-First Search (BFS) on the graph snapshot at the given time.
    ///
    /// # Arguments
    /// * `start` - The starting node.
    /// * `end` - The destination node.
    /// * `valid_time` - The valid time coordinate (when the path existed in reality).
    /// * `tx_time` - The transaction time coordinate (what we knew at that time).
    pub fn find_path_at_time(
        &self,
        start: NodeId,
        end: NodeId,
        valid_time: Timestamp,
        tx_time: Timestamp,
    ) -> Result<Option<Vec<NodeId>>> {
        if start == end {
            return Ok(Some(vec![start]));
        }

        let mut queue = VecDeque::new();
        queue.push_back(vec![start]);

        let mut visited = HashSet::new();
        visited.insert(start);

        while let Some(path) = queue.pop_front() {
            let Some(&current) = path.last() else {
                continue;
            };

            if current == end {
                return Ok(Some(path));
            }

            // Get edges valid at this specific time
            let edge_ids = self
                .db
                .get_outgoing_edges_at_time(current, valid_time, tx_time);

            for edge_id in edge_ids {
                // We need to resolve the target node of this edge.
                // Since `get_outgoing_edges_at_time` returns EdgeIds, we need to fetch the edge
                // to see its target.
                // Optimization: In a real implementation, we might want `get_neighbors_at_time`.
                if let Ok(edge) = self.db.get_edge_at_time(edge_id, valid_time, tx_time) {
                    let neighbor = edge.target;
                    if !visited.contains(&neighbor) {
                        visited.insert(neighbor);
                        let mut new_path = path.clone();
                        new_path.push(neighbor);
                        queue.push_back(new_path);
                    }
                }
            }
        }

        Ok(None)
    }

    /// Calculate the volatility of a node over a time window.
    ///
    /// Volatility is defined as the number of versions valid within the window,
    /// divided by the window duration in seconds.
    ///
    /// # Returns
    /// * `f32` - Updates per second.
    pub fn node_volatility(&self, node_id: NodeId, window: TimeRange) -> Result<f32> {
        let history = self.db.get_node_history(node_id)?;

        let mut count = 0;
        for version in &history.versions {
            // Check if the version's valid time overlaps with the window
            // Note: VersionInfo.temporal is a BiTemporalInterval.
            // We care about valid time.
            let valid_interval = version.temporal.valid_time();

            // Overlap check: version_start < window_end && version_end > window_start
            if valid_interval.start() < window.end() && valid_interval.end() > window.start() {
                count += 1;
            }
        }

        let duration_micros = window.end().wallclock() - window.start().wallclock();
        if duration_micros == 0 {
            return Ok(0.0);
        }

        let duration_secs = duration_micros as f32 / 1_000_000.0;
        Ok(count as f32 / duration_secs)
    }

    /// Calculate the stability of a path over a time window.
    ///
    /// Stability is the fraction of the time window where *all* edges in the path
    /// were simultaneously valid.
    ///
    /// # Returns
    /// * `f32` - A value between 0.0 (never valid) and 1.0 (always valid).
    pub fn path_stability(&self, path: &[EdgeId], window: TimeRange) -> Result<f32> {
        if path.is_empty() {
            return Ok(1.0);
        }

        // We want to find the intersection of validity intervals for all edges,
        // clipped to the window.
        // Since an edge can have multiple valid intervals (multiple versions),
        // this is actually "find the union of valid intervals for edge E, then intersect across edges".
        //
        // However, `get_edge_history` returns a linear history.
        // Let's simplify: an edge is valid at T if ANY version covers T.
        // We need to calculate the total duration where ALL edges cover T.

        // Approach:
        // 1. For each edge, compute a set of disjoint intervals within `window` where it is valid.
        // 2. Intersect these interval sets across all edges.
        // 3. Sum duration of resulting intervals / window duration.

        let mut common_intervals = vec![window];

        for &edge_id in path {
            let history = self.db.get_edge_history(edge_id)?;
            let mut edge_intervals = Vec::new();

            for version in &history.versions {
                let valid = version.temporal.valid_time();
                // Clip to window
                let start = valid.start().max(window.start());
                let end = valid.end().min(window.end());

                if start < end {
                    edge_intervals.push(TimeRange::new(start, end)?);
                }
            }

            // Merge overlapping/adjacent intervals for this edge (though versions shouldn't overlap usually)
            // But let's be safe.
            edge_intervals = Self::merge_intervals(edge_intervals)?;

            // Intersect current common_intervals with edge_intervals
            common_intervals = Self::intersect_interval_sets(&common_intervals, &edge_intervals)?;

            if common_intervals.is_empty() {
                return Ok(0.0);
            }
        }

        let total_valid_duration: i64 = common_intervals
            .iter()
            .map(|r| r.end().wallclock() - r.start().wallclock())
            .sum();

        let window_duration = window.end().wallclock() - window.start().wallclock();
        if window_duration == 0 {
            return Ok(0.0);
        }

        Ok(total_valid_duration as f32 / window_duration as f32)
    }

    // Helper: Merge overlapping/adjacent intervals.
    // `TimeRange::new` cannot fail here: next.end > current.end >= current.start.
    fn merge_intervals(mut intervals: Vec<TimeRange>) -> Result<Vec<TimeRange>> {
        intervals.sort_by_key(|r| r.start());
        let mut iter = intervals.into_iter();
        let Some(mut current) = iter.next() else {
            return Ok(Vec::new());
        };

        let mut merged = Vec::new();
        for next in iter {
            if next.start() <= current.end() {
                // Overlap or adjacent: extend current.
                current = TimeRange::new(current.start(), current.end().max(next.end()))?;
            } else {
                merged.push(current);
                current = next;
            }
        }
        merged.push(current);
        Ok(merged)
    }

    // Helper: Intersect two sets of disjoint sorted intervals
    fn intersect_interval_sets(set_a: &[TimeRange], set_b: &[TimeRange]) -> Result<Vec<TimeRange>> {
        let mut result = Vec::new();
        let mut i = 0;
        let mut j = 0;

        while i < set_a.len() && j < set_b.len() {
            let a = set_a[i];
            let b = set_b[j];

            let start = a.start().max(b.start());
            let end = a.end().min(b.end());

            if start < end {
                result.push(TimeRange::new(start, end)?);
            }

            if a.end() < b.end() {
                i += 1;
            } else {
                j += 1;
            }
        }
        Ok(result)
    }
}

#[cfg(not(feature = "semantic-temporal"))]
#[allow(deprecated)]
impl<'a> Chronos<'a> {
    /// Create a new Chronos instance.
    ///
    /// # Panics
    ///
    /// This method panics if the `nova` feature is not enabled.
    #[allow(unused_variables)]
    #[track_caller]
    pub fn new(db: &'a AletheiaDB) -> Self {
        panic!(
            "Chronos requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
        );
    }

    /// Find a path from `start` to `end` that existed at `valid_time`.
    ///
    /// # Panics
    ///
    /// This method panics if the `nova` feature is not enabled.
    #[allow(unused_variables)]
    #[track_caller]
    pub fn find_path_at_time(
        &self,
        start: NodeId,
        end: NodeId,
        valid_time: Timestamp,
        tx_time: Timestamp,
    ) -> Result<Option<Vec<NodeId>>> {
        panic!(
            "Chronos requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
        );
    }

    /// Calculate the volatility of a node over a time window.
    ///
    /// # Panics
    ///
    /// This method panics if the `nova` feature is not enabled.
    #[allow(unused_variables)]
    #[track_caller]
    pub fn node_volatility(&self, node_id: NodeId, window: TimeRange) -> Result<f32> {
        panic!(
            "Chronos requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
        );
    }

    /// Calculate the stability of a path over a time window.
    ///
    /// # Panics
    ///
    /// This method panics if the `nova` feature is not enabled.
    #[allow(unused_variables)]
    #[track_caller]
    pub fn path_stability(&self, path: &[EdgeId], window: TimeRange) -> Result<f32> {
        panic!(
            "Chronos requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
        );
    }
}

#[cfg(all(test, feature = "semantic-temporal"))]
mod tests {
    use super::*;
    use crate::api::transaction::WriteOps;
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::time;

    fn range(a: i64, b: i64) -> TimeRange {
        TimeRange::new(time::from_secs(a), time::from_secs(b)).unwrap()
    }

    #[test]
    fn test_merge_intervals_empty() {
        assert!(Chronos::merge_intervals(Vec::new()).unwrap().is_empty());
    }

    #[test]
    fn test_merge_intervals_overlap_adjacent_and_disjoint() {
        let merged = Chronos::merge_intervals(vec![
            range(50, 60),
            range(0, 10),
            range(10, 20), // adjacent
            range(5, 15),  // overlap
            range(55, 58), // contained
        ])
        .unwrap();
        assert_eq!(merged, vec![range(0, 20), range(50, 60)]);
    }

    #[test]
    fn test_path_stability_before_during_after_creation() {
        let db = AletheiaDB::new().unwrap();
        let props = PropertyMapBuilder::new().build();
        let pause = || std::thread::sleep(std::time::Duration::from_millis(10));

        let t_a = time::now();
        pause();
        let t_b = time::now();
        pause();
        let a = db.create_node("Node", props.clone()).unwrap();
        let b = db.create_node("Node", props.clone()).unwrap();
        let c = db.create_node("Node", props.clone()).unwrap();
        let e1 = db.create_edge(a, b, "NEXT", props.clone()).unwrap();
        let e2 = db.create_edge(b, c, "NEXT", props.clone()).unwrap();
        pause();
        let t_c = time::now();
        pause();
        let t_d = time::now();

        let chronos = Chronos::new(&db);
        let before = TimeRange::new(t_a, t_b).unwrap();
        let during = TimeRange::new(t_b, t_c).unwrap();
        let after = TimeRange::new(t_c, t_d).unwrap();

        // Empty path is trivially stable.
        assert_eq!(chronos.path_stability(&[], after).unwrap(), 1.0);
        // Edges did not exist yet.
        assert_eq!(chronos.path_stability(&[e1, e2], before).unwrap(), 0.0);
        // Edges existed for the whole window.
        assert_eq!(chronos.path_stability(&[e1], after).unwrap(), 1.0);
        assert_eq!(chronos.path_stability(&[e1, e2], after).unwrap(), 1.0);
        // Edges appeared inside the window.
        let partial = chronos.path_stability(&[e1, e2], during).unwrap();
        assert!(partial > 0.0 && partial < 1.0, "got {partial}");
    }

    #[test]
    fn test_snapshot_pathfinding() {
        let db = AletheiaDB::new().unwrap();

        let _t0 = time::now();
        // Wait a bit to ensure t1 > t0
        std::thread::sleep(std::time::Duration::from_millis(10));
        let _t1 = time::now();

        let props = PropertyMapBuilder::new().build();

        // A -> B -> C created at T1
        // Create A, B, C
        let a = db.create_node("Node", props.clone()).unwrap();
        let b = db.create_node("Node", props.clone()).unwrap();
        let c = db.create_node("Node", props.clone()).unwrap();

        // Edges
        let e1 = db.create_edge(a, b, "NEXT", props.clone()).unwrap();
        let _e2 = db.create_edge(b, c, "NEXT", props.clone()).unwrap(); // Keep e2 alive

        std::thread::sleep(std::time::Duration::from_millis(10));
        let t2 = time::now();

        // Delete A->B at T2
        db.write(|tx| tx.delete_edge(e1)).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(10));
        let t3 = time::now();

        let chronos = Chronos::new(&db);

        // Path should exist at T2 (between creation and deletion?)
        // Create edge happened "at" some time between t1 and t2 (when create_edge returned).
        // Let's use the exact returned time if we could, but here we bracket it.
        // Actually, create_edge uses `time::now()` internally for tx_time.
        // We need to query *after* creation but *before* deletion.

        // Path at T3 (after deletion): Should NOT exist
        let path_t3 = chronos.find_path_at_time(a, c, t3, t3).unwrap();
        assert!(path_t3.is_none(), "Path should be broken at T3");

        // Path at T2 (before deletion): Should exist.
        // We need a time between creation and deletion.
        // Since we slept, `t2` is *before* the deletion transaction started?
        // Wait, `t2` was captured *before* `db.write(...)`. So T2 is safe.
        // `create_edge` was called before T2.

        let path_t2 = chronos.find_path_at_time(a, c, t2, t2).unwrap();
        assert!(path_t2.is_some(), "Path should exist at T2");
        assert_eq!(path_t2.unwrap(), vec![a, b, c]);
    }

    #[test]
    fn test_node_volatility() {
        let db = AletheiaDB::new().unwrap();
        let props = PropertyMapBuilder::new().insert("val", 0).build();
        let node = db.create_node("Node", props.clone()).unwrap();

        let t_start = time::now();

        // Update 5 times
        for i in 1..=5 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            db.write(|tx| tx.update_node(node, PropertyMapBuilder::new().insert("val", i).build()))
                .unwrap();
        }

        let t_end = time::now();

        let chronos = Chronos::new(&db);
        let window = TimeRange::new(t_start, t_end).unwrap();

        let vol = chronos.node_volatility(node, window).unwrap();

        // Duration ~50ms = 0.05s.
        // Updates: 1 (creation) + 5 (updates) = 6 versions.
        // Volatility = 6 / 0.05 = 120.

        assert!(vol > 0.0);
        // Loose check because time is non-deterministic
        assert!(vol > 10.0, "Volatility should be high (got {})", vol);
    }
}

#[cfg(all(test, not(feature = "semantic-temporal")))]
#[allow(deprecated)]
mod stub_tests {
    use super::*;

    #[test]
    #[should_panic(
        expected = "Chronos requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
    )]
    fn test_stub_panic_on_new() {
        let db = AletheiaDB::new().unwrap();
        let _ = Chronos::new(&db);
    }

    #[test]
    #[should_panic(
        expected = "Chronos requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
    )]
    fn test_stub_panic_on_find_path_at_time() {
        let chronos = Chronos {
            _marker: std::marker::PhantomData,
        };
        let _ = chronos.find_path_at_time(
            NodeId::new(0).unwrap(),
            NodeId::new(1).unwrap(),
            crate::core::temporal::time::now(),
            crate::core::temporal::time::now(),
        );
    }

    #[test]
    #[should_panic(
        expected = "Chronos requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
    )]
    fn test_stub_panic_on_node_volatility() {
        let chronos = Chronos {
            _marker: std::marker::PhantomData,
        };
        let _ = chronos.node_volatility(
            NodeId::new(0).unwrap(),
            TimeRange::new(
                crate::core::temporal::time::now(),
                crate::core::temporal::time::now(),
            )
            .unwrap(),
        );
    }

    #[test]
    #[should_panic(
        expected = "Chronos requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
    )]
    fn test_stub_panic_on_path_stability() {
        let chronos = Chronos {
            _marker: std::marker::PhantomData,
        };
        let _ = chronos.path_stability(
            &[],
            TimeRange::new(
                crate::core::temporal::time::now(),
                crate::core::temporal::time::now(),
            )
            .unwrap(),
        );
    }
}
