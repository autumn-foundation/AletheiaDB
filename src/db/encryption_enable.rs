//! Plaintext → encrypted-at-rest migration engine (Issue #3616 PR3).
//!
//! This is the engine behind `aletheia encryption enable`: it takes a database
//! that was created **plaintext** and migrates the WAL through the cipher, then
//! flips the durable [`encryption.state`](crate::db::encryption_state) authority
//! so the *next* [`open()`](crate::AletheiaDB::open) comes up encrypted.
//!
//! It composes the two foundations that already landed:
//! * **PR1 (#3657)** — the durable [`encryption.state`] authority the migration
//!   flips (authority WINS over the operator's TOML/env config).
//! * **PR2 (#3669)** — the WAL runtime
//!   [`install_wal_keyring`](crate::storage::wal::concurrent_system::ConcurrentWalSystem::install_wal_keyring)
//!   seam that flips a live plaintext WAL to encrypted (`None → Some`) crash-consistently.
//!
//! # Migration ordering (the crux — do not reorder)
//!
//! 1. **Quiesce the background index-persistence thread FIRST** (stop + join).
//!    While a live keyring is still `None`, a background persist could overwrite
//!    a freshly-encrypted file with plaintext. The stop happens while the whole
//!    database is still plaintext, so the worker's shutdown final-persist is a
//!    safe plaintext write.
//! 2. **Migrate every in-scope at-rest layer**, recording progress as a per-field
//!    [`LayerStatus`](crate::db::rotation) in a durable `direction=enable`
//!    rotation ledger so a crash mid-migration resumes idempotently:
//!    * **WAL** — install the DEK keyring via the PR2 seam (which seals the
//!      plaintext segment and force-rolls to a fresh encrypted v16 segment).
//!    * **Index + checkpoint** — a plaintext → `AEIX` wrap pass rewrites every
//!      bare index file under the index DEK (checkpoints ride the index DEK and
//!      format, so they are covered by the same pass), then the live index
//!      keyring is installed on THIS handle's manager (Issue #3708 `None → Some`)
//!      so post-enable persists write `AEIX`.
//!    * **Cold** — a bare → `ACV1` wrap-only pass rewrites every stored cold value
//!      wrapped under the cold DEK, then the live cold keyring is installed (only
//!      when a cold tier is present).
//! 3. **Flip the [`encryption.state`] authority to `enabled` BEFORE clearing the
//!    ledger.** This binding order closes the crash gap: were the ledger cleared
//!    first and a crash struck before the authority flip, the next `open()` would
//!    read the unchanged plaintext config over now-encrypted bytes and mis-read
//!    (undecodable) ciphertext as plaintext. With the authority flipped first, a
//!    crash between the two steps leaves a still-present ledger that
//!    [`resume_pending_enable`] reconciles on the next `open()`.
//! 4. **Clear the ledger.**
//! 5. **Restart the background index-persistence worker in-process** (Issue
//!    #3708). Every live keyring is now `Some`, so the worker persists
//!    `AEIX`/`ACV1` — the transition completes WITHOUT a mandatory reopen.
//!
//! # In scope vs deferred
//!
//! In scope: **WAL**, **index**, **checkpoint**, and **cold**. Each layer's
//! migration is byte-preserving and reader-compatible on reopen (the index reader
//! header-sniffs `AEIX`; the cold reader dispatches on the `ACV1` wrapper).
//!
//! Deferred (NOT migrated by v1): `.albk` backups, `snapshots.json`, auth
//! `keys.json`, `schema_constraints.dat`.
//!
//! # Security caveats (defense-in-depth, documented)
//!
//! * **In-place overwrite does not shred freed plaintext blocks.** The index wrap
//!   writes ciphertext to a temp file and `rename`s it over the plaintext file, and
//!   the cold wrap `insert`s over the bare redb value; in both cases the OLD
//!   plaintext data blocks are merely *freed*, not zeroed (redb is copy-on-write and
//!   is not compacted here). Enable protects against the "logical FS read / stolen
//!   disk image" threat model, but it is NOT a plaintext-shredding operation:
//!   forensic recovery of freed blocks can still resurrect pre-enable plaintext. A
//!   compaction/vacuum step is a follow-up for callers that require shredding.
//! * **Coarse AEAD associated-data binding (inherited formats).** The `AEIX` format
//!   binds only its 10-byte header as AAD; the `ACV1` cold wrapper uses empty AAD
//!   (the `key_version` in the wrapper is not authenticated). Neither binds the
//!   ciphertext to its file identity / redb key / entity id, so wrapped blobs are
//!   *relocatable* by an attacker with write access (confidentiality and per-blob
//!   integrity still hold; only cross-entity placement is unauthenticated). This is
//!   a property of the reused #481/#3617 formats, not introduced here; binding file
//!   id / redb key (and the `key_version`) into the AAD is a defense-in-depth
//!   follow-up.
//!
//! # Crash resume
//!
//! An interrupted enable has NOT yet flipped the authority, so
//! `config.encryption.enabled` is still `false` — which means the rotation resume
//! paths ([`resume_pending_rotation`](crate::db::rotation), which gate on
//! `enabled == true`) will NOT fire, and they additionally skip any
//! `direction=enable` ledger outright. That is why this module ships its own
//! [`resume_pending_enable`] reconciler (plus the pre-replay
//! [`install_pending_enable_wal_keyring`](crate::db::rotation::install_pending_enable_wal_keyring)
//! hook that lets the startup replay read decrypt an already-rolled WAL), both
//! wired into `open()`.

