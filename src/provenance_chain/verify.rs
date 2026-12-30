//! Verification of a provenance hash chain, independent of the database (Issue #3351).
//!
//! Verification recomputes leaves and the folded chain from a
//! [`VersionSource`] (which reconstructs the authoritative version content) plus
//! the genesis, and compares against the sealed digests:
//! - [`verify_full`] walks the whole chain from genesis and localizes the
//!   **earliest** broken sequence number.
//! - [`verify_entity`] recomputes only one entity's leaves using a per-entity
//!   index, with no full scan.
//! - [`verify_against_anchor`] proves the current chain extends a previously
//!   exported [`ChainHead`], detecting rollback (truncation) and fork
//!   (divergence).

use std::collections::HashMap;

use super::canonical::{
    EntityKind, VersionHashInput, chain_step, leaf_matches, tx_digest, version_leaf,
};
use super::record::{ChainHead, ChainTxRecord};

/// Reconstructs the authoritative, hashable form of a specific version.
///
/// Implemented against whatever holds the real version content (the historical
/// store at runtime, or a synthetic map in tests). Returning `None` means the
/// referenced version cannot be found, which fails verification.
pub trait VersionSource {
    /// Fetch the normalized hash input for `(kind, id, version_id)`.
    fn fetch(&self, kind: EntityKind, id: u64, version_id: u64) -> Option<VersionHashInput>;

    /// The version's interval **ends** as stored, before the leaf
    /// normalization in [`fetch`](Self::fetch) drops them.
    ///
    /// The leaf cannot bind an end a later write changes, so the
    /// timeline-consistency check compares the stored ends with the
    /// successor's leaf-bound start instead. `None` (the default) means the
    /// source cannot tell, and the check falls back to the normalized input.
    fn fetch_stored_ends(
        &self,
        _kind: EntityKind,
        _id: u64,
        _version_id: u64,
    ) -> Option<StoredIntervalEnds> {
        None
    }

    /// Check the state the database answers from that no leaf binds, because it
    /// is derived from sealed versions: the versions the engine itself writes
    /// (carry-forwards and re-assertions) and the current-state copy.
    ///
    /// `scope` limits the check to one entity. `None` (the default) means the
    /// source has no derived state, or none of it is wrong.
    fn check_derived_state(&self, _scope: Option<(EntityKind, u64)>) -> Option<DerivedStateFault> {
        None
    }

    /// Run `f` against a fetch view for the duration of one verification pass,
    /// giving a lock-backed source the chance to acquire its underlying shared
    /// lock **once** for the whole pass instead of re-locking on every
    /// [`fetch`](Self::fetch) (Issue #3351 AC4 / task #2).
    ///
    /// The default implementation simply runs `f` against `self` — correct for
    /// any source whose `fetch` is already cheap/lock-free (e.g. an in-memory
    /// test map). A source that guards real storage behind a `RwLock` overrides
    /// this to hold its read guard across `f`, so a full/entity verify takes the
    /// read lock a single time rather than once per version.
    fn scoped(&self, f: &mut dyn FnMut(&dyn VersionSource)) {
        // Object-safe self-reborrow: `&Self` cannot coerce to `&dyn` for an
        // unsized `Self`, so wrap it in a `Sized` adapter that delegates `fetch`.
        struct Reborrow<'a, S: ?Sized>(&'a S);
        impl<S: VersionSource + ?Sized> VersionSource for Reborrow<'_, S> {
            fn fetch(
                &self,
                kind: EntityKind,
                id: u64,
                version_id: u64,
            ) -> Option<VersionHashInput> {
                self.0.fetch(kind, id, version_id)
            }
            fn fetch_stored_ends(
                &self,
                kind: EntityKind,
                id: u64,
                version_id: u64,
            ) -> Option<StoredIntervalEnds> {
                self.0.fetch_stored_ends(kind, id, version_id)
            }
            // `Reborrow` is `Sized`, so `&self` coerces to `&dyn` directly here —
            // overriding avoids the default rebuilding `Reborrow<Reborrow<..>>`.
            fn scoped(&self, f: &mut dyn FnMut(&dyn VersionSource)) {
                f(self);
            }
        }
        f(&Reborrow(self));
    }
}

