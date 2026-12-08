//! Encrypted → plaintext migration engine (Issue #3616 PR4).
//!
//! This is the engine behind `aletheia encryption disable`: the exact inverse of
//! [`enable_encryption`](crate::db::encryption_enable) — it takes a database that
//! is encrypted-at-rest and strips the cipher from every at-rest layer, then flips
//! the durable [`encryption.state`](crate::db::encryption_state) authority to
//! `disabled` so the *next* [`open()`](crate::AletheiaDB::open) comes up plaintext.
//!
//! It composes the seams that already landed:
//! * **PR1 (#3657)** — the durable [`encryption.state`] authority (the migration
//!   flips it to `disabled`).
//! * **slice 2 (#3616 PR4)** — the WAL runtime
//!   [`uninstall_wal_keyring`](crate::storage::wal::concurrent_system::ConcurrentWalSystem::uninstall_wal_keyring)
//!   seam that strips a live encrypted WAL to plaintext (`Some → None`).
//! * **slice 3 (#3616 PR4)** — the
//!   [`unwrap_encrypted_index_dir`](crate::storage::index_persistence::reencrypt::unwrap_encrypted_index_dir)
//!   and
//!   [`unwrap_encrypted_cold_values`](crate::storage::redb_cold_storage::RedbColdStorage::unwrap_encrypted_cold_values)
//!   passes that rewrite `AEIX` index files / `ACV1` cold values back to plaintext.
//!
//! # Migration ordering (the crux — the crash-safe inverse of enable)
//!
//! 1. **Quiesce the background index-persistence thread FIRST** (stop + join),
//!    while the whole database is still encrypted, so its shutdown final-persist
//!    is a safe *encrypted* write into the durable `AEIX` snapshot.
//! 2. **Synchronous full persist while STILL ENCRYPTED** — capture all current
//!    state into the durable (`AEIX`) index snapshot NOW, so retiring the
//!    encrypted WAL segments below loses nothing (reopen reconstructs from the
//!    snapshot, which the index-unwrap pass turns into plaintext).
//! 3. **Migrate every in-scope at-rest layer**, recording progress as a per-field
//!    [`LayerStatus`](crate::db::rotation) in a durable `direction=disable`
//!    rotation ledger so a crash mid-migration resumes idempotently:
//!    * **WAL** — [`uninstall_wal_keyring`] (seals the encrypted segment, stores
//!      `None`, reopens a fresh plaintext segment), then retire the now-undecryptable
//!      encrypted segments.
//!    * **Index + checkpoint** — an `AEIX` → plaintext unwrap pass rewrites every
//!      wrapped index file back to its bare body under the index DEK.
//!    * **Cold** — an `ACV1` → bare unwrap pass rewrites every wrapped cold value
//!      back to plaintext (only when a cold tier is present).
//! 4. **Flip the [`encryption.state`] authority to `disabled` BEFORE clearing the
//!    ledger.** This binding order is the inverse of enable: the authority MUST
//!    stay `enabled` until every encrypted byte is unwrapped, so a mid-disable
//!    crash reopens under the authority still reading `enabled` and can DECRYPT the
//!    remaining ciphertext to finish the migration. The flip to `disabled` is the
//!    commit point; a crash between the flip and the clear leaves a still-present
//!    ledger that [`resume_pending_disable`](AletheiaDB::resume_pending_disable)
//!    clears on the next `open()`.
//! 5. **Clear the ledger.**
//!
//! # Crash resume
//!
//! An interrupted disable has NOT yet flipped the authority, so it still records
//! `enabled` and `open()` would normally bring every layer up ENCRYPTED. But the
//! disable end state is PLAINTEXT, and a live encrypted index manager / cold store
//! would re-encrypt over the freshly-unwrapped bytes on the next background
//! persist. So `db::config`, on detecting a pending disable ledger, builds every
//! at-rest layer PLAINTEXT (the end state) and threads the recorded key source
//! into the transient resume read passes: the pre-replay
//! [`install_pending_disable_wal_keyring`](crate::db::rotation::install_pending_disable_wal_keyring)
//! hook installs the decrypt keyring so the startup replay decrypts the
//! still-encrypted WAL segments, and [`resume_pending_disable`] finishes the WAL
//! uninstall + retire and the index/cold unwraps before flipping the authority.
//!
//! WAL and index resumes yield a fully-usable session. The COLD layer has one
//! sharp edge: the cold store is built with the decrypt keyring so the resume can
//! unwrap its `ACV1` values, but the cold read path decrypts by keyring presence,
//! so bare (just-unwrapped) values are unreadable through that keyring'd store —
//! the disable durably completes (values bare, authority `disabled`, ledger
//! cleared) but a crashed disable WITH a cold tier wants **one more reopen** for
//! cold reads to work (the next `open()` builds a plaintext cold store). See
//! [`resume_pending_disable_cold`](AletheiaDB::resume_pending_disable_cold).