use crate::core::error::{Error, Result, StorageError};
use crate::db::AletheiaDB;
use crate::db::encryption_state::{
    EncryptionState, read_encryption_state, write_encryption_state_durable,
};
use crate::db::key_derivation_state::write_key_derivation;
use crate::db::rotation::{
    ENABLE_KEY_VERSION, build_enable_cold_cipher, build_enable_index_cipher,
    build_enable_wal_keyring, clear_rotation_state, mark_cold_complete, mark_index_complete,
    mark_wal_complete, mark_wal_retire_complete, read_enable_ledger, retire_enable_plaintext_wal,
    verify_resumed_enable_algorithm, verify_resumed_source_kcv, wrap_enable_index_files,
    write_enable_ledger,
};
use crate::encryption::KeyDerivationAlgorithm;
use crate::encryption::config::KeyProviderConfig;
use crate::encryption::factory::Algorithm;
use crate::storage::index_persistence::common::IndexKeyring;
use crate::storage::index_persistence::worker::spawn_background_persistence_thread;
use crate::storage::redb_cold_storage::ColdKeyring;

/// Outcome of a completed plaintext → encrypted enable migration.
///
/// Each flag reports whether that at-rest layer's migration pass ran (the layer
/// was in scope). `wal_migrated`, `index_migrated`, and `checkpoint_migrated` are
/// always `true` for a durable database (index/checkpoint ride one pass);
/// `cold_migrated` is `true` only when a cold tier was present. The key-source
/// reference recorded into the durable
/// [`encryption.state`](crate::db::encryption_state) authority is echoed so the
/// operator can confirm what the next `open()` will consult.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnableReport {
    /// WAL segments rolled to the encrypted (v16) format.
    pub wal_migrated: bool,
    /// Plaintext index files wrapped into the `AEIX` format.
    pub index_migrated: bool,
    /// Checkpoint files covered (ride the index DEK/format wrap pass).
    pub checkpoint_migrated: bool,
    /// Cold-storage bare values wrapped into the `ACV1` format (only when a cold
    /// tier is present; `false` otherwise).
    pub cold_migrated: bool,
    /// The non-secret key-source reference recorded into the authority
    /// (File path / Env var name — never key bytes).
    pub key_source: KeyProviderConfig,
}

/// What an enable migration encrypts under: the AEAD, the KDF, and the WAL
/// keyring built from them before the background worker stopped.
struct EnableCiphers {
    algorithm: Algorithm,
    kdf: KeyDerivationAlgorithm,
    wal_keyring: crate::encryption::wal_encryption::WalKeyring,
}

/// Map the WAL seam's **double-install** rejection to a `FailedPrecondition` —
/// enabling an already-encrypted WAL is a caller precondition failure, not an
/// internal fault (honors the PR2 `install_wal_keyring` TODO).
///
/// Only the distinguishable [`StorageError::WalKeyringAlreadyInstalled`] variant
/// is reclassified. A genuine WAL I/O / seal-and-reopen fault (a plain
/// [`StorageError::WalError`], or anything else) is a real internal failure and
/// is passed through UNCHANGED so it keeps its `INTERNAL` classification — it must
/// never be mislabeled as the non-retriable "already encrypted" precondition.
fn map_wal_install_err(e: Error) -> Error {
    match &e {
        Error::Storage(StorageError::WalKeyringAlreadyInstalled { reason }) => {
            Error::FailedPrecondition(format!(
                "cannot enable encryption: the WAL is already encrypted ({reason})"
            ))
        }
        _ => e,
    }
}

/// Index-tier mirror of [`map_wal_install_err`] (Issue #3708 live driver): map the
/// index seam's **double-install** rejection to a `FailedPrecondition`. Only the
/// distinguishable [`StorageError::IndexKeyringAlreadyInstalled`] variant is
/// reclassified; a genuine fault is passed through UNCHANGED so it keeps its
/// `INTERNAL` classification.
fn map_index_install_err(e: Error) -> Error {
    match &e {
        Error::Storage(StorageError::IndexKeyringAlreadyInstalled { reason }) => {
            Error::FailedPrecondition(format!(
                "cannot enable encryption: an index keyring is already installed ({reason})"
            ))
        }
        _ => e,
    }
}

/// Cold-tier mirror of [`map_wal_install_err`] (Issue #3708 live driver): map the
/// cold seam's **double-install** rejection to a `FailedPrecondition`. Only the
/// distinguishable [`StorageError::ColdKeyringAlreadyInstalled`] variant is
/// reclassified; a genuine fault is passed through UNCHANGED.
fn map_cold_install_err(e: Error) -> Error {
    match &e {
        Error::Storage(StorageError::ColdKeyringAlreadyInstalled { reason }) => {
            Error::FailedPrecondition(format!(
                "cannot enable encryption: a cold keyring is already installed ({reason})"
            ))
        }
        _ => e,
    }
}

