//! Point-in-time restore (PITR) to a transaction-time coordinate (Issue #3374).
//!
//! Backup/restore (#3217) recovers a database to the exact moment a `.albk`
//! backup was taken. PITR extends that to *any* transaction-time coordinate in
//! between: given a base `.albk` backup **plus an archived WAL chain**, it
//! materializes a fresh database whose recorded history ends exactly at an
//! operator-chosen target (a timestamp or an LSN).
//!
//! The mechanism is a bounded, deterministic replay over the same
//! crash-recovery machinery used at startup:
//!
//! 1. materialize the base snapshot (state at `source_lsn`);
//! 2. read the archived WAL from `source_lsn` (inclusive);
//! 3. keep only the prefix of **whole transaction bands** committed
//!    at-or-before the target (never a partial band — see [`filter_bands`]);
//! 4. replay that prefix into the restored storage, mirroring the startup
//!    differential-replay start-LSN and finalization semantics;
//! 5. persist the target state so a subsequent reopen loads it.
//!
//! Inputs (the `.albk` and the WAL archive) are **read-only**: PITR never
//! mutates them.
//!
//! # Tie-breaking
//!
//! A target falling between two transactions resolves **inclusively at-or-before**
//! the coordinate: every transaction committed at-or-before the target is
//! present, every transaction after it is absent.
//!
//! # Interner vocabulary guard (version-aware since WAL v13)
//!
//! Node/edge **labels** and **property keys** are interned; property *values*
//! are self-contained. The base backup carries the interner as of `source_lsn`.
//! How a WAL segment records those labels/keys — and thus whether the guard is
//! needed at all — depends on the segment's WAL version (Issue #3506, #3745):
//!
//! - **WAL v13+ (the common case):** segments store label / property-key
//!   **strings inline** and re-intern them to LIVE global-interner ids on read.
//!   Those ids are self-describing and always resolve, regardless of a foreign
//!   backup's file-space interner layout, so a post-backup transaction that
//!   introduces a **brand-new label or property key** restores **correctly**.
//!   The guard is therefore **skipped** for an all-v13 archive — range-checking
//!   a live re-interned id against the backup's file-space string count is an
//!   id-space mismatch that would false-reject a perfectly recoverable restore.
//!
//! - **Legacy WAL ≤v12:** segments store labels/keys as raw `u32` file-space
//!   interner ids (`InternedString::from_raw`, with NO re-intern). A post-backup
//!   id `>= K` (where `K` is the restored interner's string count) references a
//!   string the base snapshot does not carry. Replaying it verbatim is **silent
//!   data corruption**, not a mere failed lookup: the id first dangles, then —
//!   because the restored interner's `next_id` equals `K` — the first
//!   genuinely-new string a later write interns collides with the dangling id,
//!   so a replayed node/edge is **mislabeled** (e.g. "Manager" becomes the
//!   user's new "Department") or its property silently dropped.
//!
//! PITR is **fail-closed** for the legacy case: when any ≤v12 raw-label segment
//! is present in the archive, it scans the included band prefix and
//! constraint-declaration slice for any interner id that references a string the
//! base snapshot does not contain and, if found, refuses with
//! [`BackupError::WindowCrossesVocabularyChange`](crate::storage::backup::BackupError::WindowCrossesVocabularyChange)
//! (mapped to `FAILED_PRECONDITION` at the MCP boundary) **before materializing
//! anything** — converting silent mislabeling/dropping into a clean, honest
//! error. To recover a legacy window, keep the label/key vocabulary stable
//! across it, take a fresh base backup that includes the new vocabulary, or
//! target a coordinate before the change.
//!
//! The read-boundary signal that distinguishes the two eras is
//! [`read_entries_from_dir_with_options_reporting_raw_labels`](crate::storage::wal::segment_reader::read_entries_from_dir_with_options_reporting_raw_labels)
//! (Issue #3745); the inline rationale at the guard site in
//! [`AletheiaDB::restore_to_data_dir_at`] documents the gating in full.

use std::path::{Path, PathBuf};

#[cfg(feature = "serde")]
use serde::Serialize;

use crate::core::constraint::UniqueConstraintDescriptor;
use crate::core::error::{Error, Result};
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::temporal::Timestamp;
use crate::db::AletheiaDB;
use crate::storage::backup::{BackupError, check_target_empty, materialize_to_dir, read_artifact};
use crate::storage::wal::segment_reader::{
    carries_string_labels, read_entries_from_dir_with_options,
    read_entries_from_dir_with_options_reporting_raw_labels,
};
use crate::storage::wal::{LSN, WalEntry, WalOperation};

/// A PITR stop target: an absolute transaction-time coordinate.
///
/// Valid time is deliberately **not** a PITR target — physical restore targets
/// transaction time only (valid time is a query dimension; see the issue's
/// out-of-scope note).
#[derive(Debug, Clone, Copy)]
pub enum PitrTarget {
    /// Stop at-or-before a transaction-time commit timestamp.
    AsOf(Timestamp),
    /// Stop at-or-before a WAL LSN.
    Lsn(u64),
}

/// A bi-coordinate (LSN + transaction time) describing a PITR stop point or a
/// window bound. Serde-serializable for `--dry-run` JSON output.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct PitrCoord {
    /// The WAL LSN of the coordinate.
    pub lsn: u64,
    /// The transaction-time coordinate, microseconds since the Unix epoch.
    pub timestamp_micros: i64,
    /// The transaction-time coordinate as an RFC 3339 string (UTC, `Z`).
    pub timestamp_rfc3339: String,
}

