//! Build the snapshots of a new temporal vector index from history (Issue #3888).
//!
//! The caller reads the vector changes of one property from historical
//! storage. [`TemporalVectorIndex::backfill`] replays them in commit order and
//! records one snapshot at each commit that changed a vector. Only the newest
//! `max_snapshots` change points get a snapshot. A snapshot is a change
//! record, so the backfill builds no HNSW.

use std::collections::HashSet;
use std::hash::BuildHasherDefault;
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;

use super::TemporalVectorIndex;
use crate::core::error::{Result, VectorError};
use crate::core::hasher::IdentityHasher;
use crate::core::id::NodeId;
use crate::core::temporal::Timestamp;
use crate::index::vector::VectorIndex;

/// One change to the vector of one node, read from history.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct VectorChange {
    /// Commit (transaction) time of the change.
    pub(crate) at: Timestamp,
    /// The node that changed.
    pub(crate) node: NodeId,
    /// The vector after the change. `None` means the node has no vector.
    pub(crate) vector: Option<Arc<[f32]>>,
}

/// The result of a backfill.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BackfillReport {
    /// Number of changes replayed.
    pub(crate) changes: usize,
    /// Number of snapshots created.
    pub(crate) snapshots: usize,
    /// Number of vectors skipped (wrong dimension, NaN, or infinity).
    pub(crate) skipped: usize,
}

impl TemporalVectorIndex {
    /// Build the snapshots of this index from `changes`, then set the live
    /// state to `live`.
    ///
    /// - `changes` can be in any order. Changes with the same `at` are one
    ///   commit and give one snapshot at `at`. The snapshot holds the state
    ///   after that commit.
    /// - Only the newest `max_snapshots` commits get a snapshot. Older changes
    ///   are applied without one.
    /// - `live` is the current state (from current storage). It replaces the
    ///   replayed state as the live state. Differences go into the next
    ///   snapshot.
    /// - A vector with the wrong dimension, or with NaN or infinity, is
    ///   skipped: the live index can never hold it.
    ///
    /// # Errors
    ///
    /// Returns an error if the index is not new (it has vectors or snapshots),
    /// or if a snapshot build fails.
    pub(crate) fn backfill(
        &self,
        mut changes: Vec<VectorChange>,
        live: impl IntoIterator<Item = (NodeId, Arc<[f32]>)>,
    ) -> Result<BackfillReport> {
        self.ensure_new()?;
        let dimensions = self.dimensions();
        let usable = |v: &[f32]| v.len() == dimensions && all_finite(v);

        let mut report = BackfillReport::default();
        let bad = |change: &mut VectorChange| {
            let bad = change.vector.as_deref().is_some_and(|v| !usable(v));
            if bad {
                change.vector = None;
            }
            usize::from(bad)
        };
        // The scan reads each vector, so it is bound by memory bandwidth.
        #[cfg(not(target_arch = "wasm32"))]
        let skipped: usize = changes.par_iter_mut().map(bad).sum();
        #[cfg(target_arch = "wasm32")]
        let skipped: usize = changes.iter_mut().map(bad).sum();
        report.skipped += skipped;
        changes.sort_by_key(|c| c.at);
        report.changes = changes.len();

        let commits: Vec<&[VectorChange]> = changes.chunk_by(|a, b| a.at == b.at).collect();
        let first_snapshot = commits.len().saturating_sub(self.config.max_snapshots);

        for (i, commit) in commits.into_iter().enumerate() {
            {
                let mut state = self.current_state.write();
                for change in commit {
                    let old = match &change.vector {
                        Some(v) => state.vectors.insert(change.node, Arc::clone(v)),
                        None => state.vectors.remove(&change.node),
                    };
                    if old != change.vector {
                        state.metadata.record_change(change.node);
                    }
                }
            }
            if i >= first_snapshot {
                // The open writes no spill file. See `spill_backlog`.
                self.create_snapshot(commit[0].at, 0)?;
                report.snapshots += 1;
            }
        }

        self.set_live_state(live, &usable, &mut report)?;
        Ok(report)
    }

    /// Fail if this index has vectors or snapshots. A shared live index can
    /// hold vectors: its owner fills it.
    fn ensure_new(&self) -> Result<()> {
        let has_snapshots = self.timeline.read().len() > 0;
        let has_vectors = !self.current_state.read().vectors.is_empty()
            || (self.owns_current && !self.current.is_empty());
        if has_snapshots || has_vectors {
            return Err(VectorError::IndexError(
                "Backfill needs a new temporal vector index".to_string(),
            )
            .into());
        }
        Ok(())
    }

    /// Replace the replayed state with `live`. Fill the live HNSW if this
    /// index owns it.
    ///
    /// A live vector with the bytes of the replayed vector needs no check:
    /// the replay checked it.
    fn set_live_state(
        &self,
        live: impl IntoIterator<Item = (NodeId, Arc<[f32]>)>,
        usable: &(impl Fn(&[f32]) -> bool + Sync),
        report: &mut BackfillReport,
    ) -> Result<()> {
        // Per live vector: (node, vector, same as replayed, usable).
        let live: Vec<(NodeId, Arc<[f32]>)> = live.into_iter().collect();
        let checked: Vec<(NodeId, Arc<[f32]>, bool, bool)> = {
            let state = self.current_state.read();
            let check = |(node, vector): (NodeId, Arc<[f32]>)| {
                let same = state
                    .vectors
                    .get(&node)
                    .is_some_and(|v| same_bytes(v, &vector));
                let ok = same || usable(&vector);
                (node, vector, same, ok)
            };
            #[cfg(not(target_arch = "wasm32"))]
            let checked = live.into_par_iter().map(check).collect();
            #[cfg(target_arch = "wasm32")]
            let checked = live.into_iter().map(check).collect();
            checked
        };
        let mut target: Vec<(NodeId, Arc<[f32]>, bool)> = Vec::with_capacity(checked.len());
        for (node, vector, same, ok) in checked {
            if ok {
                target.push((node, vector, same));
            } else {
                report.skipped += 1;
            }
        }

        if self.owns_current {
            for (node, vector, _) in &target {
                self.current.add(*node, vector)?;
            }
        }

        let ids: HashSet<NodeId, BuildHasherDefault<IdentityHasher>> =
            target.iter().map(|(node, _, _)| *node).collect();
        let mut state = self.current_state.write();
        let removed: Vec<NodeId> = state
            .vectors
            .keys()
            .filter(|id| !ids.contains(id))
            .copied()
            .collect();
        for node in removed {
            state.vectors.remove(&node);
            state.metadata.record_change(node);
        }
        for (node, vector, same) in target {
            if !same {
                state.vectors.insert(node, vector);
                state.metadata.record_change(node);
            }
        }
        Ok(())
    }
}

/// True if no value of `v` is NaN or infinite. A value is not finite if its
/// bits without the sign are at least the infinity bits. A `max` over the
/// bits vectorizes.
pub(crate) fn all_finite(v: &[f32]) -> bool {
    const INFINITY_BITS: u32 = 0x7f80_0000;
    v.iter()
        .map(|x| x.to_bits() & 0x7fff_ffff)
        .max()
        .is_none_or(|m| m < INFINITY_BITS)
}

/// True if `a` and `b` have the same bits (a fast memory compare).
fn same_bytes(a: &Arc<[f32]>, b: &Arc<[f32]>) -> bool {
    Arc::ptr_eq(a, b) || bytemuck::cast_slice::<f32, u8>(a) == bytemuck::cast_slice::<f32, u8>(b)
}

#[cfg(test)]
mod tests;