/// Install the live index keyring, treating a **double-install** as an idempotent
/// continue (Issue #3708). The seam's presence cell is process-local: an in-process
/// retry (or any re-entrant reach) that already flipped this tier `None → Some`
/// must NOT hard-fail — the tier is already live-encrypted, which is the desired
/// end state. A genuine fault (never expected from this leaf-lock seam) is surfaced
/// UNCHANGED via [`map_index_install_err`], preserving its `INTERNAL` class.
fn install_enable_index_keyring(
    manager: &crate::storage::index_persistence::IndexPersistenceManager,
    cipher: std::sync::Arc<dyn crate::encryption::cipher::Cipher>,
) -> Result<()> {
    match manager.install_index_keyring(IndexKeyring::single(cipher)) {
        Ok(()) => Ok(()),
        Err(Error::Storage(StorageError::IndexKeyringAlreadyInstalled { .. })) => {
            // Issue #3708 (LOW): before swallowing the double-install as idempotent,
            // confirm the ALREADY-installed keyring is at the enable key version, so
            // we never treat a *different-version* keyring as "already done". This is
            // the strongest cheap check the seam exposes: `IndexKeyring` surfaces its
            // `current_version` but NOT its raw key bytes (ciphers redact key material
            // by design), so a same-version-but-different-key install cannot be
            // distinguished here. That residual case is not reachable on the forward
            // enable flow (the step-0 already-encrypted precondition gates re-entry),
            // so a full same-KEY assertion is a documented seam-capability follow-up.
            match manager.keyring().map(|k| k.current_version()) {
                Some(v) if v == crate::db::rotation::ENABLE_KEY_VERSION => Ok(()),
                other => Err(Error::Storage(StorageError::InconsistentState {
                    reason: format!(
                        "index keyring already installed at key version {other:?}, but enable \
                         targets version {}; refusing to continue over a mismatched keyring",
                        crate::db::rotation::ENABLE_KEY_VERSION
                    ),
                })),
            }
        }
        Err(e) => Err(map_index_install_err(e)),
    }
}

/// Install the live cold keyring, treating a **double-install** as an idempotent
/// continue (Issue #3708) — the cold-tier mirror of
/// [`install_enable_index_keyring`]. A genuine fault is surfaced UNCHANGED via
/// [`map_cold_install_err`].
fn install_enable_cold_keyring(
    cold: &crate::storage::redb_cold_storage::RedbColdStorage,
    cipher: std::sync::Arc<dyn crate::encryption::cipher::Cipher>,
) -> Result<()> {
    match cold.install_cold_keyring(ColdKeyring::single(cipher)) {
        Ok(()) => Ok(()),
        Err(Error::Storage(StorageError::ColdKeyringAlreadyInstalled { .. })) => {
            // Issue #3708 (LOW): mirror of `install_enable_index_keyring` — confirm
            // the already-installed cold keyring is at the enable key version before
            // swallowing the double-install. Same seam limitation: the cold store
            // exposes `current_cold_key_version` but not raw key bytes, so a
            // same-version-different-key install is indistinguishable here (a
            // documented seam-capability follow-up; not reachable on the forward
            // enable flow, which the step-0 precondition gates).
            match cold.current_cold_key_version() {
                Some(v) if v == crate::db::rotation::ENABLE_KEY_VERSION => Ok(()),
                other => Err(Error::Storage(StorageError::InconsistentState {
                    reason: format!(
                        "cold keyring already installed at key version {other:?}, but enable \
                         targets version {}; refusing to continue over a mismatched keyring",
                        crate::db::rotation::ENABLE_KEY_VERSION
                    ),
                })),
            }
        }
        Err(e) => Err(map_cold_install_err(e)),
    }
}

impl AletheiaDB {
    /// The AEAD algorithm an enable migration writes under (Issue #3616 PR3).
    ///
    /// Sourced from `config.encryption.algorithm` (retained on the DB as
    /// [`configured_encryption_algorithm`](AletheiaDB::configured_encryption_algorithm)
    /// even when encryption is disabled), NOT from the absent `encryption_config`
    /// of a plaintext database. This is what the FORWARD enable writes under: its
    /// CONCRETE (resolved) form is pinned into BOTH the durable
    /// [`encryption.state`](crate::db::encryption_state) authority AND the enable
    /// ledger (`write_enable_ledger` → `enable_scope`, Issue #3708).
    ///
    /// On RESUME this value is no longer trusted blindly: every resume path first
    /// calls [`verify_resumed_enable_algorithm`](crate::db::rotation::verify_resumed_enable_algorithm)
    /// to confirm it resolves to the SAME concrete algorithm the ledger pinned, and
    /// then wraps under the pinned value — so a cross-CPU-class reopen (`Auto`
    /// resolving AES on one host, ChaCha on another) or an operator config edit is
    /// REFUSED (ledger retained) instead of silently splitting the tier across two
    /// algorithms. The `Algorithm::default()` (`Auto`) pre-fix hazard is closed on
    /// both axes: the concrete form is what is pinned and what every wrap uses.
    fn enable_algorithm(&self) -> Algorithm {
        self.configured_encryption_algorithm
    }