impl PitrCoord {
    fn new(lsn: u64, ts: Timestamp) -> Self {
        let micros = ts.wallclock();
        let rfc = chrono::DateTime::<chrono::Utc>::from_timestamp_micros(micros)
            .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
            .unwrap_or_else(|| micros.to_string());
        Self {
            lsn,
            timestamp_micros: micros,
            timestamp_rfc3339: rfc,
        }
    }

    fn describe(&self) -> String {
        format!("lsn={} / {}", self.lsn, self.timestamp_rfc3339)
    }
}

/// The plan a `--dry-run` PITR inspection produces without materializing or
/// opening anything: the achievable window plus, for a given target, the
/// resolved stop coordinate and applied/discarded transaction counts.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct PitrPlan {
    /// The earliest reachable coordinate (the base backup). PITR cannot stop
    /// before this.
    pub earliest: PitrCoord,
    /// The latest reachable coordinate (the archived WAL tail): the last
    /// transaction or unique-constraint change.
    pub latest: PitrCoord,
    /// The coordinate replay would stop at for the given target, or `None`
    /// when no target was supplied or the target resolves to base-only.
    pub resolved_stop: Option<PitrCoord>,
    /// Number of post-backup transactions that would be applied.
    pub transactions_applied: u64,
    /// Number of post-backup transactions that would be discarded (the blast
    /// radius of the rollback).
    pub transactions_discarded: u64,
}

/// Result of [`filter_bands`]: the flattened band prefix plus stats.
struct FilteredBands {
    /// The LSN-ordered WAL entries of every included whole band (data ops with
    /// their `BeginTx`/`CommitTx` markers preserved, plus control ops).
    entries: Vec<WalEntry>,
    /// Number of included transaction bands.
    applied: u64,
    /// Number of complete transaction bands excluded (after the target).
    discarded: u64,
    /// The coordinate of the last included transaction or constraint change,
    /// if any.
    resolved_stop: Option<PitrCoord>,
}

/// Whether the raw interner id `raw` names a string the base backup carries.
///
/// An id past the end of the table is missing, and so is a position that the
/// backup emptied: a backup keeps only the strings its own data references
/// (`capture_interner_data` in `src/storage/backup.rs`), and no label or
/// property key is the empty string.
fn is_unresolved(raw: u32, base: &[String]) -> bool {
    base.get(raw as usize).is_none_or(String::is_empty)
}

/// Scan a WAL operation's **label / property-key** positions for the first
/// interner id that references a string the base backup's interner `base`
/// does not carry ([`is_unresolved`]). Property *values* are self-contained
/// (never interned) and are deliberately excluded.
///
/// A `Some` result means this operation would replay a dangling id and silently
/// mislabel/drop data (see the module-level vocabulary guard); `None` means every
/// id it references resolves against the base interner.
fn first_out_of_range_id(op: &WalOperation, base: &[String]) -> Option<u32> {
    let check = |id: crate::core::interning::InternedString| -> Option<u32> {
        let raw = id.as_u32();
        is_unresolved(raw, base).then_some(raw)
    };
    let check_keys = |properties: &crate::core::property::PropertyMap| -> Option<u32> {
        properties
            .keys()
            .map(|k| k.as_u32())
            .find(|&raw| is_unresolved(raw, base))
    };
    match op {
        // Create/update of nodes and edges all carry a `label` and a
        // `properties` map whose KEYS are interned (values are inline).
        WalOperation::CreateNode {
            label, properties, ..
        }
        | WalOperation::UpdateNode {
            label, properties, ..
        }
        | WalOperation::CreateEdge {
            label, properties, ..
        }
        | WalOperation::UpdateEdge {
            label, properties, ..
        } => check(*label).or_else(|| check_keys(properties)),
        // Constraint declarations reference an interned label + property key.
        WalOperation::DeclareUniqueConstraint { label, property }
        | WalOperation::DropUniqueConstraint { label, property } => {
            check(*label).or_else(|| check(*property))
        }
        // Deletes/retracts carry only ids/timestamps; control/framing markers
        // carry no vocabulary.
        _ => None,
    }
}

/// Return the first interner id, across all `entries`, that references a string
/// the base backup's interner `base` does not carry, or `None` if the whole
/// stream resolves against the base vocabulary.
fn first_unresolved_interned_id<'a>(
    entries: impl IntoIterator<Item = &'a WalEntry>,
    base: &[String],
) -> Option<u32> {
    entries
        .into_iter()
        .find_map(|e| first_out_of_range_id(&e.operation, base))
}

/// Whether a replay-window entry must be range-checked by the vocabulary-drift
/// guard (Issue #3745).
///
/// An entry is checked **unless it is KNOWN to carry inline string labels** — a
/// v13+ (`carries_string_labels`) segment whose label / property-key ids were
/// re-interned to LIVE global-interner ids on read and are therefore always
/// resolvable regardless of the foreign backup's file-space layout. Only such an
/// entry is skipped.
///
/// This is deliberately **fail-closed on uncertainty**: an entry whose
/// `segment_version` is `None`/unknown is treated as raw-labeled and IS
/// range-checked. Every entry decoded from disk is stamped `Some(payload_version)`
/// at the single decode site (Issue #3746), so no `None`-bearing entry reaches
/// this guard today — but for a data-corruption guard the correct polarity on the
/// impossible case is to check (refuse dangling ids), never to skip: a future
/// code path that ever surfaces an unstamped raw entry must not be able to
/// silently bypass the range check. `Some(v)` with `v < 13` is likewise checked.
pub(crate) fn entry_needs_vocab_check(e: &WalEntry) -> bool {
    !e.segment_version.is_some_and(carries_string_labels)
}

