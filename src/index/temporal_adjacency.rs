//! Temporal Adjacency Index for fast temporal graph traversal.
//!
//! This module provides an index that maps (node_id, time) -> edge_ids, enabling
//! efficient queries for edges that existed at a specific point in time. This is
//! critical for `SemanticPathfinder::find_path_at_time()` to find paths through
//! deleted edges.
//!
//! # Architecture
//!
//! - **Outgoing Index**: Maps source nodes to their outgoing edges
//! - **Incoming Index**: Maps target nodes to their incoming edges
//! - **Temporal Ordering**: Entries sorted by valid_from for binary search
//! - **DoS Protection**: Configurable max entries per node
//!
//! # Performance
//!
//! - Insert: O(log N) - binary search + shift for sorted insertion
//! - Query: O(log N + M) - binary search, then scan the M entries with
//!   `valid_from <= valid_time` (`valid_to` is unsorted, so none can be skipped)
//! - Memory: ~64 bytes per entry

use std::collections::HashSet;

use dashmap::DashMap;

use crate::core::error::StorageError;
use crate::core::hasher::IdHashBuilder;
use crate::core::{EdgeId, InternedString, NodeId, TIMESTAMP_MAX, TimeRange, Timestamp};

/// Configuration for temporal adjacency index.
#[derive(Debug, Clone)]
pub struct TemporalAdjacencyConfig {
    /// Maximum entries per node (DoS protection).
    pub max_entries_per_node: usize,
}

impl Default for TemporalAdjacencyConfig {
    fn default() -> Self {
        Self {
            max_entries_per_node: 1_000_000, // 1M edges per node
        }
    }
}

/// A single temporal adjacency entry.
///
/// Tracks an edge's temporal validity for quick lookup.
/// This struct is exposed for persistence but not part of the public API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub struct TemporalAdjacencyEntry {
    /// Edge ID
    pub edge_id: EdgeId,
    /// Neighbor node (target for outgoing, source for incoming)
    pub neighbor: NodeId,
    /// Edge label
    pub label: InternedString,
    /// Valid time range start
    pub valid_from: Timestamp,
    /// Valid time range end
    pub valid_to: Timestamp,
    /// Transaction time range start
    pub tx_from: Timestamp,
    /// Transaction time range end
    pub tx_to: Timestamp,
}

/// Insert an entry at `pos`, with space for exactly one entry if it is the first.
///
/// `Vec::insert` makes space for four, and most nodes have few edges in at
/// least one direction.
fn insert_exact_first(
    entries: &mut Vec<TemporalAdjacencyEntry>,
    pos: usize,
    entry: TemporalAdjacencyEntry,
) {
    if entries.capacity() == 0 {
        entries.reserve_exact(1);
    }
    entries.insert(pos, entry);
}

impl TemporalAdjacencyEntry {
    /// Check if this entry is valid at the given time.
    #[inline]
    fn is_valid_at(&self, valid_time: Timestamp, tx_time: Timestamp) -> bool {
        valid_time >= self.valid_from
            && valid_time < self.valid_to
            && tx_time >= self.tx_from
            && tx_time < self.tx_to
    }
}

/// Temporal adjacency index for graph traversal at specific points in time.
pub struct TemporalAdjacencyIndex {
    /// Outgoing edges: source_node -> `[entries]`
    pub(crate) outgoing: DashMap<NodeId, Vec<TemporalAdjacencyEntry>>,
    /// Incoming edges: target_node -> `[entries]`
    pub(crate) incoming: DashMap<NodeId, Vec<TemporalAdjacencyEntry>>,
    /// Configuration
    config: TemporalAdjacencyConfig,
}

impl TemporalAdjacencyIndex {
    /// Create a new temporal adjacency index.
    pub fn new(config: TemporalAdjacencyConfig) -> Self {
        Self {
            outgoing: DashMap::new(),
            incoming: DashMap::new(),
            config,
        }
    }