/// A stored version's interval ends (micros; `None` == open), as returned by
/// [`VersionSource::fetch_stored_ends`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StoredIntervalEnds {
    /// Valid-time end.
    pub valid_to: Option<i64>,
    /// Transaction-time end.
    pub transaction_to: Option<i64>,
}

/// Derived state that differs from the sealed versions it is derived from, as
/// returned by [`VersionSource::check_derived_state`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedStateFault {
    /// Commit time (micros) of the version at fault, when there is one.
    pub commit_ts: Option<i64>,
    /// What differs, naming the entity.
    pub reason: String,
}

/// Outcome of a chain verification pass.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChainVerification {
    /// Whether the chain verified cleanly.
    pub passed: bool,
    /// Sequence number of the verified head (last checked record, or the
    /// genesis/anchor seq when nothing was checked).
    pub head_seq: u64,
    /// Hex digest of the verified head.
    pub head_digest_hex: String,
    /// The earliest sequence number that failed, if any (localizes tamper).
    pub earliest_broken_seq: Option<u64>,
    /// Human-readable reason for a failure.
    pub reason: Option<String>,
    /// Number of transactions actually checked.
    pub transactions_checked: u64,
}

impl ChainVerification {
    /// Turn a clean pass over `records` into a failure for state that no
    /// sealed leaf binds. The fault is placed at the first record sealed at or
    /// after `commit_ts`, or at the head.
    pub(super) fn failed_outside_leaves(
        self,
        records: &[ChainTxRecord],
        commit_ts: Option<i64>,
        reason: String,
    ) -> Self {
        let seq = commit_ts
            .and_then(|ts| records.iter().find(|r| r.commit_ts >= ts))
            .map_or(self.head_seq, |r| r.seq);
        ChainVerification {
            passed: false,
            earliest_broken_seq: Some(seq),
            reason: Some(reason),
            ..self
        }
    }

    fn broken(
        head_seq: u64,
        head_digest_hex: String,
        seq: u64,
        reason: impl Into<String>,
        checked: u64,
    ) -> Self {
        ChainVerification {
            passed: false,
            head_seq,
            head_digest_hex,
            earliest_broken_seq: Some(seq),
            reason: Some(reason.into()),
            transactions_checked: checked,
        }
    }
}

/// Full-chain verification: recompute every leaf from `src` and re-fold from
/// `genesis`, returning the earliest broken sequence number on tamper.
///
/// Routes through [`VersionSource::scoped`] so a lock-backed source (the live
/// historical store) holds its read lock **once** for the whole pass rather than
/// re-acquiring it per version (Issue #3351 task #2).
#[must_use]
pub fn verify_full(
    records: &[ChainTxRecord],
    src: &dyn VersionSource,
    genesis: &ChainHead,
) -> ChainVerification {
    let mut out: Option<ChainVerification> = None;
    src.scoped(&mut |s| out = Some(verify_full_inner(records, s, genesis)));
    out.expect("VersionSource::scoped must invoke its callback exactly once")
}