/// Is this a data-bearing operation (as opposed to a control/framing marker)?
fn is_data_op(op: &WalOperation) -> bool {
    matches!(
        op,
        WalOperation::CreateNode { .. }
            | WalOperation::CreateEdge { .. }
            | WalOperation::UpdateNode { .. }
            | WalOperation::UpdateEdge { .. }
            | WalOperation::DeleteNode { .. }
            | WalOperation::DeleteEdge { .. }
            | WalOperation::RetractNode { .. }
            | WalOperation::RetractEdge { .. }
    )
}

/// Is this a unique-constraint declaration or drop?
///
/// Such a record commits by itself, outside a transaction band, and changes
/// what the restored database enforces. So it is a stop coordinate.
fn is_constraint_op(op: &WalOperation) -> bool {
    matches!(
        op,
        WalOperation::DeclareUniqueConstraint { .. } | WalOperation::DropUniqueConstraint { .. }
    )
}

/// A parsed transaction band: the atomic unit PITR includes or excludes.
struct Band {
    entries: Vec<WalEntry>,
    /// The band's stop coordinate (its `CommitTx`, or a legacy/raw op's own).
    stop_lsn: LSN,
    stop_ts: Timestamp,
    /// Whether the band represents a data transaction (counted in stats) as
    /// opposed to a self-committing control op (constraint/checkpoint).
    is_transaction: bool,
    /// Whether the band is a complete, durable transaction. Incomplete
    /// (torn-tail) bands are excluded from replay and never counted.
    complete: bool,
}

impl Band {
    /// Whether this band is a complete, post-backup transaction counted in the
    /// applied/discarded stats: a durable data transaction whose commit LSN is
    /// at or above the base backup's replay floor (bands fully below
    /// `source_lsn` already live in the base snapshot).
    fn is_post_backup_transaction(&self, source_lsn: u64) -> bool {
        self.complete && self.is_transaction && self.stop_lsn.0 >= source_lsn
    }
}

/// Group an LSN-sorted WAL entry stream into whole transaction bands.
///
/// A framed `[BeginTx .. CommitTx]` frame is one band stamped with the
/// `CommitTx` coordinate; a legacy (`!framed`) entry or a framed raw/control op
/// is a singleton band stamped with its own coordinate. A `BeginTx` with no
/// matching `CommitTx` (crash tail) yields a single `complete = false` band.
fn parse_bands(entries: Vec<WalEntry>) -> Vec<Band> {
    /// Flush a still-open frame as an INCOMPLETE (torn) band, draining `open`.
    fn flush_incomplete(open: &mut Vec<WalEntry>, bands: &mut Vec<Band>) {
        if let Some(last) = open.last() {
            let (stop_lsn, stop_ts) = (last.lsn, last.timestamp);
            bands.push(Band {
                stop_lsn,
                stop_ts,
                is_transaction: true,
                complete: false,
                entries: std::mem::take(open),
            });
        }
    }

    // Issue #3799: a failed commit's band never replays and is never counted,
    // even when its abort record lies past the target.
    let entries = crate::storage::recovery::drop_aborted_frames(entries);

    let mut bands: Vec<Band> = Vec::new();
    let mut open: Vec<WalEntry> = Vec::new();
    let mut open_active = false;

    for entry in entries {
        if !entry.framed {
            // Legacy / non-transactional entry: apply as a singleton band.
            if open_active {
                flush_incomplete(&mut open, &mut bands);
                open_active = false;
            }
            let is_tx = is_data_op(&entry.operation);
            bands.push(Band {
                stop_lsn: entry.lsn,
                stop_ts: entry.timestamp,
                is_transaction: is_tx,
                complete: true,
                entries: vec![entry],
            });
            continue;
        }

        match &entry.operation {
            WalOperation::BeginTx { .. } => {
                if open_active {
                    flush_incomplete(&mut open, &mut bands);
                }
                open_active = true;
                open.push(entry);
            }
            WalOperation::CommitTx {
                commit_timestamp, ..
            } => {
                if open_active {
                    let stop_lsn = entry.lsn;
                    let stop_ts = *commit_timestamp;
                    open.push(entry);
                    bands.push(Band {
                        stop_lsn,
                        stop_ts,
                        is_transaction: true,
                        complete: true,
                        entries: std::mem::take(&mut open),
                    });
                    open_active = false;
                }
                // A stray CommitTx with no open frame is a benign skip (its
                // BeginTx lies below the read floor) — drop it.
            }
            WalOperation::Checkpoint { .. }
            | WalOperation::DeclareUniqueConstraint { .. }
            | WalOperation::DropUniqueConstraint { .. } => {
                if open_active {
                    flush_incomplete(&mut open, &mut bands);
                    open_active = false;
                }
                bands.push(Band {
                    stop_lsn: entry.lsn,
                    stop_ts: entry.timestamp,
                    is_transaction: false,
                    complete: true,
                    entries: vec![entry],
                });
            }
            _ => {
                // A framed data op.
                if open_active {
                    open.push(entry);
                } else {
                    // Raw framed append with no open frame (test/tooling path):
                    // treat as a singleton transaction band.
                    bands.push(Band {
                        stop_lsn: entry.lsn,
                        stop_ts: entry.timestamp,
                        is_transaction: true,
                        complete: true,
                        entries: vec![entry],
                    });
                }
            }
        }
    }

    // Any still-open frame at end-of-stream is an uncommitted crash tail.
    if open_active {
        flush_incomplete(&mut open, &mut bands);
    }

    bands
}

