//! Apply step of WAL replay (Issue #3885).
//!
//! [`Replayer`] holds the running state of one replay pass.
//! [`Replayer::apply`] sends each WAL operation to the method for its variant.
//!
//! Each method is idempotent per store (Issues #3419, #3428). Background
//! persistence can snapshot current and historical storage at different LSNs,
//! so each store gets an effect only if it does not hold that effect yet.
//! A store can also be ahead of the replay start: the manifest LSN is read
//! before the stores are saved. A history head recorded after an operation
//! means that the history holds the operation, so replay skips its history
//! side.
//!
//! Each create, delete, and retract method closes the old head's transaction
//! time before it adds a version. `apply_*_update` does this for an update.
//! Do not remove these closes (Issue #3407). The add helpers
//! close the head only when the new tx start is strictly later. Two operations
//! on one entity in one framed transaction share one commit timestamp, so the
//! helper skips the close and leaves the old head open. The live write path
//! always closes it.
//!
//! # Version ids
//!
//! A transaction takes its version ids before it commits, so the WAL does not
//! hold them in order. Every operation logs its id, and replay uses that id:
//! clients, lineage and the provenance chain refer to it (Issue #4143). An old
//! segment has no id for a create (below v17) or a close (below v9). Replay
//! then mints an id that no operation of the pass logs. A logged id can
//! still belong to another write: a replica can mint an id that a later
//! batch logs, and a database written before Issue #3967 can log one id two
//! times. History keeps one version per id (Issue #4072), so replay records
//! such an operation under a new id. It never drops the operation.
//!
//! # The cold tier
//!
//! A version that replay looks for can be in the cold tier. The cold tier can
//! also hold a version that the snapshot does not have, from a flush after the
//! snapshot. Replay makes that version again, with the same id, and the new hot
//! copy wins (`HistoricalStorage::linked_node_version`, ADR-0089).

use super::{
    bump_next_version_id, live_structural_edge_head, live_structural_node_head,
    mint_structural_version_id,
};
use crate::core::constraint::ConstraintRegistry;
use crate::core::error::{Result, StorageError};
use crate::core::graph::{Edge, Node};
use crate::core::id::{EdgeId, NodeId, TxId, VersionId};
use crate::core::interning::InternedString;
use crate::core::property::PropertyMap;
use crate::core::provenance::Provenance;
use crate::core::temporal::Timestamp;
use crate::core::version::VersionMetadata;
use crate::storage::current::CurrentStorage;
use crate::storage::historical::{HistoricalStorage, UpdatePlan};
use crate::storage::wal::WalOperation;
use std::collections::HashSet;
use std::sync::Arc;

/// Transaction id of every version that replay records.
const RECOVERY_TX_ID: u64 = 0;

/// The fields, besides the ids, that a create or an update logs for its new
/// version.
struct Logged {
    label: InternedString,
    properties: PropertyMap,
    valid_from: Timestamp,
    provenance: Option<Provenance>,
}

impl Logged {
    fn new(
        label: InternedString,
        properties: PropertyMap,
        valid_from: Timestamp,
        provenance: Option<Provenance>,
    ) -> Self {
        Self {
            label,
            properties,
            valid_from,
            provenance,
        }
    }
}

/// Label, source, target, and properties of an edge version.
type EdgePayload = (InternedString, NodeId, NodeId, PropertyMap);

/// Running state of one replay pass.
pub(super) struct Replayer<'a> {
    current: &'a CurrentStorage,
    historical: &'a mut HistoricalStorage,
    constraints: Option<&'a ConstraintRegistry>,
    /// The next version id that replay synthesizes.
    next_version_id: u64,
    /// Every version id that an operation of this pass logs.
    logged_ids: HashSet<VersionId>,
    /// The largest node id seen.
    max_node_id: Option<u64>,
    /// The largest edge id seen.
    max_edge_id: Option<u64>,
}

impl<'a> Replayer<'a> {
    /// Starts a replay pass. Ids synthesized by replay start at
    /// `next_version_id` and skip `logged_ids`.
    pub(super) fn new(
        current: &'a CurrentStorage,
        historical: &'a mut HistoricalStorage,
        next_version_id: u64,
        logged_ids: HashSet<VersionId>,
        constraints: Option<&'a ConstraintRegistry>,
    ) -> Self {
        Self {
            current,
            historical,
            constraints,
            next_version_id,
            logged_ids,
            max_node_id: None,
            max_edge_id: None,
        }
    }