    /// Close the valid time of an edge's most recent entry.
    ///
    /// This updates the valid_to timestamp of the most recent entry for the given edge.
    /// This is called when a new version of an edge is created, closing the previous version.
    pub fn close_edge_valid_time(
        &self,
        edge_id: EdgeId,
        source: NodeId,
        target: NodeId,
        valid_end: Timestamp,
    ) {
        // Update outgoing index
        if let Some(mut entries) = self.outgoing.get_mut(&source)
            // Find the most recent entry for this edge (should be last due to sorted insertion)
            && let Some(entry) = entries.iter_mut().rev().find(|e| e.edge_id == edge_id)
        {
            entry.valid_to = valid_end;
        }

        // Update incoming index
        if let Some(mut entries) = self.incoming.get_mut(&target)
            && let Some(entry) = entries.iter_mut().rev().find(|e| e.edge_id == edge_id)
        {
            entry.valid_to = valid_end;
        }
    }

    /// Close the transaction time of an edge's most recent entry.
    ///
    /// This updates the tx_to timestamp of the most recent entry for the given edge.
    /// This is called when an edge is deleted or superseded, closing its transaction time.
    pub fn close_edge_transaction_time(
        &self,
        edge_id: EdgeId,
        source: NodeId,
        target: NodeId,
        tx_end: Timestamp,
    ) {
        // Update outgoing index
        if let Some(mut entries) = self.outgoing.get_mut(&source)
            // Find the most recent entry for this edge (should be last due to sorted insertion)
            && let Some(entry) = entries.iter_mut().rev().find(|e| e.edge_id == edge_id)
        {
            entry.tx_to = tx_end;
        }

        // Update incoming index
        if let Some(mut entries) = self.incoming.get_mut(&target)
            && let Some(entry) = entries.iter_mut().rev().find(|e| e.edge_id == edge_id)
        {
            entry.tx_to = tx_end;
        }
    }

    /// Close the transaction time of the specific entry recorded for one edge
    /// *version*, identified by its `(valid_from, tx_from)` coordinates.
    ///
    /// Unlike [`close_edge_transaction_time`](Self::close_edge_transaction_time),
    /// which closes the edge's latest entry, this targets one version. An edge
    /// may hold several still-recorded valid-time slices at once (an update
    /// carries the superseded prefix forward), so closing "the latest" entry
    /// would close the wrong slice. Only a still-open entry matches; if none
    /// matches (e.g. the entry was never indexed), this falls back to closing
    /// the latest still-open entry for the edge, preserving the legacy behavior.
    pub fn close_edge_transaction_time_of(
        &self,
        edge_id: EdgeId,
        source: NodeId,
        target: NodeId,
        valid_from: Timestamp,
        tx_from: Timestamp,
        tx_end: Timestamp,
    ) {
        let close = |entries: &mut Vec<TemporalAdjacencyEntry>| {
            let exact = entries.iter().rposition(|e| {
                e.edge_id == edge_id
                    && e.valid_from == valid_from
                    && e.tx_from == tx_from
                    && e.tx_to == TIMESTAMP_MAX
            });
            let pos = exact.or_else(|| {
                entries
                    .iter()
                    .rposition(|e| e.edge_id == edge_id && e.tx_to == TIMESTAMP_MAX)
            });
            if let Some(pos) = pos {
                entries[pos].tx_to = tx_end;
            }
        };
        if let Some(mut entries) = self.outgoing.get_mut(&source) {
            close(&mut entries);
        }
        if let Some(mut entries) = self.incoming.get_mut(&target) {
            close(&mut entries);
        }
    }

    /// Release the space that no entry uses. Call this after a bulk build.
    pub(crate) fn shrink_to_fit(&self) {
        for direction in [&self.outgoing, &self.incoming] {
            for mut entries in direction.iter_mut() {
                entries.shrink_to_fit();
            }
        }
    }