    /// Migrate this **plaintext** database to encrypted-at-rest under
    /// `key_source`, in place, crash-consistently (Issue #3616 PR3, hot-live
    /// driver Issue #3708).
    ///
    /// # Hot-live transition — NO reopen required
    ///
    /// When this call returns `Ok`, the handle you are holding is **fully live and
    /// encrypted** — every at-rest tier has flipped `None → Some` in-process and
    /// the background persistence worker has been restarted, so you can keep
    /// serving reads and writes from the same handle without a reopen:
    ///
    /// * **WAL** is encrypted **live** — the DEK keyring is installed via the PR2
    ///   seal→reopen seam and every subsequent append is written encrypted.
    /// * **Index / checkpoint** — after the plaintext → `AEIX` wrap pass, the live
    ///   index keyring is installed via the #3741
    ///   [`install_index_keyring`](crate::storage::index_persistence::IndexPersistenceManager::install_index_keyring)
    ///   seam (the `None → Some` flip). `manager.keyring()` is now `Some`, so the
    ///   [`admin.rs`](AletheiaDB::persist_indexes) fail-closed guard
    ///   (`wal.is_encrypted() && keyring().is_none()`) no longer fires: an explicit
    ///   [`persist_indexes`](AletheiaDB::persist_indexes) and the restarted worker
    ///   write `AEIX`, never plaintext over the encrypted snapshot.
    /// * **Cold** (when a cold tier is present) — after the bare → `ACV1` wrap
    ///   pass, the live cold keyring is installed via the #3733
    ///   [`install_cold_keyring`](crate::storage::redb_cold_storage::RedbColdStorage::install_cold_keyring)
    ///   seam, so post-enable cold writes wrap under the same DEK.
    /// * **Background worker** — respawned in-process (Step 5) once every tier is
    ///   installed, completing the transition with no reopen.
    ///
    /// A reopen remains fully supported (and is still what the CLI does, since it
    /// is a fresh process) — the flipped
    /// [`encryption.state`](crate::db::encryption_state) authority brings every
    /// layer up under the cipher — but it is **no longer mandatory** for an
    /// embedded `&mut self` caller.
    ///
    /// The fail-closed guard on [`persist_indexes`](AletheiaDB::persist_indexes)
    /// is retained as belt-and-suspenders: it now only ever fires in the narrow
    /// window BEFORE Step 2's index install (which this call never leaves open on
    /// success), or on an interrupted-enable handle awaiting a resume.
    ///
    /// # Errors
    ///
    /// Returns a structured error (never a partial silent success) when:
    /// * index persistence is not enabled (an ephemeral / in-memory database
    ///   cannot be migrated — `FailedPrecondition`);
    /// * the database is already encrypted (`FailedPrecondition` — use key
    ///   rotation, not enable);
    /// * `key_source` is a Passphrase/KMS/Vault backend (the authority + ledger
    ///   can only persist a File/Env reference — `FailedPrecondition`);
    /// * any layer migration (WAL / index / checkpoint / cold) or the durable
    ///   authority flip fails.
    ///
    /// On any error the binding order guarantees the database is left either fully
    /// plaintext (authority never flipped) or resumable via
    /// [`resume_pending_enable`] on the next `open()` — never a silently
    /// half-encrypted state that reads as plaintext.
    pub fn enable_encryption(&mut self, key_source: KeyProviderConfig) -> Result<EnableReport> {
        // The crypto profile applies after open too (ADR-0073): refuse a
        // cipher, key derivation or key provider it does not permit, before
        // anything changes.
        self.crypto_profile
            .check_encryption(&crate::encryption::config::EncryptionConfig {
                enabled: true,
                algorithm: self.configured_encryption_algorithm,
                key_provider: key_source.clone(),
                key_derivation: KeyDerivationAlgorithm::for_profile(self.crypto_profile),
                ..crate::encryption::config::EncryptionConfig::default()
            })
            .into_result()?;

        // Drive the whole migration off per-field `LayerStatus` checks in the
        // rotation ledger — NEVER off a positional index or a count of layers.

        // === Step 0: preconditions (no side effects — run BEFORE quiesce) ============
        let manager = self.persistence_manager.clone().ok_or_else(|| {
            Error::FailedPrecondition(
                "cannot enable encryption on an ephemeral (in-memory) database: no durable \
                 at-rest bytes or authority file to migrate. Open a durable database first."
                    .to_string(),
            )
        })?;

        if self.encryption_manager.is_some() || self.wal.is_encrypted() {
            return Err(Error::FailedPrecondition(
                "database is already encrypted; use key rotation, not enable".to_string(),
            ));
        }
        if read_encryption_state(manager.base_path())?
            .map(|state| state.enabled)
            .unwrap_or(false)
        {
            return Err(Error::FailedPrecondition(
                "the durable encryption authority already records this database as encrypted"
                    .to_string(),
            ));
        }

        // Every key source now round-trips through the durable ledger (Issue
        // #3620): the `version=3` ledger serializes the FULL, non-secret
        // `KeyProviderConfig` (file paths, env-var NAMES, a KMS-wrapped blob, a
        // Vault address — never a secret), and a resumed enable re-derives the MEK
        // via `build_provider().get_mek()`. The former File/Env-only refusal is
        // lifted here; a build without the `serde` feature still fails closed for
        // secret-backed sources inside `write_ledger` (defense-in-depth). A
        // passphrase/Vault source additionally requires its secret env var to be
        // present at the resuming `open()` — the same precondition as opening the
        // DB steady-state.

        // Is a cold tier in scope? Its bare values are wrapped to `ACV1` below.
        let cold_in_scope = self.historical.read().has_tiered_storage();

        // Build the WAL keyring EARLY so an unreadable/short key fails fast, before
        // the background thread is stopped (no side effects if this errors).
        let algorithm = self.enable_algorithm();
        // A newly encrypted database derives its keys with the profile's KDF
        // (ADR-0073 Phase 3); the migration records it before the ledger.
        let kdf = KeyDerivationAlgorithm::for_profile(self.crypto_profile);
        let keyring = build_enable_wal_keyring(&key_source, algorithm, kdf)?;

        // === Step 1: quiesce the background index-persistence thread =================
        // Stop + join. The worker's shutdown final-persist runs while the whole DB
        // is still plaintext, so it is a safe plaintext write. NOT restarted here —
        // the worker is respawned IN-PROCESS at Step 5 (Issue #3708), after every
        // live keyring is installed, so post-enable persists write ciphertext. (A
        // reopen also brings a fresh worker up, but is no longer mandatory.)
        // Issue #3799: refuse before the worker stops. A fenced database
        // cannot persist, so the worker would never start again.
        self.in_flight.check_not_diverged("enable encryption")?;
        self.leave_incremental_saves()?;
        if let Some(tracker) = self.persistence_tracker.as_ref() {
            tracker.signal_shutdown();
        }
        if let Some(handle) = self.persistence_thread_handle.take() {
            crate::storage::index_persistence::worker::stop_background_persistence_thread(handle);
        }

        // === Step 1b: synchronous full persist while STILL PLAINTEXT =================
        // Capture ALL pre-enable state (current + historical, as of the current WAL
        // frontier) into the durable index snapshot NOW, before the WAL is sealed.
        // The index wrap below turns this snapshot into `AEIX`, so afterwards the
        // ENCRYPTED snapshot holds every pre-enable record — which is what makes it
        // safe to RETIRE the pre-enable plaintext WAL segments (Step 2c) without any
        // data loss (reopen reconstructs from the encrypted snapshot, not the deleted
        // plaintext WAL). Runs while the WAL is still plaintext, so the fail-closed
        // `persist_indexes` guard (post-enable handle) does not apply. This is a
        // superset of the worker's shutdown final-persist above — belt-and-suspenders.
        self.persist_indexes()?;

        // === Steps 2–4: migrate every layer, flip the authority, clear the ledger ===
        // Extracted into `enable_encryption_migrate` so an error mid-migration can
        // RESTORE the background persist worker before returning (Issue #3708
        // concurrency): Step 1 joined the old worker, so a bare `?` early-return
        // would otherwise leave the live handle with a permanently dead persist
        // thread until the next reopen.
        self.key_derivation = kdf;
        if let Err(e) = self.enable_encryption_migrate(
            &manager,
            &key_source,
            EnableCiphers {
                algorithm,
                kdf,
                wal_keyring: keyring,
            },
            cold_in_scope,
        ) {
            // Respawn is safe on the error path: every tier is either still plaintext
            // (the worker persists plaintext) or WAL-encrypted-without-index-keyring
            // (the `admin.rs` fail-closed guard blocks the persist, so it can never
            // write plaintext over ciphertext). This restores automatic persistence
            // rather than silently leaving the handle without it pending reopen.
            self.restart_persistence_worker();
            return Err(e);
        }

        // === Step 5 (NEW, Issue #3708): restart the background persist thread ========
        // Every live manager keyring is now `Some` (WAL encrypted, index installed at
        // Step 2, cold installed above), so the `admin.rs` fail-closed guard no longer
        // fires and a running worker persists `AEIX`/`ACV1`, never plaintext/bare over
        // the encrypted snapshot. Respawn the worker in-process (mirroring the spawn in
        // `db::config`), completing the transition WITHOUT a reopen. Done LAST — after
        // the authority flip + ledger clear — so no window exists where the worker could
        // run against a not-yet-installed tier. A thread spawn holds no ordered lock.
        self.restart_persistence_worker();

        Ok(EnableReport {
            wal_migrated: true,
            index_migrated: true,
            checkpoint_migrated: true,
            cold_migrated: cold_in_scope,
            key_source,
        })
    }