/// Whether a band's stop coordinate is at-or-before the target.
fn band_within(band: &Band, target: &PitrTarget) -> bool {
    match target {
        PitrTarget::AsOf(t) => band.stop_ts <= *t,
        PitrTarget::Lsn(n) => band.stop_lsn.0 <= *n,
    }
}

/// Filter an LSN-sorted **full** WAL entry stream (from `LSN::initial()`, not a
/// floor-cut read) to the prefix of whole transaction bands committed
/// at-or-before `target` (inclusive tie-break), restricted to bands at or above
/// the base backup's replay floor `source_lsn`.
///
/// Parsing whole bands from the full stream, rather than from a read that starts
/// at `LSN(source_lsn)`, structurally eliminates **band-straddle** (Issue #3374,
/// F5): if `source_lsn` ever lands INSIDE a `[BeginTx .. CommitTx]` frame, that
/// frame is still parsed as one whole band — stamped with its authoritative
/// `CommitTx` coordinate — and is either wholly included or wholly excluded,
/// never split into mis-timed singleton data ops. A band whose commit LSN is
/// below `source_lsn` is already captured by the base snapshot and is skipped
/// (differential replay). The straddling band's sub-`source_lsn` data ops are
/// re-touched on replay, which is safe under the #3419 idempotent
/// re-application guards.
///
/// Never includes a partial band; drops an incomplete trailing band (torn
/// tail); returns the flattened prefix (markers preserved for replay), the
/// applied/discarded transaction counts (relative to post-`source_lsn`
/// transactions), and the resolved stop coordinate.
fn filter_bands(entries: Vec<WalEntry>, target: &PitrTarget, source_lsn: u64) -> FilteredBands {
    let bands = parse_bands(entries);

    // Post-backup transaction bands are those whose commit LSN is at or above
    // the replay floor; bands fully below `source_lsn` live in the base snapshot
    // and are neither replayed nor counted.
    let total_transactions = bands
        .iter()
        .filter(|b| b.is_post_backup_transaction(source_lsn))
        .count() as u64;

    let mut out: Vec<WalEntry> = Vec::new();
    let mut applied: u64 = 0;
    let mut resolved_stop: Option<PitrCoord> = None;
    let mut stopped = false;

    for band in bands {
        if !band.complete {
            continue; // torn tail: excluded, never counted
        }
        if band.stop_lsn.0 < source_lsn {
            continue; // already in the base snapshot (differential replay floor)
        }
        if stopped {
            continue; // prefix already closed; remaining bands are discarded
        }
        if band_within(&band, target) {
            let coord = PitrCoord::new(band.stop_lsn.0, band.stop_ts);
            if band.is_transaction {
                applied += 1;
            }
            // A constraint change is a stop too, so that a restore to the
            // reported coordinate keeps it (Issue #4192).
            if band.is_transaction || band.entries.iter().any(|e| is_constraint_op(&e.operation)) {
                resolved_stop = Some(coord);
            }
            out.extend(band.entries);
        } else {
            // Monotonicity assumption (F6): the stream is LSN-sorted, and the
            // WAL's HLC <-> LSN contract makes commit timestamps monotonic with
            // commit LSN — a later-committing transaction has BOTH a strictly
            // greater `CommitTx` LSN and a strictly greater commit timestamp.
            // So once a band's stop coordinate exceeds the target, every later
            // band's does too: closing the prefix at the first out-of-range band
            // is correct for an `AsOf` (timestamp) target exactly as it is for an
            // `Lsn` target. If that contract were ever violated, a later band
            // committing at a smaller timestamp could be wrongly included; the
            // WAL write path upholds it.
            stopped = true;
        }
    }

    FilteredBands {
        entries: out,
        applied,
        discarded: total_transactions.saturating_sub(applied),
        resolved_stop,
    }
}

/// The achievable PITR window derived from the base backup + archived WAL.
struct PitrWindow {
    /// The base backup coordinate (the earliest reachable LSN).
    source_lsn: u64,
    /// Max commit timestamp of any transaction already in the base
    /// (`lsn < source_lsn`); `None` if the base is empty.
    base_ts: Option<Timestamp>,
    /// The LSN of the latest reachable transaction or constraint change.
    latest_lsn: u64,
    /// The timestamp of the latest reachable transaction or constraint change.
    latest_ts: Timestamp,
}

impl PitrWindow {
    fn earliest_coord(&self) -> PitrCoord {
        PitrCoord::new(
            self.source_lsn,
            self.base_ts.unwrap_or_else(|| Timestamp::from(0)),
        )
    }

    fn latest_coord(&self) -> PitrCoord {
        PitrCoord::new(self.latest_lsn, self.latest_ts)
    }