fn verify_full_inner(
    records: &[ChainTxRecord],
    src: &dyn VersionSource,
    genesis: &ChainHead,
) -> ChainVerification {
    // Fold in canonical commit-timestamp order (Issue #3351 finding 4); records
    // reach here already sorted, but sort a local copy defensively so the fold is
    // order-independent.
    let mut ordered: Vec<&ChainTxRecord> = records.iter().collect();
    ordered.sort_by(|a, b| {
        (a.commit_ts, a.commit_ts_logical, &a.leaves).cmp(&(
            b.commit_ts,
            b.commit_ts_logical,
            &b.leaves,
        ))
    });

    let mut prev = genesis.digest;
    let mut checked: u64 = 0;

    for rec in &ordered {
        // Recompute each leaf from the authoritative source.
        let mut recomputed_leaves = Vec::with_capacity(rec.entity_refs.len());
        for (at, (kind, id, vid)) in rec.entity_refs.iter().enumerate() {
            match src.fetch(*kind, *id, *vid) {
                Some(input) => {
                    let hash = genesis.hash_algorithm();
                    recomputed_leaves.push(match rec.leaves.get(at) {
                        Some(sealed) if leaf_matches(hash, &input, sealed) => *sealed,
                        _ => version_leaf(hash, &input),
                    });
                }
                None => {
                    return ChainVerification::broken(
                        rec.seq.saturating_sub(1),
                        super::canonical::to_hex(prev),
                        rec.seq,
                        format!("version {vid} for entity {id} not found in source"),
                        checked,
                    );
                }
            }
        }

        // The stored leaves must match what the source produces (localizes a
        // single-version tamper precisely).
        if recomputed_leaves != rec.leaves {
            return ChainVerification::broken(
                rec.seq.saturating_sub(1),
                super::canonical::to_hex(prev),
                rec.seq,
                "recomputed leaf(s) differ from sealed leaves".to_string(),
                checked,
            );
        }

        // Recompute the tx digest and fold; compare to the sealed digest.
        let txd = tx_digest(
            genesis.hash_algorithm(),
            rec.commit_ts,
            rec.commit_ts_logical,
            &recomputed_leaves,
        );
        let step = chain_step(&prev, &txd);
        if step != rec.digest {
            return ChainVerification::broken(
                rec.seq.saturating_sub(1),
                super::canonical::to_hex(prev),
                rec.seq,
                "recomputed chain digest differs from sealed digest".to_string(),
                checked,
            );
        }

        prev = rec.digest;
        checked += 1;
    }

    // Structural timeline-consistency check (Issue #3351 finding 2b). Runs after
    // the fold so a leaf/digest tamper is reported first.
    if let Some(broken) = check_timeline_consistency(&ordered, src) {
        return broken;
    }

    let head_seq = ordered.last().map(|r| r.seq).unwrap_or(genesis.seq);
    ChainVerification {
        passed: true,
        head_seq,
        head_digest_hex: super::canonical::to_hex(prev),
        earliest_broken_seq: None,
        reason: None,
        transactions_checked: checked,
    }
}

/// Per-entity bi-temporal timeline-consistency check (Issue #3351 finding 2b).
///
/// The leaf hash binds the interval **starts**, the tombstone flag, and — for
/// born-closed terminal versions — the valid-time **end** (see
/// `db::chain_source::normalize_immutable`), but a *live* version's ends are
/// mutated by later supersession and so are not directly hashable. This check
/// catches structural interval-END tampering that the leaf hash cannot:
///
/// **What it catches:** per entity, the versions ordered by transaction-time
/// start must have non-decreasing transaction starts and each version's own
/// interval must be well-formed (`valid_from <= valid_to`, `tx_from <= tx_to`).
/// A tombstone/retraction whose end was widened past a well-formedness bound, or
/// a version whose recorded transaction start was moved before an earlier one,
/// is flagged.
///
/// **What it does NOT catch:** it cannot, on its own, detect an interval-end
/// edit that keeps every per-version interval individually well-formed and does
/// not reorder transaction starts (e.g. extending a *terminal* retraction's
/// `valid_to` to a still-valid future point when nothing follows it) — that case
/// is covered instead by the leaf hash binding the born-closed terminal
/// `valid_to` (finding 2c). The two mechanisms are complementary.
fn check_timeline_consistency(
    ordered: &[&ChainTxRecord],
    src: &dyn VersionSource,
) -> Option<ChainVerification> {
    use std::collections::BTreeMap;

    // Collect (tx_from, valid_from, valid_to, tx_to) per entity from the source.
    struct Iv {
        seq: u64,
        valid_from: Option<i64>,
        valid_to: Option<i64>,
        tx_from: Option<i64>,
        tx_to: Option<i64>,
    }
    let mut by_entity: BTreeMap<(u8, u64), Vec<Iv>> = BTreeMap::new();
    for rec in ordered {
        for (kind, id, vid) in &rec.entity_refs {
            if let Some(input) = src.fetch(*kind, *id, *vid) {
                let stored = src.fetch_stored_ends(*kind, *id, *vid);
                by_entity.entry((kind.tag(), *id)).or_default().push(Iv {
                    seq: rec.seq,
                    valid_from: input.valid_from,
                    valid_to: stored.map_or(input.valid_to, |e| e.valid_to),
                    tx_from: input.transaction_from,
                    tx_to: stored.map_or(input.transaction_to, |e| e.transaction_to),
                });
            }
        }
    }

    for ivs in by_entity.values() {
        let mut prev_tx_from: Option<i64> = None;
        for iv in ivs {
            // Each version's own interval must be well-formed.
            if let (Some(vf), Some(vt)) = (iv.valid_from, iv.valid_to)
                && vt < vf
            {
                return Some(ChainVerification::broken(
                    iv.seq.saturating_sub(1),
                    String::new(),
                    iv.seq,
                    "timeline inconsistency: valid_to precedes valid_from".to_string(),
                    0,
                ));
            }
            if let (Some(tf), Some(tt)) = (iv.tx_from, iv.tx_to)
                && tt < tf
            {
                return Some(ChainVerification::broken(
                    iv.seq.saturating_sub(1),
                    String::new(),
                    iv.seq,
                    "timeline inconsistency: transaction_to precedes transaction_from".to_string(),
                    0,
                ));
            }
            // Transaction starts are monotonic in fold order for one entity.
            if let (Some(prev), Some(cur)) = (prev_tx_from, iv.tx_from)
                && cur < prev
            {
                return Some(ChainVerification::broken(
                    iv.seq.saturating_sub(1),
                    String::new(),
                    iv.seq,
                    "timeline inconsistency: transaction start regressed for entity".to_string(),
                    0,
                ));
            }
            prev_tx_from = iv.tx_from.or(prev_tx_from);
        }
    }
    None
}