    /// Ends the pass. Returns the largest node id, the largest edge id, and
    /// the next version id to synthesize.
    pub(super) fn finish(self) -> (Option<u64>, Option<u64>, u64) {
        (self.max_node_id, self.max_edge_id, self.next_version_id)
    }

    /// Applies one operation at its commit timestamp `ts`.
    pub(super) fn apply(&mut self, operation: WalOperation, ts: Timestamp) -> Result<()> {
        match operation {
            WalOperation::CreateNode {
                node_id,
                version_id,
                label,
                properties,
                valid_from,
                provenance,
            } => {
                let logged = Logged::new(label, properties, valid_from, provenance);
                self.create_node(node_id, version_id, logged, ts)
            }
            WalOperation::CreateEdge {
                edge_id,
                version_id,
                source,
                target,
                label,
                properties,
                valid_from,
                provenance,
            } => {
                let logged = Logged::new(label, properties, valid_from, provenance);
                self.create_edge(edge_id, version_id, source, target, logged, ts)
            }
            WalOperation::UpdateNode {
                node_id,
                version_id,
                label,
                properties,
                valid_from,
                provenance,
            } => {
                let logged = Logged::new(label, properties, valid_from, provenance);
                self.update_node(node_id, version_id, logged, ts)
            }
            WalOperation::UpdateEdge {
                edge_id,
                version_id,
                label,
                properties,
                valid_from,
                provenance,
            } => {
                let logged = Logged::new(label, properties, valid_from, provenance);
                self.update_edge(edge_id, version_id, logged, ts)
            }
            WalOperation::DeleteNode {
                node_id,
                valid_from,
                version_id,
                provenance,
            } => self.delete_node(node_id, valid_from, version_id, provenance, ts),
            WalOperation::DeleteEdge {
                edge_id,
                valid_from,
                version_id,
                provenance,
            } => self.delete_edge(edge_id, valid_from, version_id, provenance, ts),
            WalOperation::RetractNode {
                node_id,
                valid_to,
                version_id,
                provenance,
            } => self.retract_node(node_id, valid_to, version_id, provenance, ts),
            WalOperation::RetractEdge {
                edge_id,
                valid_to,
                version_id,
                provenance,
            } => self.retract_edge(edge_id, valid_to, version_id, provenance, ts),
            WalOperation::DeclareUniqueConstraint { label, property } => {
                if let Some(reg) = self.constraints {
                    reg.declare(label, property);
                }
                Ok(())
            }
            WalOperation::DropUniqueConstraint { label, property } => {
                if let Some(reg) = self.constraints {
                    reg.undeclare(label, property);
                }
                Ok(())
            }
            // A checkpoint marker is information only. Framing markers do not
            // get here: `resolve_transaction_frames` removes them (Issue #3413).
            WalOperation::Checkpoint { .. }
            | WalOperation::BeginTx { .. }
            | WalOperation::CommitTx { .. }
            | WalOperation::AbortTx { .. } => Ok(()),
        }
    }