    /// Steps 2–4 of [`enable_encryption`]: durable ledger → per-layer migration
    /// (WAL install/roll → index wrap+install → plaintext-WAL retire → cold
    /// wrap+install) → authority flip → ledger clear (Issue #3708).
    ///
    /// Split out so the caller can RESTORE the background persist worker on an
    /// error return (Step 1 already joined it) instead of leaving the live handle
    /// with a permanently-dead persist thread. `&self`: every step operates through
    /// an `Arc` field (`self.wal` / `self.historical`) or the passed `manager`, so
    /// no `&mut self` is needed here (the caller holds it for the worker restart).
    fn enable_encryption_migrate(
        &self,
        manager: &crate::storage::index_persistence::IndexPersistenceManager,
        key_source: &KeyProviderConfig,
        ciphers: EnableCiphers,
        cold_in_scope: bool,
    ) -> Result<()> {
        let EnableCiphers {
            algorithm,
            kdf,
            wal_keyring: keyring,
        } = ciphers;
        // === Step 2: durable ledger (breadcrumb #1) then migrate every layer =====
        // WAL is always Pending; index + checkpoint are Pending (a durable database
        // always has an index dir to wrap); cold is Pending iff a cold tier exists.
        // The quiesce ran the worker's shutdown final-persist while the DB was still
        // plaintext, so the index dir now holds a fresh PLAINTEXT snapshot the wrap
        // pass converts. The ledger PINS the resolved concrete algorithm (#3708).
        // The KDF record comes first, so a resumed enable derives the same keys.
        write_key_derivation(manager.base_path(), kdf)?;
        write_enable_ledger(manager, key_source, true, cold_in_scope, algorithm, kdf)?;

        // WAL: install the keyring (seal plaintext v13 → store → reopen encrypted
        // v16) via the PR2 seam, then record completion (breadcrumb #2).
        self.wal
            .install_wal_keyring(keyring)
            .map_err(map_wal_install_err)?;
        mark_wal_complete(manager)?;

        // Index + checkpoint: wrap every bare plaintext index file into `AEIX` under
        // the index DEK on disk, then INSTALL the live index keyring (Issue #3708:
        // the `None → Some` flip on THIS handle's manager) so the manager is now
        // `Some` — post-enable persists write `AEIX`, not plaintext, and the
        // `admin.rs` fail-closed guard (`wal.is_encrypted() && keyring().is_none()`)
        // no longer fires. Leaf-lock only: no `historical`/`wal`/`current_timestamp`
        // is held across the install. Record completion (breadcrumb #3).
        wrap_enable_index_files(manager, key_source, algorithm, kdf)?;
        install_enable_index_keyring(
            manager,
            build_enable_index_cipher(key_source, algorithm, kdf)?,
        )?;
        mark_index_complete(manager)?;

        // WAL plaintext retire: now that the ENCRYPTED (`AEIX`) index snapshot durably
        // holds every pre-enable record (Step 1b persist → this wrap), retire the
        // sealed pre-enable PLAINTEXT (v13) WAL segments so no cleartext survives at
        // rest (breadcrumb #3b). Idempotent + resumable: a crash mid-retire leaves
        // `wal_retire=Pending` and the resume re-runs it. The fresh encrypted (v16)
        // active segment is kept; reopen reconstructs pre-enable state from the
        // encrypted snapshot. Only in scope when the index snapshot exists
        // (`enable_scope` sets `wal_retire=Pending` iff index is in scope).
        retire_enable_plaintext_wal(&self.wal)?;
        mark_wal_retire_complete(manager)?;

        // Cold: wrap every bare stored value into `ACV1` under the cold DEK on the
        // live cold store, then INSTALL the live cold keyring (Issue #3708) so
        // post-enable cold writes wrap under the same DEK. Lock-order-safe: take
        // `historical.read()` ONLY to clone the tiered `Arc`, release the guard,
        // then wrap + install on the cold store's own leaf `install_lock` (no
        // `historical`/`wal`/`current_timestamp` held across the wrap/install).
        // Record completion (breadcrumb #4).
        if cold_in_scope {
            let tiered = self.historical.read().tiered_storage_arc().ok_or_else(|| {
                Error::FailedPrecondition(
                    "cold tier vanished between precondition check and migration".to_string(),
                )
            })?;
            let cold_cipher = build_enable_cold_cipher(key_source, algorithm, kdf)?;
            let _paused = self.pause_history_flush();
            tiered
                .cold_storage()
                .wrap_plaintext_cold_values(&cold_cipher, ENABLE_KEY_VERSION)?;
            install_enable_cold_keyring(tiered.cold_storage(), cold_cipher)?;
            mark_cold_complete(manager)?;
        }

        // === Step 3: flip the authority BEFORE clearing the ledger (binding order) ===
        // (breadcrumb #5) A crash after this but before the clear resumes via
        // `resume_pending_enable`. Pin the RESOLVED concrete algorithm (the same one
        // every wrap pass above wrote under) so the reopen rebuilds the identical
        // cipher.
        write_encryption_state_durable(
            manager.base_path(),
            &EncryptionState::enabled_with_algorithm(key_source.clone(), algorithm),
        )?;

        // Test-only crash-injection seam (Issue #3708 GAP-1): fires in the EXACT
        // flip→clear window so a test can catch the LIVE driver here. When armed on
        // the current thread it returns `Err`, aborting the migration AFTER the
        // durable authority flip but BEFORE the ledger clear — directly observing
        // that the Option-A ordering holds on the live path (not just on a
        // hand-reconstructed durable state). Production builds compile this away.
        #[cfg(test)]
        enable_test_hooks::run_after_authority_before_clear()?;

        // === Step 4: clear the ledger (breadcrumb #6) ============================
        clear_rotation_state(manager);
        Ok(())
    }