use crate::core::error::{Error, Result, StorageError};
use crate::db::AletheiaDB;
use crate::db::encryption_state::{EncryptionState, write_encryption_state_durable};
use crate::db::rotation::{
    clear_rotation_state, mark_cold_complete, mark_index_complete, mark_wal_complete,
    mark_wal_retire_complete, read_disable_ledger, retire_disable_encrypted_wal,
    unwrap_disable_index_files, verify_resumed_source_kcv, write_disable_ledger,
};
use crate::encryption::factory::Algorithm;

/// Outcome of a completed encrypted → plaintext disable migration.
///
/// Each flag reports whether that at-rest layer's unwrap pass ran (the layer was
/// in scope). `wal_migrated`, `index_migrated`, and `checkpoint_migrated` are
/// always `true` for a durable database; `cold_migrated` is `true` only when a
/// cold tier was present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisableReport {
    /// WAL segments stripped to the plaintext (v13) format.
    pub wal_migrated: bool,
    /// `AEIX` index files unwrapped back to bare plaintext.
    pub index_migrated: bool,
    /// Checkpoint files covered (ride the index DEK/format unwrap pass).
    pub checkpoint_migrated: bool,
    /// Cold-storage `ACV1` values unwrapped back to bare (only when a cold tier is
    /// present; `false` otherwise).
    pub cold_migrated: bool,
}

/// Map the WAL seam's **not-installed** rejection to a `FailedPrecondition` —
/// disabling an already-plaintext WAL is a caller precondition failure, not an
/// internal fault. Only the distinguishable
/// [`StorageError::WalKeyringNotInstalled`] variant is reclassified; a genuine WAL
/// I/O / seal-and-reopen fault is passed through UNCHANGED so it keeps its
/// `INTERNAL` classification.
fn map_wal_uninstall_err(e: Error) -> Error {
    match &e {
        Error::Storage(StorageError::WalKeyringNotInstalled { reason }) => {
            Error::FailedPrecondition(format!(
                "cannot disable encryption: the WAL is already plaintext ({reason})"
            ))
        }
        _ => e,
    }
}

/// The durable "encryption disabled" authority a completed disable writes.
fn disabled_state() -> EncryptionState {
    EncryptionState {
        enabled: false,
        key_source: None,
        algorithm: None,
    }
}

impl AletheiaDB {
    /// The AEAD algorithm the on-disk ciphertext was written under, which the
    /// unwrap passes must decrypt with (Issue #3616 PR4). Sourced from
    /// `config.encryption.algorithm` (retained as
    /// [`configured_encryption_algorithm`](AletheiaDB::configured_encryption_algorithm)),
    /// which on the encrypted-reopen path is the authority-pinned concrete
    /// algorithm — the exact cipher the data was encrypted with.
    fn disable_algorithm(&self) -> Algorithm {
        self.configured_encryption_algorithm
    }