    /// Replays a node create.
    ///
    /// Skip when both stores hold it. A head with a closed valid interval
    /// (tombstone or retraction) means this entry re-creates the id (#3428).
    fn create_node(
        &mut self,
        node_id: NodeId,
        logged_id: Option<VersionId>,
        logged: Logged,
        ts: Timestamp,
    ) -> Result<()> {
        let id = node_id.as_u64();
        self.max_node_id = Some(self.max_node_id.map_or(id, |max| max.max(id)));

        let current_node = self.current.get_node(node_id).ok();
        let (head, live) = node_heads(self.historical, node_id);
        if current_node.is_some() && live.is_some() {
            return Ok(());
        }
        let ahead = node_history_ahead(self.historical, head, ts);

        // Use the id that history already holds for this create, else the
        // logged id. An old segment logs none: then use current's id, so that
        // current and historical stay aligned. Use a new id only when history
        // holds each of these for another version.
        let version_id = match live {
            Some(vid) => vid,
            None => {
                let current_id = current_node.as_ref().map(|node| node.current_version);
                self.free_id(
                    [logged_id, current_id],
                    HistoricalStorage::node_version_id_in_use,
                )?
            }
        };
        self.next_version_id = bump_next_version_id(self.next_version_id, version_id);

        if current_node.is_none() {
            let metadata = VersionMetadata::new(TxId::new(RECOVERY_TX_ID), ts);
            let node = Node::with_metadata(
                node_id,
                logged.label,
                logged.properties.clone(),
                version_id,
                metadata,
            );
            self.current.insert_node_direct(node, ts)?;
        }

        // A history that is ahead holds this create and a later close.
        if live.is_none() && !ahead {
            // A tombstone or retraction head: this entry re-creates the id.
            // Keep the explicit close (Issue #3407, see module doc).
            if let Some(prev) = head {
                self.historical
                    .close_node_version_transaction_time(prev, ts)?;
            }
            self.historical.add_node_version_with_provenance(
                node_id,
                version_id,
                logged.valid_from,
                ts,
                logged.label,
                logged.properties,
                false,
                logged.provenance.map(Arc::new),
            )?;
        }
        Ok(())
    }

    /// Replays an edge create. Same rules as [`Self::create_node`].
    fn create_edge(
        &mut self,
        edge_id: EdgeId,
        logged_id: Option<VersionId>,
        source: NodeId,
        target: NodeId,
        logged: Logged,
        ts: Timestamp,
    ) -> Result<()> {
        let id = edge_id.as_u64();
        self.max_edge_id = Some(self.max_edge_id.map_or(id, |max| max.max(id)));

        let current_edge = self.current.get_edge(edge_id).ok();
        let (head, live) = edge_heads(self.historical, edge_id);
        if current_edge.is_some() && live.is_some() {
            return Ok(());
        }
        let ahead = edge_history_ahead(self.historical, head, ts);

        let version_id = match live {
            Some(vid) => vid,
            None => {
                let current_id = current_edge.as_ref().map(|edge| edge.current_version);
                self.free_id(
                    [logged_id, current_id],
                    HistoricalStorage::edge_version_id_in_use,
                )?
            }
        };
        self.next_version_id = bump_next_version_id(self.next_version_id, version_id);

        if current_edge.is_none() {
            let metadata = VersionMetadata::new(TxId::new(RECOVERY_TX_ID), ts);
            let edge = Edge::with_metadata(
                edge_id,
                logged.label,
                source,
                target,
                logged.properties.clone(),
                version_id,
                metadata,
            );
            self.current.insert_edge_direct(edge)?;
        }

        if live.is_none() && !ahead {
            // Keep the explicit close (Issue #3407, see module doc).
            if let Some(prev) = head {
                self.historical
                    .close_edge_version_transaction_time(prev, ts)?;
            }
            self.historical.add_edge_version_with_provenance(
                edge_id,
                version_id,
                logged.valid_from,
                ts,
                logged.label,
                source,
                target,
                logged.properties,
                false,
                logged.provenance.map(Arc::new),
            )?;
        }
        Ok(())
    }

    /// Replays a node update.
    ///
    /// If history holds the logged version at `ts`, the update is already applied. A
    /// second apply would make the version its own predecessor (Issue #3419).
    /// Else replay makes the same valid-time slices as the live path
    /// (ADR-0061). The WAL does not log structural ids. Replay mints them in
    /// the same order as the live path.
    /// Current state is always written, so a lagging snapshot converges.
    fn update_node(
        &mut self,
        node_id: NodeId,
        version_id: VersionId,
        logged: Logged,
        ts: Timestamp,
    ) -> Result<()> {
        let (version_id, is_new) = match self.historical.linked_node_version(version_id)? {
            None => (version_id, true),
            Some(held)
                if held.node_id == node_id && held.temporal.transaction_time().start() == ts =>
            {
                (version_id, false)
            }
            // The id belongs to another write. See "Version ids" in the module doc.
            Some(_) => match find_node_update(self.historical, node_id, &logged, ts)? {
                Some(applied_id) => (applied_id, false),
                None => (self.fresh_id()?, true),
            },
        };
        self.next_version_id = bump_next_version_id(self.next_version_id, version_id);

        let reasserted = if is_new {
            let plan = self
                .historical
                .plan_node_update(node_id, logged.valid_from)?;
            let (carry_id, reassert_id) = self.mint_plan_ids(&plan)?;
            self.historical
                .apply_node_update(
                    node_id,
                    &plan,
                    logged.valid_from,
                    ts,
                    version_id,
                    logged.label,
                    logged.properties.clone(),
                    logged.provenance.map(Arc::new),
                    carry_id,
                    reassert_id,
                )?
                .reasserted
        } else {
            // Already applied. After a backfill, current state is the
            // re-asserted head, not the logged version.
            live_structural_node_head(self.historical, node_id)?
        };

        let metadata = VersionMetadata::new(TxId::new(RECOVERY_TX_ID), ts);
        let node = match reasserted {
            Some((head_id, label, properties)) => {
                Node::with_metadata(node_id, label, properties, head_id, metadata)
            }
            None => Node::with_metadata(
                node_id,
                logged.label,
                logged.properties,
                version_id,
                metadata,
            ),
        };
        self.current.update_node_direct(node, ts)
    }

