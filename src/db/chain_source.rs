//! A [`VersionSource`] over the live historical store (Issue #3351).
//!
//! The provenance-chain sealer and verifier both resolve authoritative version
//! content through this source, so a sealed leaf and a recomputed leaf hash
//! identical bytes unless the stored version was tampered with. Reading the
//! *stored* version (including superseded/tombstone versions) is exactly what
//! makes on-disk tamper detectable: a byte changed in a persisted version
//! changes the recomputed leaf and breaks the fold at that transaction.
//!
//! # Hashing the immutable logical version, not its storage encoding
//!
//! Several facets of a stored version are mutated by *later* writes and
//! therefore cannot be bound into an append-only leaf:
//! - its transaction-time END and its `is_current` flag change when a newer
//!   version supersedes it (see `chain::supersede`), and
//! - its anchor/delta **encoding** changes: AletheiaDB re-encodes a prior
//!   anchor as a reverse delta when a new version arrives, so the raw
//!   `VersionData` for a fixed version id is not stable over time.
//!
//! So this source hashes the version's **reconstructed full property state**
//! (stable regardless of anchor/delta re-encoding) plus its immutable identity
//! and creation coordinates (`valid_from`/`transaction_from`, the previous
//! version or, behind a structural one, the previous write (see
//! [`RestatedLink`]), provenance) and `valid_to`, with `transaction_to` and `is_current`
//! normalized out. The
//! same normalization runs on the seal and verify paths (both route through
//! this source), so their leaves match by construction — while a tampered
//! property value, valid-from/transaction-from, provenance, or identity still
//! diverges and is caught.

use std::sync::Arc;

use parking_lot::RwLock;

use crate::core::id::VersionId;
use crate::core::interning::GLOBAL_INTERNER;
use crate::provenance_chain::canonical::temporal_micros;
use crate::provenance_chain::{
    DerivedStateFault, EntityKind, RestatedLink, StoredIntervalEnds, VersionHashInput,
    VersionSource,
};
use crate::storage::current::CurrentStorage;
use crate::storage::historical::HistoricalStorage;

/// A [`VersionSource`] backed by the database's historical storage.
pub(crate) struct DbVersionSource {
    historical: Arc<RwLock<HistoricalStorage>>,
    current: Arc<CurrentStorage>,
}

impl DbVersionSource {
    /// Wrap a shared historical store as a version source. `current` is the
    /// store derived from it, checked by
    /// [`check_derived_state`](VersionSource::check_derived_state).
    pub(crate) fn new(
        historical: Arc<RwLock<HistoricalStorage>>,
        current: Arc<CurrentStorage>,
    ) -> Self {
        DbVersionSource {
            historical,
            current,
        }
    }
}

impl VersionSource for DbVersionSource {
    fn fetch(&self, kind: EntityKind, _id: u64, version_id: u64) -> Option<VersionHashInput> {
        let historical = self.historical.read();
        fetch_locked(&historical, kind, version_id)
    }

    fn fetch_stored_ends(
        &self,
        kind: EntityKind,
        _id: u64,
        version_id: u64,
    ) -> Option<StoredIntervalEnds> {
        let historical = self.historical.read();
        stored_ends_locked(&historical, kind, version_id)
    }

    /// See [`crate::db::chain::coverage`]. A commit writes both stores under
    /// `historical.write()`, so the read lock keeps them in step here.
    fn check_derived_state(&self, scope: Option<(EntityKind, u64)>) -> Option<DerivedStateFault> {
        let historical = self.historical.read();
        crate::db::chain::coverage::check(&historical, &self.current, scope)
    }

    /// Hold the historical **read lock once** for the whole verification pass
    /// (Issue #3351 task #2). `verify_full`/`verify_entity` route every leaf
    /// re-fetch through the borrowed [`LockedDbVersionSource`], so the pass
    /// acquires the lock a single time instead of once per version — turning an
    /// O(versions) lock churn into O(1).
    fn scoped(&self, f: &mut dyn FnMut(&dyn VersionSource)) {
        let historical = self.historical.read();
        let locked = LockedDbVersionSource {
            historical: &historical,
        };
        f(&locked);
    }
}

