//! The changefeed reads of a cold store.
//!
//! They use only [`ColdStore`] reads, so each store gives the same rows.

use std::cell::RefCell;
use std::collections::HashMap;

use super::ColdStore;
use crate::core::changefeed::{
    BoundedChanges, ChangeCursor, EntityKind, RawChange, consider_version,
};
use crate::core::error::Result;
use crate::core::id::VersionId;
use crate::core::namespace::{
    NamespaceId, intern_namespace, namespace_of, unresolved_namespace_id,
};
use crate::core::temporal::{BiTemporalInterval, TimeRange};
use crate::core::version::VersionData;

impl dyn ColdStore {
    /// Filter-during-decode changefeed scan of the cold tier (Issue #3216, PR 2).
    ///
    /// Runs the shared [`consider_version`] predicate (transaction-time window, optional
    /// valid-time window, optional label filter, and the strict `> resume_after` cursor) inline
    /// as each node then edge version is decoded, retaining only the `bound`-smallest survivors
    /// by [`ChangeCursor`] order. It returns `Vec<RawChange>` directly — the caller no longer
    /// materializes a full `Vec<NodeVersion>` / `Vec<EdgeVersion>` and re-filters it.
    ///
    /// # Correctness note — no `version_id` early-stop
    ///
    /// Cold storage is keyed by `VersionId`, but a version's id is allocated at transaction-build
    /// time while its commit timestamp is assigned later, so `version_id` is **not** monotonic
    /// with transaction time — two concurrent commits can invert the two orders. The changefeed
    /// is ordered by transaction time (`ChangeCursor`), so an early-stop / `range()` on the
    /// ascending `version_id` key would silently drop or misorder rows. This scan therefore
    /// **decodes every entry** (I/O stays O(N)) and only the in-memory retention is bounded. A
    /// true sub-linear cold pushdown needs a transaction-time-ordered directory (tracked
    /// follow-up), not a `version_id` range.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn collect_changes_filtered(
        &self,
        tx_window: &TimeRange,
        valid_window: Option<&TimeRange>,
        label_filter: Option<&str>,
        resume_after: Option<ChangeCursor>,
        bound: usize,
    ) -> Result<Vec<RawChange>> {
        let mut acc = BoundedChanges::new(bound);

        // Namespace derivation for the cold tier (Issue #3349, PR3c). The immutable
        // ride-along namespace key is carried only on **anchor** versions (a delta
        // never diffs the immutable key). Cold storage cannot cheaply reconstruct a
        // delta's property chain during a scan, but it does not need to *when the
        // covering anchor is also cold*: the table is keyed by `VersionId` and
        // iterated ascending, and an entity's create version (its lowest `VersionId`)
        // is always an anchor carrying the key — so an in-cold anchor is decoded
        // *before* any of its deltas. We record **every** anchor's namespace
        // (default included) in a running map as it is decoded and read a delta's
        // namespace back from it (fast path).
        //
        // # LRU anchor-split (the fail-closed miss)
        //
        // The "anchor always precedes delta" invariant only holds *within* the cold
        // scan. Under `MigrationPolicy::aggressive()` / `enable_lru`, a
        // frequently-accessed anchor can stay HOT while an older delta migrates COLD
        // — so a cold delta's covering anchor is absent from this scan. A map MISS is
        // therefore **not** a `default` entity; it is an unresolvable-here delta. We
        // stamp such a delta with the reserved
        // [`crate::core::namespace::UNRESOLVED_NAMESPACE`] sentinel — **never**
        // `default` — and the [`HistoricalStorage`] layer, which sees both tiers,
        // re-derives its real namespace via tier-aware reconstruction (see
        // `resolve_unresolved_namespaces`). Failing open to `default` here would leak
        // the change to `default`-scoped subscribers and hide it from its own.
        let unresolved_ns_id = unresolved_namespace_id();
        let mut node_ns: HashMap<u64, NamespaceId> = HashMap::new();
        let mut edge_ns: HashMap<u64, NamespaceId> = HashMap::new();

        self.visit_node_versions(&mut |v| {
            #[cfg(test)]
            crate::storage::redb_cold_storage::count_cold_decode();
            let ns_id =
                version_namespace_id(&v.data, v.node_id.as_u64(), &mut node_ns, unresolved_ns_id);
            consider_version(
                &mut acc,
                resume_after,
                v.id.as_u64(),
                v.node_id.as_u64(),
                EntityKind::Node,
                &v.temporal,
                v.label,
                v.prev_version.is_none(),
                tx_window,
                valid_window,
                label_filter,
                move || ns_id,
            );
            Ok(())
        })?;

        self.visit_edge_versions(&mut |v| {
            #[cfg(test)]
            crate::storage::redb_cold_storage::count_cold_decode();
            let ns_id =
                version_namespace_id(&v.data, v.edge_id.as_u64(), &mut edge_ns, unresolved_ns_id);
            consider_version(
                &mut acc,
                resume_after,
                v.id.as_u64(),
                v.edge_id.as_u64(),
                EntityKind::Edge,
                &v.temporal,
                v.label,
                v.prev_version.is_none(),
                tx_window,
                valid_window,
                label_filter,
                move || ns_id,
            );
            Ok(())
        })?;

        Ok(acc.into_vec())
    }

    /// Materialize the changefeed rows for an explicit, ascending list of candidate cursors
    /// (Issue #3677 — the cold-tier directory pushdown).
    ///
    /// Each candidate names one cold row (`kind_ord` + `version_id`). This point-reads that row
    /// (decoding it — I/O is `O(candidates)`, not `O(N_cold)`) and feeds the decoded version
    /// through the **same** [`consider_version`] the full scan uses, so the retained page is
    /// byte-identical to [`collect_changes_filtered`](Self::collect_changes_filtered) for the same
    /// arguments. Because candidates arrive in ascending [`ChangeCursor`] order and
    /// `consider_version` keeps only the `bound`-smallest survivors, once the accumulator holds
    /// `bound` rows no later candidate can displace one, so the walk early-stops.
    ///
    /// A candidate whose version_id is absent (raced eviction between directory read and point
    /// read) is skipped, never an error.
    pub(crate) fn collect_changes_from_cursors(
        &self,
        cursors: &[ChangeCursor],
        tx_window: &TimeRange,
        valid_window: Option<&TimeRange>,
        label_filter: Option<&str>,
        resume_after: Option<ChangeCursor>,
        bound: usize,
    ) -> Result<Vec<RawChange>> {
        let mut acc = BoundedChanges::new(bound);

        // Namespace resolution mirrors the full scan (`collect_changes_filtered`): an anchor's
        // namespace is read from its own properties and recorded per entity; a delta reads its
        // entity's namespace back from the map when its covering anchor was also point-read on this
        // walk (in ascending-cursor order the anchor's earlier tx-time usually precedes the delta),
        // else it is stamped with the fail-closed `UNRESOLVED_NAMESPACE` sentinel — never `default`.
        // Any residual sentinel is re-derived tier-aware by the `HistoricalStorage` layer's
        // `resolve_unresolved_namespaces`, exactly as for the full-scan path, so the retained page is
        // byte-identical either way (see Issue #3349 PR3c).
        let unresolved_ns_id = unresolved_namespace_id();
        let mut node_ns: HashMap<u64, NamespaceId> = HashMap::new();
        let mut edge_ns: HashMap<u64, NamespaceId> = HashMap::new();

        for cursor in cursors {
            // Early-stop: with a finite bound and ascending candidates, once `bound` survivors are
            // retained no larger-cursor candidate can belong on the page.
            if bound != usize::MAX && acc.len() >= bound {
                break;
            }

            let version_id = VersionId::new_unchecked(cursor.version_id);
            match EntityKind::from_ord(cursor.kind_ord) {
                EntityKind::Node => {
                    if let Some(v) = self.get_node_version(version_id)? {
                        let ns_id = version_namespace_id(
                            &v.data,
                            v.node_id.as_u64(),
                            &mut node_ns,
                            unresolved_ns_id,
                        );
                        consider_version(
                            &mut acc,
                            resume_after,
                            v.id.as_u64(),
                            v.node_id.as_u64(),
                            EntityKind::Node,
                            &v.temporal,
                            v.label,
                            v.prev_version.is_none(),
                            tx_window,
                            valid_window,
                            label_filter,
                            move || ns_id,
                        );
                    }
                }
                EntityKind::Edge => {
                    if let Some(v) = self.get_edge_version(version_id)? {
                        let ns_id = version_namespace_id(
                            &v.data,
                            v.edge_id.as_u64(),
                            &mut edge_ns,
                            unresolved_ns_id,
                        );
                        consider_version(
                            &mut acc,
                            resume_after,
                            v.id.as_u64(),
                            v.edge_id.as_u64(),
                            EntityKind::Edge,
                            &v.temporal,
                            v.label,
                            v.prev_version.is_none(),
                            tx_window,
                            valid_window,
                            label_filter,
                            move || ns_id,
                        );
                    }
                }
            }
        }

        Ok(acc.into_vec())
    }

    /// Stream the [`ChangeCursor`] of every version currently held in cold storage, invoking `emit`
    /// on each — the streaming seed of the in-memory cold-change directory (Issue #3677).
    ///
    /// Unlike a materializing scan this never accumulates a `Vec<NodeVersion>` / `Vec<EdgeVersion>`
    /// or an uncapped `Vec<ChangeCursor>`: it reads one link at a time, computes its cursor, and
    /// hands it to `emit`. Peak memory is therefore whatever
    /// `emit` retains (the directory caps that at `max_entries`), not `O(N_cold)` decoded versions.
    /// This is the honest one-time `O(N_cold)` seed I/O, run lazily on first changefeed use.
    ///
    /// It walks the links ([`ColdStore::visit_links`]), which the decode counter does
    /// not count, so the changefeed decode-count tests measure only query-time point reads, never this seed.
    ///
    /// Returns `Err` on any cold I/O / decode failure (the caller then latches the directory
    /// `Degraded` and every query degrades to the full scan — a failed seed is never served as a
    /// complete empty answer).
    pub(crate) fn stream_change_cursors<E>(&self, emit: E) -> Result<()>
    where
        E: FnMut(ChangeCursor),
    {
        // Both closures below call it.
        let emit = RefCell::new(emit);
        let visit = |kind, entity: u64, id: VersionId, temporal: &BiTemporalInterval| {
            let recorded = temporal.transaction_time().start();
            (emit.borrow_mut())(ChangeCursor::for_version(
                recorded,
                kind,
                entity,
                id.as_u64(),
            ));
        };
        self.visit_links(
            &mut |v| visit(EntityKind::Node, v.node_id.as_u64(), v.id, &v.temporal),
            &mut |v| visit(EntityKind::Edge, v.edge_id.as_u64(), v.id, &v.temporal),
        )
    }
}