    /// Reject a target that lies **outside** the achievable window — below the
    /// base backup (unreachable from base + forward replay) or above the archived
    /// WAL tail (Issue #3374, F2). An explicit target above the tail is an error,
    /// not a silent full replay; a caller who wants "restore to the tail" passes
    /// no target (`--latest`), which resolves to the latest coordinate — see
    /// [`AletheiaDB::restore_to_data_dir_at`].
    fn validate(&self, target: &PitrTarget) -> Result<()> {
        let below = match target {
            PitrTarget::Lsn(n) => *n < self.source_lsn,
            PitrTarget::AsOf(t) => self.base_ts.is_some_and(|bt| *t < bt),
        };
        let above = match target {
            PitrTarget::Lsn(n) => *n > self.latest_lsn,
            PitrTarget::AsOf(t) => *t > self.latest_ts,
        };
        if below || above {
            let requested = match target {
                PitrTarget::Lsn(n) => format!("lsn={n}"),
                PitrTarget::AsOf(t) => PitrCoord::new(0, *t).timestamp_rfc3339,
            };
            return Err(Error::Backup(BackupError::TargetOutsideWindow {
                requested,
                earliest: self.earliest_coord().describe(),
                latest: self.latest_coord().describe(),
            }));
        }
        Ok(())
    }
}

/// Compute the achievable window by scanning the full archive once.
fn compute_window(all: &[WalEntry], source_lsn: u64) -> PitrWindow {
    let mut base_ts: Option<Timestamp> = None;
    let mut latest_lsn = source_lsn;
    let mut latest_ts = Timestamp::from(0);
    let mut have_latest = false;
    // Issue #3799: skip the commit coordinate of an aborted band.
    let aborted = crate::storage::recovery::aborted_band_keys(all);
    let mut open_band: Option<(LSN, u64)> = None;

    for e in all {
        match e.operation {
            WalOperation::BeginTx { tx_id } if e.framed => open_band = Some((e.lsn, tx_id)),
            WalOperation::CommitTx { .. } => {
                if open_band.take().is_some_and(|key| aborted.contains(&key)) {
                    continue;
                }
            }
            WalOperation::AbortTx { .. }
            | WalOperation::Checkpoint { .. }
            | WalOperation::DeclareUniqueConstraint { .. }
            | WalOperation::DropUniqueConstraint { .. } => open_band = None,
            _ if !e.framed => open_band = None,
            _ => {}
        }
        // A transaction's commit coordinate: the framed `CommitTx`, or a legacy
        // (unframed) data op's own coordinate. Control ops and framed data ops
        // (accounted by their `CommitTx`) are skipped to avoid double counting.
        let coord = match &e.operation {
            WalOperation::CommitTx {
                commit_timestamp, ..
            } => Some((e.lsn.0, *commit_timestamp)),
            op if is_data_op(op) && !e.framed => Some((e.lsn.0, e.timestamp)),
            _ => None,
        };
        if let Some((lsn, ts)) = coord {
            if lsn < source_lsn {
                base_ts = Some(base_ts.map_or(ts, |b| b.max(ts)));
            }
            if !have_latest || lsn > latest_lsn {
                latest_lsn = lsn;
                latest_ts = latest_ts.max(ts);
                have_latest = true;
            }
        }
        // A constraint change after the last commit extends the window, or a
        // restore to the tail loses it (Issue #4192). One below the replay
        // floor does not: the window never ends before the base backup.
        if is_constraint_op(&e.operation) && e.lsn.0 >= source_lsn {
            latest_lsn = latest_lsn.max(e.lsn.0);
            latest_ts = latest_ts.max(e.timestamp);
            have_latest = true;
        }
    }

    if !have_latest {
        latest_lsn = source_lsn;
        latest_ts = base_ts.unwrap_or_else(|| Timestamp::from(0));
    }

    PitrWindow {
        source_lsn,
        base_ts,
        latest_lsn,
        latest_ts,
    }
}

/// Count complete post-backup transaction bands in a full stream (for the
/// no-target dry-run / to-latest full replay). Bands whose commit LSN is below
/// `source_lsn` live in the base snapshot and are not counted.
fn count_transactions(entries: &[WalEntry], source_lsn: u64) -> u64 {
    parse_bands(entries.to_vec())
        .iter()
        .filter(|b| b.is_post_backup_transaction(source_lsn))
        .count() as u64
}

/// Whether a raw entry's own coordinate is at-or-before the target (used to
/// scope constraint declarations, which are self-committing control ops).
fn entry_at_or_before(entry: &WalEntry, target: &PitrTarget) -> bool {
    match target {
        PitrTarget::AsOf(t) => entry.timestamp <= *t,
        PitrTarget::Lsn(n) => entry.lsn.0 <= *n,
    }
}

/// Removes directories when dropped, unless [`disarm`](Self::disarm)ed.
///
/// A drop runs on an early return and on a panic, so a restore that fails
/// either way leaves a target that a retry accepts.
struct RemoveOnFailure {
    dirs: Vec<PathBuf>,
}

impl RemoveOnFailure {
    fn new(dirs: Vec<PathBuf>) -> Self {
        Self { dirs }
    }

    /// Keep the directories: the restore succeeded.
    fn disarm(mut self) {
        self.dirs.clear();
    }
}