    /// Respawn the background index-persistence worker in-process after the
    /// hot-live enable transition (Issue #3708) — a true no-reopen completion.
    ///
    /// Safe only once EVERY live manager keyring is `Some` (WAL encrypted, index +
    /// cold installed): the worker then persists `AEIX`/`ACV1`, never plaintext /
    /// bare over the freshly-wrapped encrypted snapshot. Re-arms the shutdown flag
    /// the Step-1 quiesce set on the SHARED tracker (the write path records
    /// mutations on that same tracker, so reusing it keeps them in lockstep and
    /// preserves the persisted-LSN watermarks) and clears the
    /// `persistence_thread_stopped` health flag the joined worker set on exit —
    /// both in-memory flags, no on-disk state. A no-op when index persistence is
    /// not enabled. Holds no ordered write-path lock (a plain thread spawn).
    fn restart_persistence_worker(&mut self) {
        let (Some(tracker), Some(manager)) = (
            self.persistence_tracker.clone(),
            self.persistence_manager.clone(),
        ) else {
            return;
        };
        tracker.clear_shutdown();
        self.persistence_thread_stopped
            .store(false, std::sync::atomic::Ordering::Release);
        let handle = spawn_background_persistence_thread(
            std::sync::Arc::clone(&self.current),
            std::sync::Arc::clone(&self.historical),
            std::sync::Arc::clone(&self.temporal_indexes),
            std::sync::Arc::clone(&self.wal),
            manager,
            tracker,
            self.persistence_config.policies.clone(),
            std::sync::Arc::clone(&self.persistence_thread_stopped),
            std::sync::Arc::clone(&self.in_flight),
            std::sync::Arc::clone(&self.current_timestamp),
        );
        self.persistence_thread_handle = Some(handle);
    }