/// Derive an entity version's interned [`NamespaceId`] during a cold-tier scan
/// (Issue #3349, PR3c), maintaining the running anchor→namespace map keyed by
/// entity id. An anchor's namespace is read directly from its properties and
/// recorded; a delta reads its entity's namespace back from the map (its
/// covering anchor, if also cold, was decoded earlier — see
/// `collect_changes_filtered`).
///
/// **Every** anchor is recorded — `default` entities included — so a map MISS
/// for a delta is unambiguous: it means the delta's covering anchor is **not in
/// this cold scan** (the LRU anchor-split case), not merely that the entity is
/// `default`. Such a miss returns `unresolved_ns_id` (the fail-closed
/// [`crate::core::namespace::UNRESOLVED_NAMESPACE`] sentinel) rather than
/// `default`; the [`HistoricalStorage`](crate::storage::historical) layer
/// re-derives the real namespace tier-aware afterward. Returning `default` here
/// would leak the change to `default`-scoped subscribers.
fn version_namespace_id(
    data: &VersionData,
    entity_id: u64,
    seen: &mut HashMap<u64, NamespaceId>,
    unresolved_ns_id: NamespaceId,
) -> NamespaceId {
    match data {
        VersionData::Anchor { properties, .. } => {
            let ns_id = intern_namespace(&namespace_of(properties));
            // Record every anchor (default included) so a later delta MISS is a
            // genuine "anchor not in this scan" signal, not a default entity.
            seen.insert(entity_id, ns_id);
            ns_id
        }
        VersionData::Delta { .. } => seen.get(&entity_id).copied().unwrap_or(unresolved_ns_id),
    }
}