    /// Replays an edge update. Same rules as [`Self::update_node`].
    fn update_edge(
        &mut self,
        edge_id: EdgeId,
        version_id: VersionId,
        logged: Logged,
        ts: Timestamp,
    ) -> Result<()> {
        let (version_id, is_new) = match self.historical.linked_edge_version(version_id)? {
            None => (version_id, true),
            Some(held)
                if held.edge_id == edge_id && held.temporal.transaction_time().start() == ts =>
            {
                (version_id, false)
            }
            // The id belongs to another write. See "Version ids" in the module doc.
            Some(_) => match find_edge_update(self.historical, edge_id, &logged, ts)? {
                Some(applied_id) => (applied_id, false),
                None => (self.fresh_id()?, true),
            },
        };
        self.next_version_id = bump_next_version_id(self.next_version_id, version_id);
        // A current store that is ahead can hold a later delete of the
        // edge. The history head then gives the endpoints.
        let current_edge = self.current.get_edge(edge_id).ok();
        let (source, target) = match &current_edge {
            Some(edge) => (edge.source, edge.target),
            None => self
                .historical
                .get_current_edge_version(edge_id)
                .and_then(|vid| self.historical.get_edge_version(vid))
                .map(|v| (v.source, v.target))
                .ok_or(StorageError::EdgeNotFound(edge_id))?,
        };

        let reasserted = if is_new {
            let plan = self
                .historical
                .plan_edge_update(edge_id, logged.valid_from)?;
            let (carry_id, reassert_id) = self.mint_plan_ids(&plan)?;
            self.historical
                .apply_edge_update(
                    edge_id,
                    &plan,
                    logged.valid_from,
                    ts,
                    version_id,
                    logged.label,
                    source,
                    target,
                    logged.properties.clone(),
                    logged.provenance.map(Arc::new),
                    carry_id,
                    reassert_id,
                )?
                .reasserted
        } else {
            live_structural_edge_head(self.historical, edge_id)?
        };

        let metadata = VersionMetadata::new(TxId::new(RECOVERY_TX_ID), ts);
        let (vid, label, properties) = match reasserted {
            Some(head) => head,
            None => (version_id, logged.label, logged.properties),
        };
        if current_edge.is_none() {
            // The current store is ahead and holds a later delete.
            return Ok(());
        }
        let edge = Edge::with_metadata(edge_id, label, source, target, properties, vid, metadata);
        self.current.update_edge_direct(edge)
    }

    /// Replays a node delete.
    ///
    /// The tombstone gets the logged `valid_from` (possibly backdated, Issues
    /// #3221/#3400) and the logged provenance (Issue #3427). Its empty valid
    /// interval closes the node at `valid_from`.
    fn delete_node(
        &mut self,
        node_id: NodeId,
        valid_from: Timestamp,
        logged_id: Option<VersionId>,
        provenance: Option<Provenance>,
        ts: Timestamp,
    ) -> Result<()> {
        let current_node = self.current.get_node(node_id).ok();
        let (head, live) = node_heads(self.historical, node_id);
        let payload = if node_history_ahead(self.historical, head, ts) {
            None
        } else {
            node_close_payload(self.historical, current_node.as_ref(), head, live)?
        };

        if let Some((label, properties)) = payload {
            // Close the head and every other recorded slice, like the live
            // `apply_node_delete`. Keep this close (Issue #3407).
            if head.is_some() {
                self.historical.close_all_node_slices(node_id, ts)?;
            }
            let tombstone_id =
                self.closing_id(logged_id, HistoricalStorage::node_version_id_in_use)?;
            self.historical.add_node_version_with_provenance(
                node_id,
                tombstone_id,
                valid_from,
                ts,
                label,
                properties,
                true,
                provenance.map(Arc::new),
            )?;
        }
        if current_node.is_some() {
            self.current.delete_node_direct(node_id, ts)?;
        }
        Ok(())
    }