/// A [`VersionSource`] view over an **already-locked** historical store,
/// borrowed for the duration of one `scoped` verification pass. Its `fetch`
/// never re-locks (Issue #3351 task #2).
struct LockedDbVersionSource<'a> {
    historical: &'a HistoricalStorage,
}

impl VersionSource for LockedDbVersionSource<'_> {
    fn fetch(&self, kind: EntityKind, _id: u64, version_id: u64) -> Option<VersionHashInput> {
        fetch_locked(self.historical, kind, version_id)
    }

    fn fetch_stored_ends(
        &self,
        kind: EntityKind,
        _id: u64,
        version_id: u64,
    ) -> Option<StoredIntervalEnds> {
        stored_ends_locked(self.historical, kind, version_id)
    }
    // `scoped` default (call `f(self)`): the read lock is already held.
}

/// Reconstruct the authoritative, normalized [`VersionHashInput`] for a version
/// from an already-locked historical store. Shared by the per-call
/// [`DbVersionSource::fetch`] and the single-lock
/// [`LockedDbVersionSource::fetch`] so both produce byte-identical leaves.
///
/// # GDPR crypto-shred invariant — DO NOT reroute through the unsealing boundary
///
/// Properties MUST be reconstructed via the **raw** `reconstruct_node_properties`
/// / `reconstruct_edge_properties` storage path, which is crypto-shred-**unaware**
/// and returns the bytes exactly as stored — for a designated property that is the
/// sealed `PropertyValue::Bytes(SUBJ…)` envelope (ciphertext), never the plaintext.
/// This is what makes the provenance-chain leaf **erasure-stable** (AC4, Issue
/// #3359): the leaf binds the ciphertext, and `erase_subject` destroys only the
/// subject key — never the stored envelope — so the recomputed leaf is unchanged
/// and `verify_chain` still passes after a crypto-shred, while a tamper of the
/// envelope bytes is still caught.
///
/// This function MUST NOT route through the db-API unsealing hooks
/// (`materialize_shred` / `unseal_node_view` / `unseal_edge_view`,
/// `src/db/crypto_shred/api.rs`). Doing so would make the leaf bind **plaintext**,
/// which (1) breaks AC4 — a leaf over destroyed plaintext can no longer be
/// recomputed after erasure, so `verify_chain` would spuriously fail — and (2)
/// would defeat on-disk tamper detection for sealed values. Non-crypto-shred data
/// is unaffected: with no designation, historical holds plaintext and the leaf
/// binds it exactly as before.
fn fetch_locked(
    historical: &HistoricalStorage,
    kind: EntityKind,
    version_id: u64,
) -> Option<VersionHashInput> {
    let vid = VersionId::new(version_id).ok()?;
    // Cold-tier aware (Issue #3351 finding 5): read the version metadata via
    // the tiered getter so verify does not FALSE-FAIL ("version not found")
    // once a sealed version has migrated to the Redb cold tier. Property
    // reconstruction (`reconstruct_*_properties`) is already tier-aware.
    let mut input = match kind {
        EntityKind::Node => {
            let v = historical.get_node_version_tiered(vid).ok().flatten()?;
            let mut input = VersionHashInput::from(v.as_ref());
            let full = historical.reconstruct_node_properties(vid).ok()?;
            input.properties = resolve_properties(&full);
            input
        }
        EntityKind::Edge => {
            let v = historical.get_edge_version_tiered(vid).ok().flatten()?;
            let mut input = VersionHashInput::from(v.as_ref());
            let full = historical.reconstruct_edge_properties(vid).ok()?;
            input.properties = resolve_properties(&full);
            input
        }
    };
    input.restated_prev = input
        .prev_version_id
        .and_then(|prev| restated_link(historical, kind, prev));
    normalize_immutable(&mut input);
    Some(input)
}