    /// Every entry, each once, as `(source, entry)` (the outgoing side).
    pub(crate) fn entries_by_source(&self) -> Vec<(NodeId, TemporalAdjacencyEntry)> {
        self.outgoing
            .iter()
            .flat_map(|item| {
                let source = *item.key();
                item.value()
                    .iter()
                    .map(move |entry| (source, *entry))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Insert an edge into the index.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::CapacityExceeded` if max entries per node exceeded.
    ///
    /// **Atomicity**: Holds locks for both nodes throughout the operation to prevent
    /// TOCTOU race conditions. Acquires locks in consistent order (by node ID) to
    /// prevent deadlock when two threads insert edges in opposite directions.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_edge(
        &self,
        edge_id: EdgeId,
        source: NodeId,
        target: NodeId,
        label: InternedString,
        valid_from: Timestamp,
        valid_to: Timestamp,
        tx_from: Timestamp,
        tx_to: Timestamp,
    ) -> Result<(), StorageError> {
        // Handle self-loops separately to avoid borrow checker issues
        if source == target {
            // For self-loops, acquire BOTH outgoing and incoming locks atomically
            let mut outgoing_lock = self.outgoing.entry(source).or_default();
            let mut incoming_lock = self.incoming.entry(source).or_default();

            // Check capacity for BOTH indexes while holding both locks
            if outgoing_lock.len() >= self.config.max_entries_per_node {
                return Err(StorageError::CapacityExceeded {
                    resource: format!("temporal adjacency outgoing entries for node {source}"),
                    current: outgoing_lock.len(),
                    limit: self.config.max_entries_per_node,
                });
            }

            if incoming_lock.len() >= self.config.max_entries_per_node {
                return Err(StorageError::CapacityExceeded {
                    resource: format!("temporal adjacency incoming entries for node {source}"),
                    current: incoming_lock.len(),
                    limit: self.config.max_entries_per_node,
                });
            }

            // Insert into outgoing while holding lock
            let entry_out = TemporalAdjacencyEntry {
                edge_id,
                neighbor: target,
                label,
                valid_from,
                valid_to,
                tx_from,
                tx_to,
            };
            let pos = outgoing_lock
                .binary_search_by_key(&valid_from, |e| e.valid_from)
                .unwrap_or_else(|pos| pos);
            insert_exact_first(&mut outgoing_lock, pos, entry_out);

            // Insert into incoming while holding lock
            let entry_in = TemporalAdjacencyEntry {
                edge_id,
                neighbor: source,
                label,
                valid_from,
                valid_to,
                tx_from,
                tx_to,
            };
            let pos = incoming_lock
                .binary_search_by_key(&valid_from, |e| e.valid_from)
                .unwrap_or_else(|pos| pos);
            insert_exact_first(&mut incoming_lock, pos, entry_in);

            return Ok(());
        }

        // Normal case: source != target
        // Acquire locks in consistent order (by node ID) to prevent deadlock
        if source.as_u64() < target.as_u64() {
            // Acquire source (outgoing) first, then target (incoming)
            let mut outgoing_lock = self.outgoing.entry(source).or_default();
            let mut incoming_lock = self.incoming.entry(target).or_default();

            // Check capacity while holding both locks
            if outgoing_lock.len() >= self.config.max_entries_per_node {
                return Err(StorageError::CapacityExceeded {
                    resource: format!("temporal adjacency entries for node {source}"),
                    current: outgoing_lock.len(),
                    limit: self.config.max_entries_per_node,
                });
            }

            if incoming_lock.len() >= self.config.max_entries_per_node {
                return Err(StorageError::CapacityExceeded {
                    resource: format!("temporal adjacency entries for node {target}"),
                    current: incoming_lock.len(),
                    limit: self.config.max_entries_per_node,
                });
            }

            // Insert while holding both locks
            let entry_out = TemporalAdjacencyEntry {
                edge_id,
                neighbor: target,
                label,
                valid_from,
                valid_to,
                tx_from,
                tx_to,
            };
            let pos = outgoing_lock
                .binary_search_by_key(&valid_from, |e| e.valid_from)
                .unwrap_or_else(|pos| pos);
            insert_exact_first(&mut outgoing_lock, pos, entry_out);

            let entry_in = TemporalAdjacencyEntry {
                edge_id,
                neighbor: source,
                label,
                valid_from,
                valid_to,
                tx_from,
                tx_to,
            };
            let pos = incoming_lock
                .binary_search_by_key(&valid_from, |e| e.valid_from)
                .unwrap_or_else(|pos| pos);
            insert_exact_first(&mut incoming_lock, pos, entry_in);
        } else {
            // Acquire target (incoming) first, then source (outgoing) - reversed order
            let mut incoming_lock = self.incoming.entry(target).or_default();
            let mut outgoing_lock = self.outgoing.entry(source).or_default();

            // Check capacity while holding both locks
            if outgoing_lock.len() >= self.config.max_entries_per_node {
                return Err(StorageError::CapacityExceeded {
                    resource: format!("temporal adjacency entries for node {source}"),
                    current: outgoing_lock.len(),
                    limit: self.config.max_entries_per_node,
                });
            }

            if incoming_lock.len() >= self.config.max_entries_per_node {
                return Err(StorageError::CapacityExceeded {
                    resource: format!("temporal adjacency entries for node {target}"),
                    current: incoming_lock.len(),
                    limit: self.config.max_entries_per_node,
                });
            }

            // Insert while holding both locks
            let entry_out = TemporalAdjacencyEntry {
                edge_id,
                neighbor: target,
                label,
                valid_from,
                valid_to,
                tx_from,
                tx_to,
            };
            let pos = outgoing_lock
                .binary_search_by_key(&valid_from, |e| e.valid_from)
                .unwrap_or_else(|pos| pos);
            insert_exact_first(&mut outgoing_lock, pos, entry_out);

            let entry_in = TemporalAdjacencyEntry {
                edge_id,
                neighbor: source,
                label,
                valid_from,
                valid_to,
                tx_from,
                tx_to,
            };
            let pos = incoming_lock
                .binary_search_by_key(&valid_from, |e| e.valid_from)
                .unwrap_or_else(|pos| pos);
            insert_exact_first(&mut incoming_lock, pos, entry_in);
        }

        Ok(())
    }

    /// Get outgoing edges from a node at a specific time.
    ///
    /// Returns a deduplicated list of edges that were valid at the given time.
    /// If multiple versions of the same edge match, the edge is returned once.
    ///
    /// **Deduplication**: Necessary because multiple versions of an edge (with
    /// different valid_from times) can be valid at the same query point. For
    /// example, an edge created at t0, deleted at t1, and recreated at t2 will
    /// have multiple entries, but only one should be returned per query.
    ///
    /// **Performance**: O(log N + M) where N = total entries and M = entries
    /// with `valid_from <= valid_time`. See [`collect_valid_at`].
    ///
    /// **Future Optimization**: Consider using SmallVec or inline array for
    /// common case of <10 edges to avoid HashSet allocation overhead.
    pub fn get_outgoing_at_time(
        &self,
        node_id: NodeId,
        valid_time: Timestamp,
        tx_time: Timestamp,
    ) -> Vec<EdgeId> {
        self.outgoing
            .get(&node_id)
            .map(|entries| collect_valid_at(&entries, valid_time, tx_time, |_| true))
            .unwrap_or_default()
    }

    /// Get incoming edges to a node at a specific time.
    ///
    /// Returns a deduplicated list of edges that were valid at the given time.
    /// If multiple versions of the same edge match, the edge is returned once.
    ///
    /// **Performance**: O(log N + M) where N = total entries and M = entries
    /// with `valid_from <= valid_time`. See [`collect_valid_at`].
    pub fn get_incoming_at_time(
        &self,
        node_id: NodeId,
        valid_time: Timestamp,
        tx_time: Timestamp,
    ) -> Vec<EdgeId> {
        self.incoming
            .get(&node_id)
            .map(|entries| collect_valid_at(&entries, valid_time, tx_time, |_| true))
            .unwrap_or_default()
    }

    /// Get outgoing edges with a specific label from a node at a specific time.
    ///
    /// Returns a deduplicated list of edges that were valid at the given time.
    /// If multiple versions of the same edge match, the edge is returned once.
    ///
    /// **Performance**: O(log N + M) where N = total entries and M = entries
    /// with `valid_from <= valid_time`. See [`collect_valid_at`].
    pub fn get_outgoing_with_label_at_time(
        &self,
        node_id: NodeId,
        label: InternedString,
        valid_time: Timestamp,
        tx_time: Timestamp,
    ) -> Vec<EdgeId> {
        self.outgoing
            .get(&node_id)
            .map(|entries| collect_valid_at(&entries, valid_time, tx_time, |e| e.label == label))
            .unwrap_or_default()
    }

    /// Outgoing edges of `node_id` that were valid at some instant of
    /// `valid_range`, as recorded at `tx_time` (Issue #4149). `label`, when
    /// given, filters them. Each edge is returned once.
    pub(crate) fn get_outgoing_during(
        &self,
        node_id: NodeId,
        label: Option<InternedString>,
        valid_range: &TimeRange,
        tx_time: Timestamp,
    ) -> Vec<EdgeId> {
        self.outgoing
            .get(&node_id)
            .map(|entries| collect_valid_during(&entries, label, valid_range, tx_time))
            .unwrap_or_default()
    }

    /// The incoming twin of [`Self::get_outgoing_during`].
    pub(crate) fn get_incoming_during(
        &self,
        node_id: NodeId,
        label: Option<InternedString>,
        valid_range: &TimeRange,
        tx_time: Timestamp,
    ) -> Vec<EdgeId> {
        self.incoming
            .get(&node_id)
            .map(|entries| collect_valid_during(&entries, label, valid_range, tx_time))
            .unwrap_or_default()
    }

    /// Get incoming edges with a specific label to a node at a specific time.
    ///
    /// The incoming twin of [`Self::get_outgoing_with_label_at_time`]
    /// (Issue #3964). Each edge is returned once.
    pub fn get_incoming_with_label_at_time(
        &self,
        node_id: NodeId,
        label: InternedString,
        valid_time: Timestamp,
        tx_time: Timestamp,
    ) -> Vec<EdgeId> {
        self.incoming
            .get(&node_id)
            .map(|entries| collect_valid_at(&entries, valid_time, tx_time, |e| e.label == label))
            .unwrap_or_default()
    }
}

/// Edge ids of the entries visible at `(valid_time, tx_time)` that pass
/// `keep`, each edge once, latest entry first.
///
/// Entries are sorted by `valid_from` only, so a binary search bounds the
/// scan from above. Their `valid_to` is not sorted: an update writes a
/// carried-forward slice whose `valid_to` is the update time, and a
/// retraction closes `valid_to` too. Every entry with `valid_from <=
/// valid_time` is a candidate, so the scan must not stop at the first one
/// that ended before `valid_time`.
fn collect_valid_at(
    entries: &[TemporalAdjacencyEntry],
    valid_time: Timestamp,
    tx_time: Timestamp,
    keep: impl Fn(&TemporalAdjacencyEntry) -> bool,
) -> Vec<EdgeId> {
    let end = entries.partition_point(|e| e.valid_from <= valid_time);
    let mut seen: HashSet<EdgeId, IdHashBuilder> = HashSet::default();
    entries[..end]
        .iter()
        .rev()
        .filter(|e| e.is_valid_at(valid_time, tx_time) && keep(e))
        .filter_map(|e| seen.insert(e.edge_id).then_some(e.edge_id))
        .collect()
}

/// Edge ids of the entries recorded at `tx_time` whose valid time overlaps
/// `valid_range`, each edge once, in ascending id order.
///
/// As in [`collect_valid_at`], only `valid_from` bounds the scan.
fn collect_valid_during(
    entries: &[TemporalAdjacencyEntry],
    label: Option<InternedString>,
    valid_range: &TimeRange,
    tx_time: Timestamp,
) -> Vec<EdgeId> {
    let end = entries.partition_point(|e| e.valid_from < valid_range.end());
    let mut ids: Vec<EdgeId> = entries[..end]
        .iter()
        .filter(|e| {
            e.valid_from < e.valid_to
                && e.valid_to > valid_range.start()
                && tx_time >= e.tx_from
                && tx_time < e.tx_to
                && label.is_none_or(|label| e.label == label)
        })
        .map(|e| e.edge_id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

#[cfg(test)]
mod tests;