    /// Replays an edge delete. Same rules as [`Self::delete_node`].
    fn delete_edge(
        &mut self,
        edge_id: EdgeId,
        valid_from: Timestamp,
        logged_id: Option<VersionId>,
        provenance: Option<Provenance>,
        ts: Timestamp,
    ) -> Result<()> {
        let current_edge = self.current.get_edge(edge_id).ok();
        let (head, live) = edge_heads(self.historical, edge_id);
        let payload = if edge_history_ahead(self.historical, head, ts) {
            None
        } else {
            edge_close_payload(self.historical, current_edge.as_ref(), head, live)?
        };

        if let Some((label, source, target, properties)) = payload {
            // Like the live `apply_edge_delete`. Keep this close (Issue #3407).
            if head.is_some() {
                self.historical.close_all_edge_slices(edge_id, ts)?;
            }
            let tombstone_id =
                self.closing_id(logged_id, HistoricalStorage::edge_version_id_in_use)?;
            self.historical.add_edge_version_with_provenance(
                edge_id,
                tombstone_id,
                valid_from,
                ts,
                label,
                source,
                target,
                properties,
                true,
                provenance.map(Arc::new),
            )?;
        }
        if current_edge.is_some() {
            self.current.delete_edge_direct(edge_id)?;
        }
        Ok(())
    }

    /// Replays a valid-time retraction of a node (Issue #3230).
    ///
    /// Read the head's valid start before the close and the add.
    ///
    /// 1. Close the head's transaction time. Its valid interval does not
    ///    change (append-only). Keep this explicit close (Issue #3407).
    /// 2. Add a version with the same content, valid from the head's start to
    ///    the logged `valid_to`.
    /// 3. Remove the node from current storage.
    fn retract_node(
        &mut self,
        node_id: NodeId,
        valid_to: Timestamp,
        logged_id: Option<VersionId>,
        provenance: Option<Provenance>,
        ts: Timestamp,
    ) -> Result<()> {
        let current_node = self.current.get_node(node_id).ok();
        let (head, live) = node_heads(self.historical, node_id);
        let payload = if node_history_ahead(self.historical, head, ts) {
            None
        } else {
            node_close_payload(self.historical, current_node.as_ref(), head, live)?
        };

        if let Some((label, properties)) = payload {
            let valid_from = head
                .and_then(|vid| self.historical.get_node_version(vid))
                .map_or(ts, |v| v.temporal.valid_time().start());
            if let Some(head) = head {
                self.historical
                    .close_node_version_transaction_time(head, ts)?;
            }
            let retraction_id =
                self.closing_id(logged_id, HistoricalStorage::node_version_id_in_use)?;
            self.historical.add_retracted_node_version_with_provenance(
                node_id,
                retraction_id,
                valid_from,
                valid_to,
                ts,
                label,
                properties,
                provenance.map(Arc::new),
            )?;
        }
        if current_node.is_some() {
            self.current.delete_node_direct(node_id, ts)?;
        }
        Ok(())
    }