    /// Migrate this **encrypted** database back to plaintext-at-rest, in place,
    /// crash-consistently (Issue #3616 PR4) — the inverse of
    /// [`enable_encryption`](AletheiaDB::enable_encryption).
    ///
    /// # ⚠️ LOUD REOPEN CONTRACT — read before calling
    ///
    /// Like `enable_encryption`, this is a **reopen-centric** migration. When it
    /// returns `Ok`, the handle you hold is in a deliberately **partial**,
    /// **quiesced** runtime state:
    ///
    /// * **WAL** is plaintext **live** — the keyring has been uninstalled and every
    ///   subsequent WAL append is written plaintext.
    /// * **Index / checkpoint / cold persistence is QUIESCED** — the background
    ///   index-persistence thread was stopped (and joined) as step 1 and is **not
    ///   restarted by this call**. This handle's index manager still carries the
    ///   ENCRYPTED keyring, so a persist through it would write `AEIX` over the
    ///   freshly-unwrapped plaintext files — the exact corruption this engine
    ///   prevents. [`persist_indexes`](AletheiaDB::persist_indexes) is therefore
    ///   **fail-closed** on a post-disable handle (the WAL is now plaintext but the
    ///   manager keyring is still `Some`). **You MUST reopen the database** (drop
    ///   this handle and call [`AletheiaDB::open`]) to get a fully-operational
    ///   plaintext instance: the next `open()` reads the flipped authority, brings
    ///   every layer up plaintext, and restarts the background persistence thread.
    ///
    /// # Errors
    ///
    /// Returns a structured error (never a partial silent success) when:
    /// * index persistence is not enabled (an ephemeral database cannot be
    ///   migrated — `FailedPrecondition`);
    /// * the database is not encrypted (`FailedPrecondition` — nothing to disable);
    /// * the current key source is a Passphrase/KMS/Vault backend (the ledger can
    ///   only persist a File/Env reference — `FailedPrecondition`);
    /// * any layer unwrap (WAL / index / checkpoint / cold) or the durable
    ///   authority flip fails.
    ///
    /// On any error the binding order guarantees the database is left either fully
    /// encrypted (authority never flipped) or resumable via
    /// [`resume_pending_disable`](AletheiaDB::resume_pending_disable) on the next
    /// `open()` — never a silently half-plaintext state that reads as encrypted.
    pub fn disable_encryption(&mut self) -> Result<DisableReport> {
        // === Step 0: preconditions (no side effects — run BEFORE quiesce) ============
        let manager = self.persistence_manager.clone().ok_or_else(|| {
            Error::FailedPrecondition(
                "cannot disable encryption on an ephemeral (in-memory) database: no durable \
                 at-rest bytes or authority file to migrate. Open a durable database first."
                    .to_string(),
            )
        })?;

        if self.encryption_manager.is_none() && !self.wal.is_encrypted() {
            return Err(Error::FailedPrecondition(
                "database is not encrypted; nothing to disable".to_string(),
            ));
        }

        // The current key source + version protect the on-disk ciphertext; record
        // them so a resumed disable can rebuild the decrypt ciphers.
        let enc_cfg = self.encryption_config.clone().ok_or_else(|| {
            Error::FailedPrecondition(
                "database reports encrypted but has no retained encryption config to source the \
                 current key from; cannot disable"
                    .to_string(),
            )
        })?;
        let current_source = enc_cfg.key_provider.clone();
        // Every key source now round-trips through the durable ledger (Issue
        // #3620): the `version=3` ledger serializes the FULL, non-secret
        // `KeyProviderConfig`, and a resumed disable re-derives the CURRENT
        // (to-be-retired) MEK via `build_provider().get_mek()` to rebuild the
        // decrypt cipher. The former File/Env-only refusal is lifted; a build
        // without the `serde` feature still fails closed for secret-backed sources
        // inside `write_ledger` (defense-in-depth). A passphrase/Vault source
        // additionally requires its secret env var present at the resuming
        // `open()` — the same precondition as opening the DB steady-state.

        let algorithm = self.disable_algorithm();
        // The generation the on-disk ciphertext is stamped with (the WAL keyring's
        // current version; falls back to the base version if unavailable).
        let current_version = self
            .wal
            .wal_keyring()
            .map(|k| k.current_version())
            .unwrap_or(crate::db::rotation::ENABLE_KEY_VERSION);

        // Is a cold tier in scope? Its `ACV1` values are unwrapped to bare below.
        let cold_in_scope = self.historical.read().has_tiered_storage();

        // === Step 1: quiesce the background index-persistence thread =================
        // Stop + join while the whole DB is still encrypted, so the worker's
        // shutdown final-persist is a safe encrypted write. NOT restarted here (see
        // the reopen contract) — respawn is the reopen's fresh worker.
        // Issue #3799: refuse before the worker stops. A fenced database
        // cannot persist, so the worker would never start again.
        self.in_flight.check_not_diverged("disable encryption")?;
        if let Some(tracker) = self.persistence_tracker.as_ref() {
            tracker.signal_shutdown();
        }
        if let Some(handle) = self.persistence_thread_handle.take() {
            crate::storage::index_persistence::worker::stop_background_persistence_thread(handle);
        }

        // === Step 1b: synchronous full persist while STILL ENCRYPTED =================
        // Capture ALL current state into the durable (`AEIX`) index snapshot NOW,
        // before the WAL is uninstalled + its encrypted segments retired. The index
        // unwrap below turns this snapshot into plaintext, so afterwards the
        // PLAINTEXT snapshot holds every record — which is what makes it safe to
        // RETIRE the encrypted WAL segments without data loss (reopen reconstructs
        // from the plaintext snapshot, not the deleted encrypted WAL). Runs while
        // the WAL is still encrypted, so the fail-closed post-disable `persist_indexes`
        // guard (WAL plaintext + manager keyring Some) does not apply.
        self.persist_indexes()?;

        // === Step 2: durable ledger (breadcrumb #1) then migrate every layer =========
        // WAL is always Pending; index + checkpoint are Pending (a durable database
        // always has an index dir to unwrap); cold is Pending iff a cold tier exists.
        write_disable_ledger(
            &manager,
            &current_source,
            current_version,
            true,
            cold_in_scope,
            self.key_derivation,
        )?;

        // WAL: uninstall the keyring (seal encrypted v16 → store None → reopen
        // plaintext v13) via the slice-2 seam, then record completion (breadcrumb #2).
        self.wal
            .uninstall_wal_keyring()
            .map_err(map_wal_uninstall_err)?;
        mark_wal_complete(&manager)?;

        // WAL encrypted retire: now that the durable (`AEIX`) index snapshot holds
        // every record (Step 1b), retire the sealed ENCRYPTED (v16) WAL segments so
        // no undecryptable ciphertext survives at rest (breadcrumb #2b). Idempotent +
        // resumable: a crash mid-retire leaves `wal_retire=Pending`, and the resume
        // re-runs it. The fresh plaintext (v13) active segment is kept.
        retire_disable_encrypted_wal(&self.wal)?;
        mark_wal_retire_complete(&manager)?;

        // Index + checkpoint: unwrap every `AEIX` index file back to bare plaintext
        // under the index DEK, then record completion (breadcrumb #3).
        unwrap_disable_index_files(&manager, &current_source, algorithm, self.key_derivation)?;
        mark_index_complete(&manager)?;

        // Cold: unwrap every `ACV1` stored value back to bare on the live (encrypted)
        // cold store, then record completion (breadcrumb #4). Byte-preserving; full
        // plaintext cold reads resume at the next open().
        if cold_in_scope {
            let tiered = self.historical.read().tiered_storage_arc().ok_or_else(|| {
                Error::FailedPrecondition(
                    "cold tier vanished between precondition check and migration".to_string(),
                )
            })?;
            tiered.cold_storage().unwrap_encrypted_cold_values()?;
            mark_cold_complete(&manager)?;
        }

        // === Step 3: flip the authority to DISABLED BEFORE clearing (binding order) ==
        // (breadcrumb #5) A crash after this but before the clear resumes via
        // `resume_pending_disable`. The authority stayed `enabled` through every
        // unwrap above so a mid-disable crash could still decrypt; flipping it to
        // `disabled` is the commit point.
        write_encryption_state_durable(manager.base_path(), &disabled_state())?;

        // === Step 4: clear the ledger (breadcrumb #6) ================================
        clear_rotation_state(&manager);

        Ok(DisableReport {
            wal_migrated: true,
            index_migrated: true,
            checkpoint_migrated: true,
            cold_migrated: cold_in_scope,
        })
    }