/// Maps an entity identity to every `(record index, leaf position, version id)`
/// where it appears — enabling entity-scoped verification without a full scan.
#[derive(Debug, Default)]
pub struct EntityIndex {
    inner: HashMap<(EntityKind, u64), Vec<EntityOccurrence>>,
}

#[derive(Debug, Clone, Copy)]
struct EntityOccurrence {
    record_idx: usize,
    leaf_pos: usize,
    version_id: u64,
}

impl EntityIndex {
    /// Build the index by scanning the records once (the only full pass; later
    /// entity verifications reuse it).
    #[must_use]
    pub fn build(records: &[ChainTxRecord]) -> Self {
        let mut inner: HashMap<(EntityKind, u64), Vec<EntityOccurrence>> = HashMap::new();
        for (record_idx, rec) in records.iter().enumerate() {
            for (leaf_pos, (kind, id, version_id)) in rec.entity_refs.iter().enumerate() {
                inner
                    .entry((*kind, *id))
                    .or_default()
                    .push(EntityOccurrence {
                        record_idx,
                        leaf_pos,
                        version_id: *version_id,
                    });
            }
        }
        EntityIndex { inner }
    }

    /// Extend the index with one newly-appended record at `record_idx`, keeping
    /// a running index in lockstep with the sealed log (Issue #3351 engine).
    /// `record_idx` must be the record's position in the `records` slice a later
    /// [`verify_entity`] will be called against.
    pub fn push_record(&mut self, record_idx: usize, record: &ChainTxRecord) {
        for (leaf_pos, (kind, id, version_id)) in record.entity_refs.iter().enumerate() {
            self.inner
                .entry((*kind, *id))
                .or_default()
                .push(EntityOccurrence {
                    record_idx,
                    leaf_pos,
                    version_id: *version_id,
                });
        }
    }

    /// Index into the sealed `records` of the transaction that sealed
    /// `(kind, id)` at `version_id`, or `None` if that version is not sealed.
    ///
    /// O(versions of the entity). Used to say whether one specific fact
    /// version is bound into the chain (premise attestation).
    #[must_use]
    pub fn sealed_record(&self, kind: EntityKind, id: u64, version_id: u64) -> Option<usize> {
        self.inner
            .get(&(kind, id))?
            .iter()
            .find(|occ| occ.version_id == version_id)
            .map(|occ| occ.record_idx)
    }
}