    /// Resume an interrupted plaintext → encrypted enable migration at `open()`
    /// time, if one is pending (Issue #3616 PR3).
    ///
    /// Wired into [`with_unified_config`](crate::AletheiaDB::with_unified_config)
    /// alongside the rotation resume paths, but distinct from them: an interrupted
    /// enable has NOT yet flipped the [`encryption.state`](crate::db::encryption_state)
    /// authority, so `config.encryption.enabled` is still `false` and
    /// [`resume_pending_rotation`](crate::db::rotation) never fires (and skips a
    /// `direction=enable` ledger anyway). This reconciler recognizes the
    /// enable-scope ledger and completes the migration idempotently, driving off
    /// each layer's per-field `LayerStatus`.
    ///
    /// By the time this runs at startup the pre-replay
    /// [`install_pending_enable_wal_keyring`](crate::db::rotation::install_pending_enable_wal_keyring)
    /// hook has already installed the WAL keyring when the on-disk WAL was
    /// encrypted, so the replay read decrypted correctly; here we finish any
    /// still-`Pending` WAL work, then flip the authority and clear the ledger.
    ///
    /// **Guarded no-op:** returns `Ok(())` immediately when no durable
    /// pending-enable ledger exists (the overwhelmingly common startup path), so
    /// wiring it unconditionally into `open()` costs at most one ledger probe.
    ///
    /// # Errors
    ///
    /// Propagates a fail-closed error if a present ledger is corrupt, a WAL
    /// keyring cannot be built/installed, or a not-yet-implemented layer
    /// (index/checkpoint/cold) is `Pending` — a corrupt/undecryptable state must
    /// abort startup loudly rather than be treated as "no migration pending".
    pub(crate) fn resume_pending_enable(&self) -> Result<()> {
        let Some(manager) = self.persistence_manager.as_ref() else {
            return Ok(());
        };
        let Some(view) = read_enable_ledger(manager)? else {
            return Ok(());
        };

        // Fail-closed ALGORITHM check (Issue #3708): BEFORE any wrap pass, verify the
        // algorithm this open() resolves matches the CONCRETE algorithm the enable
        // pinned in the ledger, and adopt the pinned algorithm for every wrap +
        // authority flip below. The MEK-only KCV cannot detect an algorithm change,
        // so a cross-CPU-class or config-edited resume that re-wrapped the remaining
        // files under a different algorithm than the already-wrapped ones would be a
        // silent split-algorithm brick. On mismatch (or a legacy `None` pin) this
        // RETAINS the ledger and refuses, mirroring the KCV contract.
        let algorithm = verify_resumed_enable_algorithm(view.algorithm, self.enable_algorithm())?;

        // Fail-closed KCV check (Issue #3620): BEFORE any wrap pass, verify the MEK
        // re-derived from the recorded source matches the KCV the enable stamped.
        // Without this, a source secret changed out-of-band between the enable's
        // start and this resume would leave the already-wrapped (key-A) index/cold
        // files untouched while wrapping the still-plaintext ones under the new
        // key-B and flipping key-B in as authority — permanently orphaning the
        // key-A files with NO error. On mismatch the ledger is RETAINED (no clear,
        // no wrap), so a later open() with the correct secret resumes losslessly.
        // A no-op for a legacy ledger without a KCV (preserves prior behavior).
        verify_resumed_source_kcv(
            &view.new_source,
            view.mek_kcv.as_deref(),
            self.key_derivation,
        )?;

        // WAL: ensure the keyring is installed + rolled, then record completion.
        // At startup the pre-read hook installs it when the WAL is already
        // encrypted on disk; if it is still plaintext (crash before the roll),
        // install now to seal -> roll -> encrypt.
        if view.wal_pending {
            if !self.wal.is_encrypted() {
                let keyring =
                    build_enable_wal_keyring(&view.new_source, algorithm, self.key_derivation)?;
                self.wal
                    .install_wal_keyring(keyring)
                    .map_err(map_wal_install_err)?;
            }
            mark_wal_complete(manager)?;
        }

        // Index + checkpoint: complete the plaintext -> `AEIX` wrap pass INLINE,
        // BEFORE the caller reads the index directory back (`open()` runs this
        // before `load_indexes`). The pass is idempotent — a crash mid-pass left a
        // mix of plaintext + `AEIX` files, and re-running wraps only the remaining
        // plaintext ones. The manager was built under the enable index DEK on this
        // startup (see `enable_resume_ciphers`), so both the wrap writes and the
        // subsequent index load read the encrypted bytes correctly.
        if view.index_pending || view.checkpoint_pending {
            wrap_enable_index_files(manager, &view.new_source, algorithm, self.key_derivation)?;
            mark_index_complete(manager)?;
        }

        // WAL plaintext retire (resume): retire the pre-enable PLAINTEXT (v13) WAL
        // segments once the ENCRYPTED (`AEIX`) index snapshot holds the pre-enable
        // state (index Complete). Lossless on resume: (a) the original enable ran a
        // synchronous persist BEFORE writing this ledger, so the encrypted snapshot
        // durably holds every pre-enable record, and (b) startup already read every
        // WAL segment into memory (`startup_wal_entries`, before this runs), so the
        // subsequent differential replay re-covers them regardless — deleting the
        // segment FILES here cannot lose an in-memory entry. Gated on `index_complete`
        // so a (synthetic) no-index-snapshot enable never deletes plaintext WAL.
        // Idempotent: re-runs after a crash mid-retire. Re-read to observe the index
        // completion just recorded.
        if let Some(mid) = read_enable_ledger(manager)?
            && mid.wal_retire_pending
            && mid.index_complete
        {
            retire_enable_plaintext_wal(&self.wal)?;
            mark_wal_retire_complete(manager)?;
        }

        // Re-read the ledger to reflect the index/checkpoint completions just
        // recorded, then decide on the flip from the FRESH per-field state (never a
        // stale in-memory view). If any non-WAL layer is still `Pending` it can only
        // be cold, which has its own step in `open()`, so DEFER the cold wrap +
        // the authority flip + the ledger clear to `resume_pending_enable_cold`. Leaving the ledger present is the
        // binding-order guarantee: the authority is not flipped until every layer,
        // cold included, is settled.
        let Some(fresh) = read_enable_ledger(manager)? else {
            return Ok(());
        };
        if !fresh.non_wal_layers_settled() {
            return Ok(());
        }

        // Every non-WAL layer is settled and there is no cold work to defer: flip
        // the authority BEFORE clearing the ledger (idempotent if already flipped —
        // the flip->clear-gap resume case).
        write_encryption_state_durable(
            manager.base_path(),
            &EncryptionState::enabled_with_algorithm(fresh.new_source, algorithm),
        )?;
        clear_rotation_state(manager);
        Ok(())
    }