    /// Resume an interrupted encrypted → plaintext disable migration at `open()`
    /// time, if one is pending (Issue #3616 PR4) — the mirror of
    /// [`resume_pending_enable`](AletheiaDB::resume_pending_enable).
    ///
    /// By the time this runs at startup the pre-replay
    /// [`install_pending_disable_wal_keyring`](crate::db::rotation::install_pending_disable_wal_keyring)
    /// hook has already installed the decrypt keyring when the on-disk WAL was still
    /// encrypted, so the replay read decrypted correctly; here we finish any
    /// still-pending WAL uninstall + retire, unwrap the index inline (BEFORE the
    /// index directory is read back), and — once every non-WAL layer is settled and
    /// there is no cold work to defer — flip the authority to `disabled` and clear
    /// the ledger. Cold is deferred to
    /// [`resume_pending_disable_cold`](AletheiaDB::resume_pending_disable_cold),
    /// which runs after the cold store is wired.
    ///
    /// **Guarded no-op:** returns `Ok(())` immediately when no durable
    /// pending-disable ledger exists (the common startup path).
    pub(crate) fn resume_pending_disable(&self) -> Result<()> {
        let Some(manager) = self.persistence_manager.as_ref() else {
            return Ok(());
        };
        let Some(view) = read_disable_ledger(manager)? else {
            return Ok(());
        };
        let algorithm = self.disable_algorithm();

        // Fail-closed KCV check (Issue #3620): BEFORE any unwrap pass, verify the
        // decrypt MEK re-derived from the recorded (to-be-retired) source matches
        // the KCV the disable stamped. Without it, a source secret changed
        // out-of-band since the disable started would only surface as a cryptic
        // downstream AEAD failure when the index/cold unwrap tries the wrong key;
        // the KCV turns that into a precise, actionable error with the ledger
        // RETAINED so a later open() with the correct secret resumes. A no-op for
        // a legacy ledger without a KCV (preserves prior behavior).
        verify_resumed_source_kcv(
            &view.current_source,
            view.mek_kcv.as_deref(),
            self.key_derivation,
        )?;

        // WAL: ensure the live WAL is plaintext, then retire the encrypted tail.
        // The pre-read hook may have (re-)installed the decrypt keyring so the
        // replay read could decrypt; if the WAL is currently encrypted, uninstall it
        // now so the end state is plaintext. Driven by `wal_retire` not yet
        // Complete, so a crash after a full retire is a clean no-op here.
        if view.wal_encrypted_on_disk() {
            if self.wal.is_encrypted() {
                self.wal
                    .uninstall_wal_keyring()
                    .map_err(map_wal_uninstall_err)?;
            }
            mark_wal_complete(manager)?;
            // Lossless: the original disable ran a synchronous persist BEFORE
            // writing this ledger, so the durable index snapshot holds every record,
            // and startup already read every WAL segment into memory
            // (`startup_wal_entries`) before this runs — deleting the encrypted
            // segment FILES here cannot lose an in-memory entry.
            retire_disable_encrypted_wal(&self.wal)?;
            mark_wal_retire_complete(manager)?;
        }

        // Index + checkpoint: complete the `AEIX` → plaintext unwrap pass INLINE,
        // BEFORE the caller reads the index directory back (`open()` runs this before
        // `load_indexes`). Idempotent — a crash mid-pass left a mix of `AEIX` +
        // plaintext files, and re-running unwraps only the remaining `AEIX` ones. The
        // manager was built PLAINTEXT on this startup (the disable end state), so the
        // subsequent index load reads the now-bare files correctly.
        if view.index_pending || view.checkpoint_pending {
            unwrap_disable_index_files(
                manager,
                &view.current_source,
                algorithm,
                self.key_derivation,
            )?;
            mark_index_complete(manager)?;
        }

        // Re-read the ledger to reflect the completions just recorded, then decide on
        // the flip from the FRESH per-field state. If any non-WAL layer is still
        // `Pending` it can only be cold: the cold store is not wired at this point in
        // `open()` (it is constructed AFTER index load), so DEFER the cold unwrap +
        // the authority flip + the ledger clear to `resume_pending_disable_cold`.
        // Leaving the ledger present is the binding-order guarantee: the authority is
        // not flipped until every layer, cold included, is settled.
        let Some(fresh) = read_disable_ledger(manager)? else {
            return Ok(());
        };
        if !fresh.non_wal_layers_settled() {
            return Ok(());
        }

        // Every non-WAL layer is settled and there is no cold work to defer: flip the
        // authority to `disabled` BEFORE clearing the ledger (idempotent if already
        // flipped — the flip→clear-gap resume case).
        write_encryption_state_durable(manager.base_path(), &disabled_state())?;
        clear_rotation_state(manager);
        Ok(())
    }