/// Entity-scoped verification: recompute only `entity`'s leaves via `src` and
/// confirm, for each touching record, that the sealed leaf matches and the
/// record's own digest folds consistently from its (stored) predecessor.
///
/// No full scan of the chain — only the records that reference `entity`.
///
/// Like [`verify_full`], routes through [`VersionSource::scoped`] so the live
/// historical store is locked once for the (already entity-scoped) pass.
#[must_use]
pub fn verify_entity(
    records: &[ChainTxRecord],
    index: &EntityIndex,
    entity: (EntityKind, u64),
    genesis: &ChainHead,
    src: &dyn VersionSource,
) -> ChainVerification {
    let mut out: Option<ChainVerification> = None;
    src.scoped(&mut |s| out = Some(verify_entity_inner(records, index, entity, genesis, s)));
    out.expect("VersionSource::scoped must invoke its callback exactly once")
}

fn verify_entity_inner(
    records: &[ChainTxRecord],
    index: &EntityIndex,
    entity: (EntityKind, u64),
    genesis: &ChainHead,
    src: &dyn VersionSource,
) -> ChainVerification {
    let occurrences = match index.inner.get(&entity) {
        Some(o) => o,
        None => {
            // Entity absent from the chain: trivially consistent (nothing to check).
            let head_seq = records.last().map(|r| r.seq).unwrap_or(genesis.seq);
            return ChainVerification {
                passed: true,
                head_seq,
                head_digest_hex: String::new(),
                earliest_broken_seq: None,
                reason: Some("entity not present in chain".to_string()),
                transactions_checked: 0,
            };
        }
    };

    let mut checked: u64 = 0;
    for occ in occurrences {
        let rec = &records[occ.record_idx];

        // Recompute just this entity's leaf.
        let input = match src.fetch(entity.0, entity.1, occ.version_id) {
            Some(i) => i,
            None => {
                return ChainVerification::broken(
                    rec.seq.saturating_sub(1),
                    String::new(),
                    rec.seq,
                    format!("version {} not found in source", occ.version_id),
                    checked,
                );
            }
        };
        if !leaf_matches(genesis.hash_algorithm(), &input, &rec.leaves[occ.leaf_pos]) {
            return ChainVerification::broken(
                rec.seq.saturating_sub(1),
                String::new(),
                rec.seq,
                "entity leaf differs from sealed leaf".to_string(),
                checked,
            );
        }

        // Confirm the record's digest folds from its stored predecessor. This is
        // a local check using neighbor digests, not a full re-fold.
        let prev = if occ.record_idx == 0 {
            genesis.digest
        } else {
            records[occ.record_idx - 1].digest
        };
        let txd = tx_digest(
            genesis.hash_algorithm(),
            rec.commit_ts,
            rec.commit_ts_logical,
            &rec.leaves,
        );
        if chain_step(&prev, &txd) != rec.digest {
            return ChainVerification::broken(
                rec.seq.saturating_sub(1),
                String::new(),
                rec.seq,
                "record digest inconsistent with stored predecessor".to_string(),
                checked,
            );
        }
        checked += 1;
    }

    let head_seq = records.last().map(|r| r.seq).unwrap_or(genesis.seq);
    ChainVerification {
        passed: true,
        head_seq,
        head_digest_hex: super::canonical::to_hex(
            records.last().map(|r| r.digest).unwrap_or(genesis.digest),
        ),
        earliest_broken_seq: None,
        reason: None,
        transactions_checked: checked,
    }
}