    /// Replays a valid-time retraction of an edge. Same rules as
    /// [`Self::retract_node`].
    fn retract_edge(
        &mut self,
        edge_id: EdgeId,
        valid_to: Timestamp,
        logged_id: Option<VersionId>,
        provenance: Option<Provenance>,
        ts: Timestamp,
    ) -> Result<()> {
        let current_edge = self.current.get_edge(edge_id).ok();
        let (head, live) = edge_heads(self.historical, edge_id);
        let payload = if edge_history_ahead(self.historical, head, ts) {
            None
        } else {
            edge_close_payload(self.historical, current_edge.as_ref(), head, live)?
        };

        if let Some((label, source, target, properties)) = payload {
            let valid_from = head
                .and_then(|vid| self.historical.get_edge_version(vid))
                .map_or(ts, |v| v.temporal.valid_time().start());
            // Keep this close (Issue #3407, see module doc).
            if let Some(head) = head {
                self.historical
                    .close_edge_version_transaction_time(head, ts)?;
            }
            let retraction_id =
                self.closing_id(logged_id, HistoricalStorage::edge_version_id_in_use)?;
            self.historical.add_retracted_edge_version_with_provenance(
                edge_id,
                retraction_id,
                valid_from,
                valid_to,
                ts,
                label,
                source,
                target,
                properties,
                provenance.map(Arc::new),
            )?;
        }
        if current_edge.is_some() {
            self.current.delete_edge_direct(edge_id)?;
        }
        Ok(())
    }

    /// Returns the next version id that no operation of this pass logs and no
    /// store holds. The caller moves `next_version_id` past it.
    fn fresh_id(&self) -> Result<VersionId> {
        let mut raw = self.next_version_id;
        loop {
            let id = VersionId::new(raw)?;
            if !self.logged_ids.contains(&id)
                && !self.historical.node_version_id_in_use(id)
                && !self.historical.edge_version_id_in_use(id)
            {
                return Ok(id);
            }
            raw = raw.saturating_add(1);
        }
    }

    /// Returns the first of `candidates` that history does not hold
    /// (`in_use`), or a new id. The caller moves `next_version_id` past it.
    fn free_id<const N: usize>(
        &self,
        candidates: [Option<VersionId>; N],
        in_use: fn(&HistoricalStorage, VersionId) -> bool,
    ) -> Result<VersionId> {
        candidates
            .into_iter()
            .flatten()
            .find(|id| !in_use(self.historical, *id))
            .map_or_else(|| self.fresh_id(), Ok)
    }

    /// Returns the version id for a delete or a retraction. Moves
    /// `next_version_id` past the result.
    ///
    /// This is the logged id. It is a new id for segments that log none
    /// (Issue #3406), and when history already holds the logged id
    /// (`in_use`). The caller has checked that the close is not applied yet,
    /// so a held id belongs to another version.
    fn closing_id(
        &mut self,
        logged: Option<VersionId>,
        in_use: fn(&HistoricalStorage, VersionId) -> bool,
    ) -> Result<VersionId> {
        let id = self.free_id([logged], in_use)?;
        self.next_version_id = bump_next_version_id(self.next_version_id, id);
        Ok(id)
    }

    /// Mints the structural ids for an update plan: carry-forward first, then
    /// re-assertion, each only if the plan has it.
    fn mint_plan_ids(
        &mut self,
        plan: &UpdatePlan,
    ) -> Result<(Option<VersionId>, Option<VersionId>)> {
        let carry = plan
            .carry_from
            .map(|_| mint_structural_version_id(&mut self.next_version_id))
            .transpose()?;
        let reassert = plan
            .reassert
            .map(|_| mint_structural_version_id(&mut self.next_version_id))
            .transpose()?;
        Ok((carry, reassert))
    }
}

/// Returns the node's history head, and the same head again if its valid
/// interval is open (live).
fn node_heads(
    historical: &HistoricalStorage,
    node_id: NodeId,
) -> (Option<VersionId>, Option<VersionId>) {
    let head = historical.get_current_node_version(node_id);
    let live = head.filter(|vid| {
        historical
            .get_node_version(*vid)
            .is_some_and(|v| v.temporal.valid_time().is_current())
    });
    (head, live)
}

/// Edge form of [`node_heads`].
fn edge_heads(
    historical: &HistoricalStorage,
    edge_id: EdgeId,
) -> (Option<VersionId>, Option<VersionId>) {
    let head = historical.get_current_edge_version(edge_id);
    let live = head.filter(|vid| {
        historical
            .get_edge_version(*vid)
            .is_some_and(|v| v.temporal.valid_time().is_current())
    });
    (head, live)
}