impl Drop for RemoveOnFailure {
    fn drop(&mut self) {
        for dir in &self.dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl AletheiaDB {
    /// Restore a base `.albk` backup plus its archived WAL chain to an exact
    /// transaction-time coordinate, producing a fresh durable database at
    /// `data_dir` whose recorded history ends at `target` (Issue #3374).
    ///
    /// Every transaction committed at-or-before `target` is present with full
    /// bi-temporal fidelity; every transaction after it is absent. Constraints
    /// (#3218) and provenance (#3224) are re-established at the target.
    ///
    /// Inputs are **read-only**: neither `albk` nor `wal_archive` is mutated.
    /// The target directory must be empty.
    ///
    /// # Errors
    ///
    /// - [`BackupError::TargetNotEmpty`] — `data_dir` already holds data.
    /// - [`BackupError::TargetOutsideWindow`] — `target` is outside the
    ///   achievable window: below the base backup (unreachable) **or** above the
    ///   archived WAL tail (Issue #3374, F2 — an above-tail target is an error,
    ///   not a silent full replay). The error names the achievable window. For a
    ///   deliberate "restore to the tail" pass the latest coordinate (the CLI's
    ///   no-target / `--latest` path resolves this from
    ///   [`AletheiaDB::inspect_pitr`]).
    /// - [`BackupError::WindowCrossesVocabularyChange`] — a transaction
    ///   at-or-before `target` introduced a label/property key absent from the
    ///   base backup's interner; replaying it would silently mislabel/drop data,
    ///   so PITR refuses (Issue #3374, F1).
    /// - Artifact/WAL read or replay failures propagate as [`Error`].
    pub fn restore_to_data_dir_at(
        albk: &Path,
        wal_archive: &Path,
        target: PitrTarget,
        data_dir: &Path,
    ) -> Result<AletheiaDB> {
        // Canonical index-persistence root (mirrors `restore_to_data_dir`).
        let index_root = data_dir.join("indexes");
        check_target_empty(&index_root).map_err(Error::Backup)?;

        // Read the artifact header and the archive BEFORE materializing, so an
        // out-of-window target (or a vocabulary-change crossing) fails without
        // touching the target directory.
        let payload = read_artifact(albk).map_err(Error::Backup)?;
        let source_lsn = payload.source_lsn;
        // The base interner defines ids `0..restored_interner_count`; any WAL id
        // at or above this references a string introduced after the backup.
        let restored_interner_count = payload.interner.strings.len() as u32;

        // Read the whole archive, and learn whether ANY segment used the pre-v13
        // raw-label encoding (Issue #3506). v13+ segments store label /
        // property-key STRINGS inline and re-intern them to LIVE global-interner
        // ids on read, so their ids are self-describing and always resolvable;
        // only pre-v13 (`from_raw`) segments carry raw file-space ids that can
        // dangle past a foreign backup's archived interner. This flag gates the
        // vocabulary-drift guard below.
        let (all, archive_has_raw_labels) =
            read_entries_from_dir_with_options_reporting_raw_labels(
                wal_archive,
                LSN::initial(),
                None,
                true,
            )?;
        let window = compute_window(&all, source_lsn);
        window.validate(&target)?;

        // Constraint changes at-or-before the target from the FULL archive
        // (including declarations that predate the backup: an artifact older
        // than format v6 carries no unique constraints, and the differential
        // replay would miss them). Only the
        // constraint ops matter to `apply_constraint_declarations`; filtering to
        // them keeps this slice small even for large archives.
        let constraint_slice: Vec<WalEntry> = all
            .iter()
            .filter(|e| is_constraint_op(&e.operation) && entry_at_or_before(e, &target))
            .cloned()
            .collect();

        // The band prefix (whole bands, differential floor at `source_lsn`).
        // Parsing from the FULL stream eliminates band-straddle (F5).
        let filtered = filter_bands(all, &target, source_lsn);

        // Vocabulary-change guard (F1) — version-aware since WAL v13 (Issue
        // #3506, made this guard obsolete for v13; kept for ≤v12).
        //
        // The guard compares each included op's label / property-key interner ids
        // against the base backup's *file-space* interner count. That comparison
        // is only meaningful for RAW ids: a pre-v13 (`!carries_string_labels`)
        // segment stores raw file-space ids via `InternedString::from_raw` with
        // NO re-intern, so an id `>= restored_interner_count` references a string
        // the base backup does not carry and would silently mislabel/drop data on
        // replay — we MUST still refuse (fail-closed).
        //
        // v13+ segments instead store the label / property-key STRINGS inline and
        // re-intern them into the process-global interner on read
        // (`segment_reader::read_label`, `PropertyMap` key codec). By the time the
        // entries reach this guard those strings have ALREADY interned
        // successfully (else the archive read above would have errored), so their
        // (live) ids are always resolvable regardless of the foreign backup's
        // file-space layout. Range-checking those live ids against the backup's
        // file-space count is an id-space mismatch that false-rejects perfectly
        // recoverable foreign restores — so when the archive is all-v13 we skip
        // the check entirely.
        //
        // Gating is now PER-ENTRY (Issue #3745 follow-up): every WAL entry
        // recovered from disk carries the payload format version it was decoded
        // from (`WalEntry::segment_version`, Issue #3746, stamped at the single
        // decode site and preserved intact through band filtering and the
        // constraint slice, which move/clone whole entries). An entry is
        // raw-label iff `entry_needs_vocab_check` returns true. We range-check
        // ONLY the raw-label entries in the replay window (band prefix +
        // constraint slice), so a fully-v13 window is never checked even when the
        // archive ALSO contains out-of-band ≤v12 segments.
        //
        // The predicate is fail-CLOSED on uncertainty: an entry is skipped ONLY
        // when it is KNOWN to carry inline string labels (`Some(v>=13)`); a
        // `None`/unknown version — or any `Some(v<13)` — is checked. Every
        // disk-decoded entry is stamped `Some(payload_version)` at the single
        // decode site (Issue #3746), so no `None` entry reaches here today; the
        // fail-closed polarity guarantees that if one ever did, a dangling raw id
        // would still be refused rather than silently replayed.
        //
        // This lifts the former over-rejection (a database created under a ≤v12
        // binary and later upgraded to v13 produces a genuinely MIXED archive:
        // old ≤v12 raw-label segments + new v13 inline-string appends). Such an
        // archive whose replay window is fully v13 now RESTORES: its v13 entries'
        // live re-interned ids resolve fine and are no longer range-checked
        // against the foreign backup's file-space count. The whole-archive
        // `archive_has_raw_labels` flag is retained only as a cheap fast-path —
        // when no segment in the archive is raw-label there is nothing to check.
        //
        // The fail-closed guarantee is UNCHANGED for genuine ≤v12 raw entries in
        // the window: a raw entry whose label / property-key id is out of range
        // (`>= restored_interner_count`) references a string the base backup does
        // not carry and would silently mislabel/drop data on replay, so it is
        // still refused with `WindowCrossesVocabularyChange` before any write.
        if archive_has_raw_labels
            && let Some(first_unresolved_id) = first_unresolved_interned_id(
                filtered
                    .entries
                    .iter()
                    .chain(constraint_slice.iter())
                    .filter(|e| entry_needs_vocab_check(e)),
                &payload.interner.strings,
            )
        {
            return Err(Error::Backup(BackupError::WindowCrossesVocabularyChange {
                first_unresolved_id,
                restored_interner_count,
            }));
        }

        let wal_dir = data_dir.join("wal");
        let remove_wal = !wal_dir.exists();
        // Materialize the base snapshot and open the base-state database. The
        // open path fully finalizes the base (id generators, temporal index,
        // extent, HLC seed) from the snapshot at `source_lsn`.
        //
        // Claim the target before the first write to it, and hold the claim
        // through a failed restore's cleanup (Issue #4030). Another restore can
        // have filled the target since the check above.
        let config = crate::config::durable_config_for_data_dir(data_dir.to_path_buf());
        let dir_lock = crate::db::config::lock_dirs(&config)?;
        check_target_empty(&index_root).map_err(Error::Backup)?;
        materialize_to_dir(&payload, &index_root, None).map_err(Error::Backup)?;
        // Issue #3890: keep the vector index configs. Apply them after the
        // replay, so that the indexes include the replayed writes.
        let vector_indexes = payload.vector_indexes.clone();
        let base_constraints = payload.unique_constraints.clone();
        drop(payload);

        // Everything past this point mutates the (now committed) base manifest.
        // If any step fails, the target `indexes/` would otherwise be left
        // looking like a complete base-only restore (no in-progress sentinel),
        // blocking a clean retry. The guard removes what this restore wrote on
        // any error or panic, matching #3217's "a failed restore leaves a clean
        // target" posture (Issue #3374, F4; Issue #4024). A `wal/` that was
        // there before is not ours to remove.
        let mut created = vec![index_root];
        if remove_wal {
            created.push(wal_dir);
        }
        let cleanup = RemoveOnFailure::new(created);
        let db = Self::finish_pitr_replay(
            config,
            &dir_lock,
            filtered,
            &base_constraints,
            &constraint_slice,
            &vector_indexes,
        )?;
        cleanup.disarm();
        Ok(db)
    }

    /// Post-materialize half of [`AletheiaDB::restore_to_data_dir_at`]: open the
    /// base-state DB, apply the net constraints, replay the band prefix, and
    /// persist the target state. Extracted so the caller can clean up the target
    /// directory if any step here fails (Issue #3374, F4).
    fn finish_pitr_replay(
        config: crate::config::AletheiaDBConfig,
        dir_lock: &std::sync::Arc<crate::storage::dir_lock::DirLock>,
        filtered: FilteredBands,
        base_constraints: &[UniqueConstraintDescriptor],
        constraint_slice: &[WalEntry],
        vector_indexes: &crate::db::vector_backup::VectorIndexConfigs,
    ) -> Result<AletheiaDB> {
        let adjacency = config.adjacency.clone();
        let db = AletheiaDB::with_unified_config_locked(config, std::sync::Arc::clone(dir_lock))?;
        // Issue #3850: hold background adjacency compaction during the band
        // replay, as `open()` does for its own replay.
        let replay_hold = db.current.hold_adjacency_maintenance();

        // Start from the constraints in the backup: the archive can lack the
        // segment that declared one, because only segments newer than the
        // backup must be kept.
        for d in base_constraints {
            db.constraint_registry.declare(
                GLOBAL_INTERNER.intern(&d.label)?,
                GLOBAL_INTERNER.intern(&d.property)?,
            );
        }
        crate::storage::recovery::apply_constraint_declarations(
            constraint_slice,
            &db.constraint_registry,
        );

        // Bounded differential replay of the band prefix into current +
        // historical storage.
        {
            let initial_version_id = db.version_id_gen.current();
            let mut hist = db.historical.write();
            // The open above wired the temporal index, and the replay closes
            // versions that it created itself. The index does not hold those
            // versions until the rebuild below, so detach it first, as the
            // replica applier does (Issue #4024).
            let _ = hist.take_temporal_indexes();
            let (_final_lsn, max_node_id, max_edge_id, next_version_id) =
                crate::storage::recovery::replay_entries_into_storage_with_constraints(
                    &db.wal,
                    filtered.entries,
                    &db.current,
                    &mut hist,
                    initial_version_id,
                    Some(&db.constraint_registry),
                )?;
            drop(hist);

            if let Some(m) = max_node_id {
                db.node_id_gen.ensure_at_least(m + 1);
            }
            if let Some(m) = max_edge_id {
                db.edge_id_gen.ensure_at_least(m + 1);
            }
            db.version_id_gen.ensure_at_least(next_version_id);
        }
        db.current.settle_adjacency(&adjacency);
        drop(replay_hold);

        // Rebuild the reservation index for declared constraints from the
        // restored current-state nodes.
        db.rebuild_unique_reservations();

        // Reattach the temporal index, add the replayed versions, and reseed the HLC.
        // Reuse the startup seed helper (Issue #3387 closed-tx-end folding lives
        // there): on a freshly-opened restored DB the recomputed bootstrap value
        // is always >= the value `open()` already seeded (same `now()` floor over
        // a superset of versions), so the helper's unconditional set is identical
        // to the previous `if max_ts > *ct` guard.
        crate::db::config::wire_temporal_indexes(&db);
        crate::db::config::seed_startup_current_timestamp(&db)?;

        // Record the net constraint declarations in the target WAL so a later
        // reopen recovers them (index snapshots do not carry constraints), then
        // persist the target state so a reopen loads it.
        for (label_str, property_str) in db.constraint_registry.list() {
            if let (Some(label_id), Some(property_id)) = (
                GLOBAL_INTERNER.get_id(&label_str),
                GLOBAL_INTERNER.get_id(&property_str),
            ) {
                db.wal.append(WalOperation::DeclareUniqueConstraint {
                    label: label_id,
                    property: property_id,
                })?;
            }
        }
        db.wal.flush()?;

        // Enable the vector indexes again (Issue #3890), now that the replay
        // is complete. The persist below writes them to disk.
        db.restore_vector_index_configs(vector_indexes);

        if let (Some(manager), Some(tracker)) = (&db.persistence_manager, &db.persistence_tracker) {
            crate::storage::index_persistence::operations::persist_all_indexes(
                &db.current,
                &db.historical,
                &db.temporal_indexes,
                &db.wal,
                manager,
                tracker,
            )?;
        }

        Ok(db)
    }

    /// Inspect the achievable PITR window and, for a given `target`, the
    /// resolved stop and the count of transactions that would be discarded —
    /// without materializing or opening anything (the `--dry-run` path).
    ///
    /// # Errors
    ///
    /// - [`BackupError::TargetOutsideWindow`] — `target` is outside the window
    ///   (below the base backup or above the archived WAL tail).
    /// - Artifact/WAL read failures propagate as [`Error`].
    pub fn inspect_pitr(
        albk: &Path,
        wal_archive: &Path,
        target: Option<PitrTarget>,
    ) -> Result<PitrPlan> {
        let source_lsn = read_artifact(albk).map_err(Error::Backup)?.source_lsn;
        let all = read_entries_from_dir_with_options(wal_archive, LSN::initial(), None, true)?;
        let window = compute_window(&all, source_lsn);

        let (resolved_stop, applied, discarded) = match &target {
            Some(t) => {
                window.validate(t)?;
                // Band selection is over the full stream with a `source_lsn`
                // differential floor (F5); parsing whole bands is straddle-safe.
                let f = filter_bands(all, t, source_lsn);
                (f.resolved_stop, f.applied, f.discarded)
            }
            None => {
                // No target: report the full window; a full replay to the tail
                // applies every reachable post-backup transaction, discarding
                // none.
                let total = count_transactions(&all, source_lsn);
                (Some(window.latest_coord()), total, 0)
            }
        };

        Ok(PitrPlan {
            earliest: window.earliest_coord(),
            latest: window.latest_coord(),
            resolved_stop,
            transactions_applied: applied,
            transactions_discarded: discarded,
        })
    }
}

#[cfg(test)]
mod band_filter_tests;

#[cfg(test)]
mod cleanup_tests;

/// End-to-end wiring coverage for the version-aware vocabulary guard
/// (Issue #3745). The two unit conjuncts in `band_filter_tests`
/// (`reports_raw_labels_for_pre_v13_segment_only`, living in
/// `segment_reader.rs`, proves the raw-label FLAG; and
/// `vocabulary_guard_predicate_still_flags_out_of_range_raw_label` proves the
/// PREDICATE) verify the two halves in isolation — but neither drives a real
/// ≤v12 raw-label archive through [`AletheiaDB::restore_to_data_dir_at`], so
/// deleting the guard's `if` block would leave both green. This test closes
/// that gap: it constructs a genuine on-disk v11 raw-label WAL archive plus a
/// real base backup and asserts the public restore API actually REFUSES
/// fail-closed, materializing nothing.
///
/// It lives here (a crate-internal `#[cfg(test)]` module) rather than in
/// `tests/pitr.rs` because building the raw-label segment requires the
/// `pub(crate)` WAL wire constants (`WAL_MAGIC`, `WAL_VERSION_DESTRUCTIVE_PROVENANCE`,
/// `OP_CREATE_NODE`) that the external integration crate cannot name; it reuses
/// the exact segment-writer technique proven by
/// `reports_raw_labels_for_pre_v13_segment_only`.
#[cfg(test)]
mod vocab_guard_e2e_tests;