    /// Finish an interrupted enable migration's COLD layer at `open()` time, once
    /// the cold store has been wired onto `self.historical` (Issue #3616 PR3).
    ///
    /// [`resume_pending_enable`] runs before the cold tier is constructed, so it
    /// cannot wrap cold values; it therefore DEFERS the cold wrap, the authority
    /// flip, and the ledger clear to this method, which `open()` calls after the
    /// cold store is set. This preserves the binding order — the authority is
    /// flipped only after **every** layer (cold included) is settled.
    ///
    /// The cold store is built under the enable cold DEK on this startup (see
    /// [`enable_resume_ciphers`](crate::db::rotation::enable_resume_ciphers)), so
    /// the wrap-only pass rewrites each bare value to `ACV1` and the resumed
    /// session reads its own wrapped values. Idempotent / resumable: a value
    /// already wrapped at the enable version is skipped, and the pass advances a
    /// durable redb cursor so a crash mid-pass resumes with no double-encrypt.
    ///
    /// **Guarded no-op:** returns `Ok(())` when no pending-enable ledger exists or
    /// its cold layer is not `Pending`.
    pub(crate) fn resume_pending_enable_cold(&self) -> Result<()> {
        let Some(manager) = self.persistence_manager.as_ref() else {
            return Ok(());
        };
        let Some(view) = read_enable_ledger(manager)? else {
            return Ok(());
        };
        if !view.cold_pending {
            return Ok(());
        }

        // Defense-in-depth (Issue #3708 LOW): re-verify the pinned algorithm AND the
        // source-secret KCV here too, BEFORE any cold wrap. `resume_pending_enable`
        // (which runs earlier in the same open()) already checks both, so this is
        // ordering-independent hardening — a future reorder that reached the cold
        // resume without the earlier one would still refuse a mismatched
        // algorithm/secret rather than wrapping cold values under the wrong cipher.
        // On mismatch (or a legacy `None` pin / changed secret) the ledger is
        // RETAINED and the resume refused.
        let algorithm = verify_resumed_enable_algorithm(view.algorithm, self.enable_algorithm())?;
        verify_resumed_source_kcv(
            &view.new_source,
            view.mek_kcv.as_deref(),
            self.key_derivation,
        )?;

        // Cold is Pending but the store is not wired: the ledger claims a cold tier
        // that this open() did not construct. Fail closed rather than flip the
        // authority while cold values remain bare under it.
        let tiered = self.historical.read().tiered_storage_arc().ok_or_else(|| {
            Error::FailedPrecondition(
                "pending enable ledger records a cold layer, but no cold tier is configured on \
                 this open(); reopen with the cold tier enabled so the migration can complete"
                    .to_string(),
            )
        })?;
        let cold_cipher =
            build_enable_cold_cipher(&view.new_source, algorithm, self.key_derivation)?;
        tiered
            .cold_storage()
            .wrap_plaintext_cold_values(&cold_cipher, ENABLE_KEY_VERSION)?;
        mark_cold_complete(manager)?;

        // Every layer is now settled: binding order — flip the authority BEFORE
        // clearing the ledger (idempotent if already flipped).
        write_encryption_state_durable(
            manager.base_path(),
            &EncryptionState::enabled_with_algorithm(view.new_source.clone(), algorithm),
        )?;
        clear_rotation_state(manager);
        Ok(())
    }

    /// Fail LOUDLY at startup when an interrupted enable recorded a cold layer as
    /// `Pending` but this `open()` will NOT construct a cold tier (Issue #3616 PR3).
    ///
    /// [`resume_pending_enable_cold`](Self::resume_pending_enable_cold)'s own
    /// fail-closed guard only runs when the cold-init block is entered. If the
    /// operator reopens with the cold tier disabled or dropped (a trimmed config, a
    /// moved cold path), that block is skipped and the guard is **unreachable**, so
    /// the enable ledger would otherwise wedge forever — `resume_pending_enable`
    /// defers (cold still `Pending` → `non_wal_layers_settled() == false`), the
    /// authority is never flipped, and nothing tells the operator the enable is
    /// stuck. This converts that silent limbo into the same actionable
    /// `FailedPrecondition` the in-block guard emits. Called on the startup branch
    /// that does NOT build a cold tier. A guarded no-op when no pending-enable
    /// ledger exists or its cold layer is not `Pending`.
    pub(crate) fn fail_if_pending_enable_cold_without_tier(&self) -> Result<()> {
        let Some(manager) = self.persistence_manager.as_ref() else {
            return Ok(());
        };
        let Some(view) = read_enable_ledger(manager)? else {
            return Ok(());
        };
        if view.cold_pending {
            return Err(Error::FailedPrecondition(
                "pending enable ledger records a cold layer, but no cold tier is configured on \
                 this open(); reopen with the cold tier enabled so the migration can complete"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// Test-only crash-injection seam for the hot-live enable driver (Issue #3708
/// GAP-1), mirroring the `#[cfg(test)]` hook style of
/// [`commit_test_hooks`](crate::api::transaction::write::commit_test_hooks) and
/// `backup_test_hooks`.
///
/// The one seam it exposes fires inside
/// [`enable_encryption_migrate`](AletheiaDB::enable_encryption_migrate) in the
/// exact window between the durable `encryption.state` authority flip and the
/// rotation-ledger clear, so a test can catch the LIVE driver mid-Option-A and
/// prove the flip is durably ordered *before* the clear.
///
/// The armed flag is **thread-local**, not a global static: `enable_encryption`
/// runs synchronously on its caller's thread, so a test arms the injection for
/// its own thread only and never perturbs enable calls on other test threads
/// running in parallel (no serialization lock required). Firing is one-shot — it
/// disarms itself — and it is a pure no-op on unarmed threads. Production builds
/// compile the call site away entirely.
#[cfg(test)]
pub(crate) mod enable_test_hooks;

#[cfg(test)]
mod tests;