    /// Finish an interrupted disable migration's COLD layer at `open()` time, once
    /// the cold store has been wired onto `self.historical` (Issue #3616 PR4) — the
    /// mirror of [`resume_pending_enable_cold`](AletheiaDB::resume_pending_enable_cold).
    ///
    /// [`resume_pending_disable`](AletheiaDB::resume_pending_disable) runs before the
    /// cold tier is constructed, so it cannot unwrap cold values; it DEFERS the cold
    /// unwrap, the authority flip, and the ledger clear to this method. This
    /// preserves the binding order — the authority is flipped to `disabled` only
    /// after **every** layer (cold included) is settled.
    ///
    /// The cold store is built under the disable decrypt cold DEK on this startup
    /// (see [`disable_resume_ciphers`](crate::db::rotation::disable_resume_ciphers)),
    /// so [`unwrap_encrypted_cold_values`](crate::storage::redb_cold_storage::RedbColdStorage::unwrap_encrypted_cold_values)
    /// can decrypt each `ACV1` value and rewrite it bare. Idempotent / resumable: an
    /// already-bare value is skipped.
    ///
    /// # ⚠️ Cold reads on the resuming session require one more reopen
    ///
    /// Unlike the WAL and index layers (whose resumed session is fully usable), the
    /// COLD layer has a sharp edge: this method unwraps the `ACV1` values to bare on
    /// a cold store that STILL CARRIES the decrypt keyring (there is no live
    /// `Some → None` cold-keyring uninstall). The cold read path decrypts by keyring
    /// presence — a bare value read through a keyring'd store is treated as legacy
    /// bare-ciphertext and fails to decrypt. So while this method durably completes
    /// the disable (values bare on disk, authority flipped to `disabled`, ledger
    /// cleared), **cold value reads on THIS resuming session will fail** until the
    /// database is reopened once more — the next `open()` reads the `disabled`
    /// authority and builds a PLAINTEXT cold store that reads the bare values
    /// correctly. This mirrors the driver's loud reopen contract; a crashed disable
    /// with a cold tier therefore wants one extra reopen to be fully usable. (WAL /
    /// index resumes need no such extra reopen.)
    ///
    /// **Guarded no-op:** returns `Ok(())` when no pending-disable ledger exists or
    /// its cold layer is not `Pending`.
    pub(crate) fn resume_pending_disable_cold(&self) -> Result<()> {
        let Some(manager) = self.persistence_manager.as_ref() else {
            return Ok(());
        };
        let Some(view) = read_disable_ledger(manager)? else {
            return Ok(());
        };
        if !view.cold_pending {
            return Ok(());
        }

        // Cold is Pending but the store is not wired: the ledger claims a cold tier
        // that this open() did not construct. Fail closed rather than flip the
        // authority while `ACV1` values remain encrypted under a to-be-dropped key.
        let tiered = self.historical.read().tiered_storage_arc().ok_or_else(|| {
            Error::FailedPrecondition(
                "pending disable ledger records a cold layer, but no cold tier is configured on \
                 this open(); reopen with the cold tier enabled so the migration can complete"
                    .to_string(),
            )
        })?;
        tiered.cold_storage().unwrap_encrypted_cold_values()?;
        mark_cold_complete(manager)?;

        // Every layer is now settled: binding order — flip the authority BEFORE
        // clearing the ledger (idempotent if already flipped).
        write_encryption_state_durable(manager.base_path(), &disabled_state())?;
        clear_rotation_state(manager);
        Ok(())
    }

    /// Fail LOUDLY at startup when an interrupted disable recorded a cold layer as
    /// `Pending` but this `open()` will NOT construct a cold tier (Issue #3616 PR4)
    /// — the mirror of
    /// [`fail_if_pending_enable_cold_without_tier`](AletheiaDB::fail_if_pending_enable_cold_without_tier).
    ///
    /// Converts the silent-limbo case (cold still `Pending` →
    /// `non_wal_layers_settled() == false` → authority never flips) into an
    /// actionable `FailedPrecondition`. Called on the startup branch that does NOT
    /// build a cold tier. A guarded no-op when no pending-disable ledger exists or
    /// its cold layer is not `Pending`.
    pub(crate) fn fail_if_pending_disable_cold_without_tier(&self) -> Result<()> {
        let Some(manager) = self.persistence_manager.as_ref() else {
            return Ok(());
        };
        let Some(view) = read_disable_ledger(manager)? else {
            return Ok(());
        };
        if view.cold_pending {
            return Err(Error::FailedPrecondition(
                "pending disable ledger records a cold layer, but no cold tier is configured on \
                 this open(); reopen with the cold tier enabled so the migration can complete"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