/// What the leaf binds for a link to `prev`, or `None` when `prev` is a write
/// or no write is behind it.
///
/// At most two structural versions are between two writes: the head that the
/// first one re-asserted, and the carry-forward version of the second one.
fn restated_link(
    historical: &HistoricalStorage,
    kind: EntityKind,
    prev: u64,
) -> Option<RestatedLink> {
    let mut id = VersionId::new(prev).ok()?;
    let mut carried = None;
    for _ in 0..2 {
        if !id.is_structural() {
            break;
        }
        let (temporal, before) = match kind {
            EntityKind::Node => {
                let v = historical.get_node_version_tiered(id).ok().flatten()?;
                (v.temporal, v.prev_version)
            }
            EntityKind::Edge => {
                let v = historical.get_edge_version_tiered(id).ok().flatten()?;
                (v.temporal, v.prev_version)
            }
        };
        // A carry-forward version ends where the write starts. A re-asserted
        // head is open.
        carried.get_or_insert(!temporal.valid_time().is_current());
        id = before?;
    }
    (!id.is_structural()).then_some(RestatedLink {
        prev_write_id: id.as_u64(),
        carried: carried?,
    })
}

/// The stored (un-normalized) interval ends of a version, for the
/// timeline-consistency check in `provenance_chain::verify`.
fn stored_ends_locked(
    historical: &HistoricalStorage,
    kind: EntityKind,
    version_id: u64,
) -> Option<StoredIntervalEnds> {
    let vid = VersionId::new(version_id).ok()?;
    let (_, valid_to, _, transaction_to) = match kind {
        EntityKind::Node => temporal_micros(
            &historical
                .get_node_version_tiered(vid)
                .ok()
                .flatten()?
                .temporal,
        ),
        EntityKind::Edge => temporal_micros(
            &historical
                .get_edge_version_tiered(vid)
                .ok()
                .flatten()?
                .temporal,
        ),
    };
    Some(StoredIntervalEnds {
        valid_to,
        transaction_to,
    })
}

/// Resolve an interned-keyed property map into `(String, value)` pairs. Key
/// ordering is irrelevant — the canonical encoder sorts by key.
fn resolve_properties(
    map: &crate::core::property::PropertyMap,
) -> Vec<(String, crate::core::property::PropertyValue)> {
    map.iter()
        .filter_map(|(key, value)| {
            GLOBAL_INTERNER
                .resolve_with(*key, |s| s.to_string())
                .map(|name| (name, value.clone()))
        })
        .collect()
}

/// Normalize the fields a later supersession mutates to their as-written state,
/// so a version's leaf is stable after sealing.
///
/// `transaction_to` and `is_current` are ALWAYS normalized out: a successor
/// version closes the prior version's open transaction interval and flips
/// `is_current`, so neither can be bound into an append-only leaf.
/// `db::chain::coverage` covers `transaction_to` instead: it must be the commit
/// of the write that superseded the version.
///
/// The valid-time **end** (`valid_to`) is bound as stored. Since #3504
/// `chain::supersede` leaves the prior version's valid interval open, so a
/// version's `valid_to` is fixed when the version is written: open for an
/// ordinary write, closed for a tombstone or a retraction (also one dated in
/// the future). Binding it makes ending a live fact, or undoing a retraction,
/// change the leaf.
///
/// Before this, only a "born-closed" end (`valid_to <= transaction_from`, or a
/// tombstone) was bound, so a future-dated retraction could be erased on disk
/// and a live fact ended on disk without failing verification. A chain sealed
/// by such a build holds leaves without the `valid_to` of a future-dated
/// retraction; those versions fail verification here (see CHANGELOG).
fn normalize_immutable(input: &mut VersionHashInput) {
    input.transaction_to = None;
    input.is_current = true;
}