/// Prove the current chain append-only-extends a previously exported anchor
/// (Issue #3351 finding 3).
///
/// # Why this RE-FOLDS instead of trusting the stored digest
///
/// A prior version merely looked up the record at `anchor.seq` and compared its
/// stored `digest` field to `anchor.digest`. That is forgeable: an attacker who
/// knows the (offsite) anchor digest can fabricate a `chain.log` that simply
/// carries `anchor.digest` in the `digest` field of the record at `anchor.seq`
/// while every leaf/fold underneath is bogus — and it would pass. Instead this
/// **recomputes the chain from genesis** up to `anchor.seq`: it re-folds each
/// record's `tx_digest`/`chain_step` from the sealed leaves, requires the
/// recomputed digest at `anchor.seq` to equal `anchor.digest`, and requires the
/// chain's own genesis digest to equal the anchor's `genesis_digest`. Only then
/// is the equality trustworthy. It then confirms the current chain extends that
/// verified prefix (no fork past the anchor).
///
/// Note this re-folds the log's own leaves (proving the log is internally sound
/// and genuinely descends from the anchored genesis); it does not re-fetch
/// version content — pair with [`verify_full`] for on-disk version tamper.
#[must_use]
pub fn verify_against_anchor(
    records: &[ChainTxRecord],
    genesis: &ChainHead,
    anchor: &ChainHead,
) -> ChainVerification {
    // Fold in canonical order (defensive; records arrive sorted).
    let mut ordered: Vec<&ChainTxRecord> = records.iter().collect();
    ordered.sort_by(|a, b| {
        (a.commit_ts, a.commit_ts_logical, &a.leaves).cmp(&(
            b.commit_ts,
            b.commit_ts_logical,
            &b.leaves,
        ))
    });

    let head_seq = ordered.last().map(|r| r.seq).unwrap_or(0);
    let head_digest_hex =
        super::canonical::to_hex(ordered.last().map(|r| r.digest).unwrap_or(anchor.digest));

    // The anchor must descend from the same genesis this chain was seeded with;
    // otherwise the comparison below would be against an unrelated chain.
    if anchor.genesis_digest != genesis.genesis_digest {
        return ChainVerification::broken(
            head_seq,
            head_digest_hex,
            anchor.seq,
            "anchor genesis digest does not match this chain's genesis (unrelated chain)"
                .to_string(),
            0,
        );
    }

    // Re-fold from genesis, checking each record's stored digest against the
    // recomputed fold, and capture the recomputed digest at `anchor.seq`.
    let mut prev = genesis.digest;
    let mut recomputed_at_anchor: Option<super::canonical::ChainDigest> = None;
    let mut checked: u64 = 0;
    for rec in &ordered {
        let txd = tx_digest(
            genesis.hash_algorithm(),
            rec.commit_ts,
            rec.commit_ts_logical,
            &rec.leaves,
        );
        let step = chain_step(&prev, &txd);
        if step != rec.digest {
            // The log is internally inconsistent — a forged/tampered record.
            return ChainVerification::broken(
                rec.seq.saturating_sub(1),
                super::canonical::to_hex(prev),
                rec.seq,
                "recomputed chain digest differs from stored digest (forged/tampered log)"
                    .to_string(),
                checked,
            );
        }
        if rec.seq == anchor.seq {
            recomputed_at_anchor = Some(step);
        }
        prev = rec.digest;
        checked += 1;
        if rec.seq == anchor.seq {
            // We have re-folded the whole prefix up to the anchor; stop verifying
            // the prefix (records beyond it are the extension).
            break;
        }
    }

    // A genesis anchor (seq 0) is extended by any chain that shares its genesis
    // (already checked above).
    if anchor.seq == 0 {
        return ChainVerification {
            passed: true,
            head_seq,
            head_digest_hex,
            earliest_broken_seq: None,
            reason: None,
            transactions_checked: checked,
        };
    }

    match recomputed_at_anchor {
        None => ChainVerification::broken(
            head_seq,
            head_digest_hex,
            anchor.seq,
            format!(
                "chain truncated: no record at anchor seq {} (rollback)",
                anchor.seq
            ),
            checked,
        ),
        Some(d) if d == anchor.digest => ChainVerification {
            passed: true,
            head_seq,
            head_digest_hex,
            earliest_broken_seq: None,
            reason: None,
            transactions_checked: checked,
        },
        Some(_) => ChainVerification::broken(
            head_seq,
            head_digest_hex,
            anchor.seq,
            format!(
                "chain diverged: recomputed digest at seq {} differs from anchor (fork)",
                anchor.seq
            ),
            checked,
        ),
    }
}

#[cfg(test)]
mod tests;