/// Returns the content for the version that closes a node (delete or
/// retraction), or `None` when history already holds that close (#3428).
///
/// Uses the current node when there is one. Else it rebuilds the content
/// from the live head.
fn node_close_payload(
    historical: &HistoricalStorage,
    current_node: Option<&Node>,
    head: Option<VersionId>,
    live: Option<VersionId>,
) -> Result<Option<(InternedString, PropertyMap)>> {
    if let Some(node) = current_node {
        let open = live.is_some() || head.is_none();
        return Ok(open.then(|| (node.label, node.properties.clone())));
    }
    let Some(vid) = live else {
        return Ok(None);
    };
    match historical.get_node_version(vid).map(|v| v.label) {
        Some(label) => Ok(Some((label, historical.reconstruct_node_properties(vid)?))),
        None => Ok(None),
    }
}

/// Edge form of [`node_close_payload`].
fn edge_close_payload(
    historical: &HistoricalStorage,
    current_edge: Option<&Edge>,
    head: Option<VersionId>,
    live: Option<VersionId>,
) -> Result<Option<EdgePayload>> {
    if let Some(edge) = current_edge {
        let open = live.is_some() || head.is_none();
        return Ok(open.then(|| {
            (
                edge.label,
                edge.source,
                edge.target,
                edge.properties.clone(),
            )
        }));
    }
    let Some(vid) = live else {
        return Ok(None);
    };
    let head_fields = historical
        .get_edge_version(vid)
        .map(|v| (v.label, v.source, v.target));
    match head_fields {
        Some((label, source, target)) => Ok(Some((
            label,
            source,
            target,
            historical.reconstruct_edge_properties(vid)?,
        ))),
        None => Ok(None),
    }
}

/// Finds the version that an earlier replay recorded for a node update whose
/// logged id belongs to another write.
///
/// Such a version has a new id, so it is found by its commit time, its valid
/// start and its content.
fn find_node_update(
    historical: &HistoricalStorage,
    node_id: NodeId,
    logged: &Logged,
    ts: Timestamp,
) -> Result<Option<VersionId>> {
    let mut next = historical.get_current_node_version(node_id);
    while let Some(vid) = next {
        let version = historical.get_node_version_any_tier(vid)?;
        let recorded = version.temporal.transaction_time().start();
        if recorded < ts {
            break;
        }
        if recorded == ts
            && !version.id.is_structural()
            && version.temporal.valid_time().start() == logged.valid_from
            && version.label == logged.label
            && historical.reconstruct_node_properties(version.id)? == logged.properties
        {
            return Ok(Some(version.id));
        }
        next = version.prev_version;
    }
    Ok(None)
}

/// Edge form of [`find_node_update`].
fn find_edge_update(
    historical: &HistoricalStorage,
    edge_id: EdgeId,
    logged: &Logged,
    ts: Timestamp,
) -> Result<Option<VersionId>> {
    let mut next = historical.get_current_edge_version(edge_id);
    while let Some(vid) = next {
        let version = historical.get_edge_version_any_tier(vid)?;
        let recorded = version.temporal.transaction_time().start();
        if recorded < ts {
            break;
        }
        if recorded == ts
            && !version.id.is_structural()
            && version.temporal.valid_time().start() == logged.valid_from
            && version.label == logged.label
            && historical.reconstruct_edge_properties(version.id)? == logged.properties
        {
            return Ok(Some(version.id));
        }
        next = version.prev_version;
    }
    Ok(None)
}

/// Returns `true` when the node's history head was recorded after `ts`.
///
/// Background persistence takes the manifest LSN before it saves the
/// history. So the saved history can hold writes past that LSN, and replay
/// can meet an operation that the history holds with later ones. The
/// history side of that operation is then already applied. A close of the
/// later head at the earlier `ts` breaks the transaction-time order and
/// fails the open.
fn node_history_ahead(
    historical: &HistoricalStorage,
    head: Option<VersionId>,
    ts: Timestamp,
) -> bool {
    head.and_then(|vid| historical.get_node_version(vid))
        .is_some_and(|v| v.temporal.transaction_time().start() > ts)
}

/// Edge form of [`node_history_ahead`].
fn edge_history_ahead(
    historical: &HistoricalStorage,
    head: Option<VersionId>,
    ts: Timestamp,
) -> bool {
    head.and_then(|vid| historical.get_edge_version(vid))
        .is_some_and(|v| v.temporal.transaction_time().start() > ts)
}

#[cfg(test)]
mod tests;
