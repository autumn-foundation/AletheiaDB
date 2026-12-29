//! Index-layer key rotation orchestration (Issue #488).
//!
//! Wires the index re-encryption engine
//! ([`IndexKeyRotation`](crate::storage::index_persistence::IndexKeyRotation))
//! into [`AletheiaDB`] behind a synchronous API. A rotation:
//!
//! 1. sources the current MEK (from the retained startup config) and the new
//!    MEK (from the caller-supplied key source), derives both index DEKs, and
//!    refuses if they are equal (rotating to the same key is a no-op that risks
//!    nonce reuse) or if encryption / index persistence is not configured;
//! 2. adds the new generation to the persistence manager's live keyring — so
//!    reads immediately dispatch on each file's header `key_version` and writes
//!    stamp the new version — and records a durable `rotation.state` breadcrumb;
//! 3. re-encrypts every old-key index file to the new key, atomically per file;
//! 4. verifies zero old-key files remain, retires the old generation, and
//!    removes the breadcrumb.
//!
//! A crash mid-rotation leaves the breadcrumb and a mix of old/new files;
//! [`resume_pending_rotation`] re-runs the idempotent pass on the next startup.
//!
//! ## v1 scope / limitations
//!
//! * **Index layer only — and ONLY when it is the sole encrypted-at-rest
//!   surface.** All per-layer DEKs (WAL, index, cold, checkpoint) derive from a
//!   single MEK. Re-encrypting only the index tree to a *new* MEK would leave
//!   the WAL/checkpoint/cold files under the old MEK's DEKs; a subsequent
//!   key-provider switch would render them undecryptable. To make that
//!   impossible, [`rotate_index_keys`](AletheiaDB::rotate_index_keys)
//!   **hard-refuses** (with
//!   [`RotationError::UnsupportedWhileEncryptedLayersPresent`]) whenever the
//!   WAL, cold storage, or a checkpoint is encrypted under the current MEK.
//!   Full-MEK rotation across every layer (which would also re-key the WAL,
//!   cold, and checkpoint files, so switching the provider is safe) is a
//!   documented follow-up; **there is no supported operator action that changes
//!   the `key_provider` config after an index-only rotation.**
//! * The rotation is driven synchronously and expects the caller to quiesce
//!   heavy index persistence for its duration; live reads stay correct
//!   throughout (keyring dispatch), and any concurrent index write uses the new
//!   generation (the manager's keyring is already switched). A concurrent index
//!   persist can leave a file under an unrecognized `key_version` that wedges
//!   the rotation fail-closed ([`RotationError::ForeignKeyVersionFile`]).
//! * A durable, ordered `rotation.state` breadcrumb (fsync'd, then fsync'd
//!   parent dir, published BEFORE the first re-encrypted file) records that a
//!   rotation is in flight so an *interrupted* one resumes on the next startup.
//!   A second rotation started while a breadcrumb exists is refused
//!   ([`RotationError::AlreadyInProgress`]) — resume or cancel the pending one.
//! * **Cancel (rollback) covers the index/checkpoint layer only.** The reverse
//!   pass drives only [`IndexKeyRotation`]; the full-MEK forward path's WAL /
//!   cold / subject-keyring passes have no counterpart. So a cancel is refused
//!   ([`RotationError::UnsupportedCancelWithRekeyedLayers`]) whenever the pending
//!   ledger records one of those layers as anything but `Skipped`, leaving the
//!   ledger untouched for a roll-FORWARD [`resume_pending_rotation`] instead —
//!   rather than reporting a successful rollback over a split-key database
//!   (Issue #3783).
//! * Audit events (`key.rotation.*`) are emitted through the
//!   [`EncryptionManager`](crate::encryption::EncryptionManager)'s configured
//!   audit logger (Issue #489), honoring the `[encryption.audit]` config; no key
//!   material is ever logged.

use std::sync::Arc;
use std::time::Instant;

use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::core::error::{Error, Result, StorageError};
use crate::db::AletheiaDB;
use crate::db::encryption_state::{
    EncryptionState, algorithm_from_token, algorithm_token, read_encryption_state,
    write_encryption_state_durable,
};
use crate::encryption::audit::{AuditEvent, EncryptionAuditLogger};
use crate::encryption::cipher::Cipher;
use crate::encryption::config::{EncryptionConfig, KeyProviderConfig};
use crate::encryption::factory::Algorithm;
use crate::encryption::factory::create_cipher;
use crate::encryption::key_derivation::{KeyDerivation, KeyDerivationAlgorithm};
use crate::encryption::wal_encryption::WalKeyring;
use crate::storage::index_persistence::common::{ENC_INDEX_KEY_VERSION_V1, IndexKeyring};
use crate::storage::index_persistence::reencrypt::DecryptProbeReport;
use crate::storage::index_persistence::{
    IndexKeyRotation, IndexPersistenceManager, RotationError, RotationProgress, RotationStatus,
};
use crate::storage::redb_cold_storage::RedbColdStorage;
use crate::storage::wal::concurrent_system::ConcurrentWalSystem;

/// Summary of a completed index key rotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RotationReport {
    /// Previous (retired) key version.
    pub old_version: u32,
    /// New (now current) key version.
    pub new_version: u32,
    /// Encrypted index files considered.
    pub files_total: usize,
    /// Files re-encrypted to the new key.
    pub files_reencrypted: usize,
    /// Files skipped (already at the new key).
    pub files_skipped: usize,
    /// Wall-clock duration of the rotation, in milliseconds.
    pub duration_ms: u64,
}

fn rotation_err(e: RotationError) -> Error {
    match e {
        RotationError::NotConfigured => StorageError::InconsistentState {
            reason: "index encryption is not configured; cannot rotate keys".to_string(),
        }
        .into(),
        RotationError::KeyProvider(msg) => StorageError::KeyProvider(msg).into(),
        // A refused cancel (Issue #3783) is an operator-precondition failure, not
        // a storage fault: the database is untouched and the remedy is a different
        // command (`--resume`). Surfaced as `FailedPrecondition` so it classifies
        // alongside the module's other actionable refusals (e.g.
        // `fail_if_pending_subject_keyring_without_crypto_shred`).
        refused @ RotationError::UnsupportedCancelWithRekeyedLayers { .. } => {
            Error::FailedPrecondition(refused.to_string())
        }
        other => StorageError::PersistenceError(other.to_string()).into(),
    }
}

/// Reduce a rotation failure to a stable, key-safe category token for the audit
/// log (Issue #488 P2.2).
///
/// Mirrors [`error_category`](crate::encryption::manager) for key-load failures:
/// the audit path must never carry a raw error `Display`, which a future error
/// variant could populate with a key-source path or other sensitive context. It
/// records only this opaque category, never the full error string.
fn rotation_failure_category(e: &Error) -> &'static str {
    use crate::core::error::StorageError as SE;
    match e {
        Error::Storage(SE::KeyProvider(_)) => "key_provider",
        Error::Storage(SE::InconsistentState { .. }) => "not_configured",
        Error::Storage(SE::IoError(_)) => "io_error",
        // Everything else (re-encryption / verification failures surfaced as
        // PersistenceError, cross-layer refusals, foreign-key wedges, etc.)
        // reduces to a single generic token — never the raw message.
        _ => "rotation_failed",
    }
}

/// Source an MEK from a key-provider config (no key material is logged).
///
/// Delegates to the central [`KeyProviderConfig::build_provider`] dispatch
/// (Issue #3587) so every provider backend — file, env, passphrase, KMS, Vault
/// — is constructed in exactly one place.
fn load_mek(cfg: &KeyProviderConfig) -> std::result::Result<Zeroizing<[u8; 32]>, RotationError> {
    let provider = cfg
        .build_provider()
        .map_err(|e| RotationError::KeyProvider(e.to_string()))?;
    provider
        .get_mek()
        .map_err(|e| RotationError::KeyProvider(e.to_string()))
}

/// Statically refuse rotating TO a key source the durable breadcrumb cannot
/// round-trip on this build (Issue #3587, relaxed by Issue #3620).
///
/// Since #3620 the `version=3` ledger serializes the FULL (non-secret)
/// [`KeyProviderConfig`] via serde, so passphrase/KMS/Vault sources DO
/// round-trip and resume — they are accepted here. The refusal is retained
/// **only** for a build compiled WITHOUT the `serde` feature, whose ledger can
/// still only persist the two-string File/Env reference: there, a secret-backed
/// source is refused fail-closed on its variant alone, BEFORE any
/// `load_mek`/network call, so an unreachable KMS/Vault surfaces the clean
/// refusal rather than a transport error. (Every gate/CI config — default and
/// `--all-features` — compiles serde in, so the relaxed path is the real one.)
fn refuse_unsupported_new_source(new_source: &KeyProviderConfig) -> Result<()> {
    match new_source {
        KeyProviderConfig::File { .. } | KeyProviderConfig::Env { .. } => Ok(()),
        KeyProviderConfig::PassphraseFile { .. }
        | KeyProviderConfig::Kms { .. }
        | KeyProviderConfig::Vault { .. } => {
            #[cfg(feature = "serde")]
            {
                // The v3 ledger round-trips the full config; resume re-derives
                // the MEK via `build_provider().get_mek()`. Accept it.
                Ok(())
            }
            #[cfg(not(feature = "serde"))]
            {
                let (provider_type, _) = new_source.describe();
                Err(StorageError::PersistenceError(format!(
                    "index key rotation to a {provider_type} key source requires the serde \
                     feature (the durable rotation ledger cannot round-trip it otherwise)"
                ))
                .into())
            }
        }
    }
}

/// Compute a MEK key-check value (KCV, Issue #3620 Approach C).
///
/// Returns the first 8 bytes of an HKDF-SHA256 subkey derived from the MEK under
/// a dedicated domain-separated context (`rotation-kcv`), rendered as lowercase
/// hex. This is a standard, non-secret KCV: HKDF is one-way, so it reveals
/// nothing about the MEK, yet two identical MEKs always yield the same value.
/// It uses only the codebase's existing [`KeyDerivation`] primitive — no new
/// crypto. The MEK never leaves `Zeroizing`.
///
/// # Threat model: operational, NOT tamper-evidence
///
/// The KCV is an **operational accidental-change detector**, not a security
/// control. The plaintext `rotation.state` ledger is **unauthenticated**: an
/// attacker who can write the file can also delete the `mek_kcv=` line, which
/// makes verification a no-op (fail-open **by design**, for back-compat with
/// legacy ledgers that carry no KCV). What actually backstops ledger integrity
/// is the layer ciphertext itself — a wrong key always fails the AEAD auth tag
/// on the WAL/index/cold data — so a tampered or deleted KCV can never cause a
/// wrong key to be *accepted*, only downgrade a precise KCV error to the same
/// loud AEAD failure that existed before this feature. The KCV's sole value is
/// turning that cryptic downstream AEAD failure into an actionable, up-front
/// "the source secret changed" message for the honest-operator case.
fn compute_mek_kcv(mek: &Zeroizing<[u8; 32]>, kdf: KeyDerivationAlgorithm) -> Result<String> {
    let subkey = KeyDerivation::new(mek.clone(), kdf)
        .derive_dek("rotation-kcv")
        .map_err(|e| rotation_err(RotationError::KeyProvider(e.to_string())))?;
    Ok(subkey.as_ref()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Verify a resumed rotation's re-derived MEK against the ledger's recorded KCV
/// (Issue #3620 Approach C). A no-op when the ledger carries no KCV (legacy
/// v1/v2 ledgers, non-serde builds, index-scope/cancel markers).
///
/// On mismatch — the source (passphrase/Vault/KMS value) yielded a DIFFERENT but
/// otherwise valid key than the rotation was started with — returns a precise,
/// actionable fail-closed error. Because this runs before any `clear_rotation_state`,
/// the ledger is retained: a later `open()` with the correct/restored secret
/// resumes losslessly.
fn verify_mek_kcv(
    ledger: &RotationLedger,
    mek: &Zeroizing<[u8; 32]>,
    kdf: KeyDerivationAlgorithm,
) -> Result<()> {
    verify_mek_kcv_value(ledger.mek_kcv.as_deref(), mek, kdf)
}

/// Constant-time compare an already-loaded MEK against an `expected` KCV string.
/// A no-op (`Ok(())`) when `expected` is `None`, so callers holding a view that
/// dropped its ledger (enable/disable resume) share the exact same fail-closed
/// semantics as [`verify_mek_kcv`] without reconstructing a `RotationLedger`.
fn verify_mek_kcv_value(
    expected: Option<&str>,
    mek: &Zeroizing<[u8; 32]>,
    kdf: KeyDerivationAlgorithm,
) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let actual = compute_mek_kcv(mek, kdf)?;
    let matches =
        actual.len() == expected.len() && bool::from(actual.as_bytes().ct_eq(expected.as_bytes()));
    if !matches {
        return Err(StorageError::InconsistentState {
            reason: "rotation.state key-check value (KCV) mismatch: the key obtained from the \
                     recorded key source does not match the key this rotation was started with. \
                     The source's secret appears to have changed out-of-band (verify the \
                     passphrase / Vault value / KMS key is unchanged). The rotation ledger is \
                     retained; re-open with the original key to resume."
                .to_string(),
        }
        .into());
    }
    Ok(())
}

/// Re-derive the MEK from a resumed enable/disable ledger's recorded key
/// `source` and verify it against the ledger's stamped `mek_kcv` (Issue #3620),
/// BEFORE any wrap/unwrap pass runs. This closes a silent split-key corruption:
/// without it a source secret that changed out-of-band between the migration's
/// start and a crash-resume would re-key the still-pending files under the
/// *new* key while the already-processed files stay under the *old* key, with
/// NO error. Mirrors the forward-rotation [`load_mek_checked`] seam.
///
/// A no-op when `mek_kcv` is `None` (legacy/absent KCV) — it does NOT even load
/// the MEK in that case — so back-compat is exact. On mismatch it returns the
/// same structured, fail-closed [`StorageError::InconsistentState`] the forward
/// path uses; the caller leaves the ledger untouched (no clear, no wrap) so a
/// later `open()` with the correct secret resumes losslessly.
pub(crate) fn verify_resumed_source_kcv(
    source: &KeyProviderConfig,
    mek_kcv: Option<&str>,
    kdf: KeyDerivationAlgorithm,
) -> Result<()> {
    if mek_kcv.is_none() {
        return Ok(());
    }
    let mek = load_mek(source).map_err(rotation_err)?;
    verify_mek_kcv_value(mek_kcv, &mek, kdf)
}

/// Verify a resumed plaintext → encrypted **enable**'s configured algorithm still
/// matches the CONCRETE algorithm the ledger pinned at enable-start, and return the
/// concrete algorithm every resume wrap/keyring-build MUST run under (Issue #3708).
///
/// `pinned` is the ledger's `algorithm` field; `config_algorithm` is the algorithm
/// this `open()` resolved from its config (possibly `Auto`). The MEK-only `mek_kcv`
/// cannot detect an algorithm change, so without this a resume on a different CPU
/// class (`Auto` → AES on one host, ChaCha on another) or after an operator TOML
/// edit would wrap the still-plaintext files under a DIFFERENT algorithm than the
/// already-wrapped ones and pin the wrong algorithm as authority — a silent
/// split-algorithm brick.
///
/// Fail-closed contract (mirrors [`verify_resumed_source_kcv`]): on a mismatch, or
/// on a legacy `None` pin (an enable ledger that predates this field — its
/// already-wrapped files' algorithm is unknowable), it returns a structured
/// [`StorageError::InconsistentState`]. The caller leaves the ledger UNTOUCHED (no
/// clear, no wrap), so a later `open()` under the original algorithm/host resumes
/// losslessly. Logs/errors carry only the (non-secret) algorithm identifier, never
/// key material.
pub(crate) fn verify_resumed_enable_algorithm(
    pinned: Option<Algorithm>,
    config_algorithm: Algorithm,
) -> Result<Algorithm> {
    match pinned {
        Some(pinned) => {
            let now = config_algorithm.resolve();
            if now == pinned {
                Ok(pinned)
            } else {
                Err(StorageError::InconsistentState {
                    reason: format!(
                        "pending enable ledger pinned AEAD algorithm {} but this open() resolves \
                         {} (the CPU class or configured `encryption.algorithm` changed since the \
                         enable started); the ledger is RETAINED and the resume REFUSED. Reopen \
                         under the original algorithm/host so the migration completes under the \
                         same cipher every already-wrapped file uses.",
                        algorithm_token(pinned),
                        algorithm_token(now),
                    ),
                }
                .into())
            }
        }
        None => Err(StorageError::InconsistentState {
            reason: "pending enable ledger has no pinned AEAD algorithm (it was written by a \
                     pre-#3708 binary); refusing to resume under a possibly-different algorithm \
                     that could split the tier. The ledger is RETAINED. Complete the migration \
                     with the original binary/host, or clear the ledger only after confirming no \
                     at-rest file was wrapped."
                .to_string(),
        }
        .into()),
    }
}

/// Re-derive the MEK recorded in a ledger's `new_source` AND verify it against
/// the ledger's KCV (Issue #3620). Every resume seam re-derives the MEK through
/// this, so a wrong/changed source key is caught precisely and fail-closed at
/// the first re-derivation — with the ledger retained (loud and resumable).
/// Identical to a bare `load_mek(&ledger.new_source)` when the ledger has no KCV
/// (legacy v1/v2 ledgers, index-scope/cancel markers), preserving prior behavior.
fn load_mek_checked(
    ledger: &RotationLedger,
    kdf: KeyDerivationAlgorithm,
) -> Result<Zeroizing<[u8; 32]>> {
    let mek = load_mek(&ledger.new_source).map_err(rotation_err)?;
    verify_mek_kcv(ledger, &mek, kdf)?;
    Ok(mek)
}

/// Attach a freshly-computed KCV to a ledger from an already-loaded MEK. A no-op
/// on a non-serde build (the two-string v2 format has no KCV field).
fn attach_kcv_from_mek(
    ledger: &mut RotationLedger,
    mek: &Zeroizing<[u8; 32]>,
    kdf: KeyDerivationAlgorithm,
) -> Result<()> {
    #[cfg(feature = "serde")]
    {
        ledger.mek_kcv = Some(compute_mek_kcv(mek, kdf)?);
    }
    #[cfg(not(feature = "serde"))]
    {
        let _ = (&mut *ledger, mek, kdf);
    }
    Ok(())
}

/// Attach a KCV to a ledger by sourcing the MEK once from `source` (used by the
/// enable/disable engines, which hold the source rather than a loaded MEK). A
/// no-op on a non-serde build.
fn attach_kcv_from_source(
    ledger: &mut RotationLedger,
    source: &KeyProviderConfig,
    kdf: KeyDerivationAlgorithm,
) -> Result<()> {
    #[cfg(feature = "serde")]
    {
        let mek = load_mek(source).map_err(rotation_err)?;
        ledger.mek_kcv = Some(compute_mek_kcv(&mek, kdf)?);
    }
    #[cfg(not(feature = "serde"))]
    {
        let _ = (&mut *ledger, source, kdf);
    }
    Ok(())
}

/// Derive the index DEK for a MEK using the shared HKDF context.
fn derive_index_dek(
    mek: Zeroizing<[u8; 32]>,
    kdf: KeyDerivationAlgorithm,
) -> std::result::Result<Zeroizing<[u8; 32]>, RotationError> {
    KeyDerivation::new(mek, kdf)
        .derive_index_dek()
        .map_err(|e| RotationError::KeyProvider(e.to_string()))
}

/// Derive the WAL DEK for a MEK using the shared HKDF context (Issue #3617).
fn derive_wal_dek(
    mek: Zeroizing<[u8; 32]>,
    kdf: KeyDerivationAlgorithm,
) -> std::result::Result<Zeroizing<[u8; 32]>, RotationError> {
    KeyDerivation::new(mek, kdf)
        .derive_wal_dek()
        .map_err(|e| RotationError::KeyProvider(e.to_string()))
}

/// Derive the cold-storage DEK for a MEK using the shared HKDF context (Issue
/// #3617 PR3).
fn derive_cold_dek(
    mek: Zeroizing<[u8; 32]>,
    kdf: KeyDerivationAlgorithm,
) -> std::result::Result<Zeroizing<[u8; 32]>, RotationError> {
    KeyDerivation::new(mek, kdf)
        .derive_cold_dek()
        .map_err(|e| RotationError::KeyProvider(e.to_string()))
}

/// HKDF component label for the crypto-shred subject-wrapping DEK (Slice 5). Must
/// match `crate::db::crypto_shred::api`'s `SUBJECT_WRAP_COMPONENT` so the rotation
/// driver re-derives the exact cipher the seal/unseal path uses.
#[cfg(feature = "audit-export")]
const SUBJECT_WRAP_COMPONENT: &str = "subject-wrap";

/// Derive the crypto-shred subject-wrapping DEK for a MEK using the shared HKDF
/// context (Slice 5). Yields HKDF info string `aletheiadb-subject-wrap-dek-v1`.
#[cfg(feature = "audit-export")]
fn derive_subject_wrap_dek(
    mek: Zeroizing<[u8; 32]>,
    kdf: KeyDerivationAlgorithm,
) -> std::result::Result<Zeroizing<[u8; 32]>, RotationError> {
    KeyDerivation::new(mek, kdf)
        .derive_dek(SUBJECT_WRAP_COMPONENT)
        .map_err(|e| RotationError::KeyProvider(e.to_string()))
}

/// Test-only fault-injection seam (Slice 5): when set, the next
/// [`AletheiaDB::rotate_subject_keyring_layer`] returns an error BEFORE the
/// re-wrap pass, simulating a crash after the ledger recorded
/// `layer.subject_keyring=pending` but before the keyring was re-wrapped. The
/// flag is cleared on read so a subsequent resume completes normally.
#[cfg(all(test, feature = "audit-export"))]
pub(crate) static FAIL_BEFORE_SUBJECT_KEYRING_REWRAP: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Force-roll the WAL under the new DEK and retire the old-generation segments
/// (Issue #3617). Shared by the forward driver and crash-resume.
///
/// Installs `new_wal_cipher` as key generation `new_key_version` on the WAL
/// keyring (so subsequent appends use the new DEK) via an atomic force-roll,
/// runs `persist_after_roll`, then deletes every sealed old-DEK segment
/// (identified by header — legacy or a different `key_version`). Idempotent: a
/// re-run seals another fresh (already-new-generation) segment and re-retires (a
/// no-op once the old tail is gone).
///
/// # Ordering (DEFECT #3617-PR2 data-loss fix)
///
/// The old sequence checkpointed only ONCE, BEFORE the ledger, then rolled and
/// retired. Any write acknowledged between that pre-ledger checkpoint and the
/// seal landed in the old active segment, was NOT in the pre-ledger snapshot,
/// and was then physically deleted by the retire — surviving only in RAM, so a
/// crash before the next periodic checkpoint lost an acknowledged write.
///
/// The fix reorders to **seal → persist_after_roll → retire**: after the seal,
/// every old-generation segment is sealed and no new old-gen data can appear
/// (fresh appends go to the new-gen active segment), so a persist here durably
/// captures ALL old-gen data into the index manifest, and the subsequent
/// header-based retire is then provably lossless. The forward driver supplies a
/// real `persist_indexes()` closure; the startup-resume path supplies a no-op
/// (indexes are not loaded yet at resume time — its safety rests on the startup
/// replay read having already captured every segment before retire runs).
fn roll_and_retire_wal(
    wal: &ConcurrentWalSystem,
    new_wal_cipher: Arc<dyn Cipher>,
    new_key_version: u32,
    persist_after_roll: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if wal.wal_keyring().is_none() {
        return Ok(());
    }
    let ring = wal.wal_keyring().expect("checked above");
    let cipher = Arc::clone(&new_wal_cipher);
    // The keyring flip runs inside the atomic seal→reopen hand-off (holding the
    // segment writer lock), so the sealed segment stays on the old DEK and
    // the fresh segment is written under the new one.
    wal.seal_active_segment_for_rotation(move || {
        ring.add_generation(new_key_version, cipher);
    })?;
    // Capture every post-checkpoint write (now sealed into an old-generation
    // segment) into the durable index snapshot BEFORE retiring old-gen segments,
    // so a retired segment never holds an un-snapshotted acknowledged write.
    persist_after_roll()?;
    wal.retire_old_generation_segments(new_key_version)?;
    Ok(())
}

/// Rewrite the durable ledger flipping `layer.wal=complete` (Issue #3617),
/// preserving every other field. A no-op when no ledger is present (already
/// cleared). Keeps the #488 P0.2 ordering: the completion is fsync'd before the
/// old generation is retired / the ledger is cleared.
pub(crate) fn mark_wal_complete(manager: &IndexPersistenceManager) -> Result<()> {
    if let Some(mut ledger) = read_rotation_state(manager)?
        && ledger.wal != LayerStatus::Complete
    {
        ledger.wal = LayerStatus::Complete;
        write_ledger(manager, &ledger)?;
    }
    Ok(())
}

/// Rewrite the durable ledger flipping `layer.cold=complete` (Issue #3617 PR3),
/// preserving every other field. A no-op when no ledger is present. Keeps the
/// #488 P0.2 ordering: the completion is fsync'd before the old cold generation
/// is retired / the ledger is cleared.
pub(crate) fn mark_cold_complete(manager: &IndexPersistenceManager) -> Result<()> {
    if let Some(mut ledger) = read_rotation_state(manager)?
        && ledger.cold != LayerStatus::Complete
    {
        ledger.cold = LayerStatus::Complete;
        write_ledger(manager, &ledger)?;
    }
    Ok(())
}

/// Rewrite the durable ledger flipping `layer.subject_keyring=complete` (Slice 5),
/// preserving every other field. A no-op when no ledger is present. Modeled on
/// [`mark_cold_complete`]: the completion is fsync'd (via `write_ledger`) before
/// the caller clears the ledger, so a crash between the re-wrap's durable save
/// and this mark re-runs the idempotent re-wrap pass on the next resume.
#[cfg(feature = "audit-export")]
pub(crate) fn mark_subject_keyring_complete(manager: &IndexPersistenceManager) -> Result<()> {
    if let Some(mut ledger) =
        read_rotation_state(manager)?.filter(|l| l.subject_keyring != LayerStatus::Complete)
    {
        ledger.subject_keyring = LayerStatus::Complete;
        write_ledger(manager, &ledger)?;
    }
    Ok(())
}

/// The four encrypted-at-rest layers a full-MEK rotation must eventually cover
/// (Issue #3617). Enumerated here so the cross-layer ledger records each
/// layer's completion explicitly, even in PR1 where only the index domain
/// actually re-encrypts.
///
/// **Checkpoint-DEK decision:** checkpoints deliberately ride the *index* file
/// format and *index* DEK. The dedicated `CHECKPOINT_DEK`/`checkpoint_cipher`
/// (`encryption/manager.rs`) are dead — no production checkpoint writer uses
/// them — so a checkpoint rotation is satisfied for free by the same
/// `IndexKeyRotation` pass that rotates the index tree. We still *derive* the
/// checkpoint DEK ([`MekKeyset`]) so the ledger can name the layer and PR2/PR3
/// have the material ready, but PR1 never encrypts under it. WAL and cold are
/// out of scope until PR2/PR3 and are recorded [`LayerStatus::Skipped`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RotationLayer {
    Index,
    Checkpoint,
    Wal,
    Cold,
}

impl RotationLayer {
    /// All four layers, in the order the driver visits them.
    const ALL: [RotationLayer; 4] = [
        RotationLayer::Index,
        RotationLayer::Checkpoint,
        RotationLayer::Wal,
        RotationLayer::Cold,
    ];
}

/// The four per-component DEKs derived from a single MEK (Issue #3617). Held
/// only in [`Zeroizing`]; `Debug` is redacted so no key byte can ever reach a
/// log, span, or error string.
struct MekKeyset {
    wal: Zeroizing<[u8; 32]>,
    index: Zeroizing<[u8; 32]>,
    cold: Zeroizing<[u8; 32]>,
    checkpoint: Zeroizing<[u8; 32]>,
}

impl std::fmt::Debug for MekKeyset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never render key material — only a redacting placeholder.
        f.debug_struct("MekKeyset")
            .field("deks", &"<redacted>")
            .finish()
    }
}

impl MekKeyset {
    /// Derive all four per-component DEKs from `mek` via the shared HKDF
    /// helpers ([`KeyDerivation`]). Foundation for full-MEK rotation: a new MEK
    /// re-derives *every* layer's DEK, which is exactly why an index-only
    /// rotation must eventually re-encrypt all layers.
    fn derive(
        mek: &Zeroizing<[u8; 32]>,
        kdf: KeyDerivationAlgorithm,
    ) -> std::result::Result<Self, RotationError> {
        let kd = KeyDerivation::new(mek.clone(), kdf);
        let map =
            |e: crate::encryption::KeyDerivationError| RotationError::KeyProvider(e.to_string());
        Ok(Self {
            wal: kd.derive_wal_dek().map_err(map)?,
            index: kd.derive_index_dek().map_err(map)?,
            cold: kd.derive_cold_dek().map_err(map)?,
            checkpoint: kd.derive_checkpoint_dek().map_err(map)?,
        })
    }

    /// The DEK for one layer. Each layer has an independent, domain-separated
    /// DEK; checkpoints are encrypted under the *index* DEK in practice (see
    /// [`RotationLayer`]), but their own derived DEK is returned here so the
    /// ledger driver reads every field.
    fn dek(&self, layer: RotationLayer) -> &Zeroizing<[u8; 32]> {
        match layer {
            RotationLayer::Index => &self.index,
            RotationLayer::Checkpoint => &self.checkpoint,
            RotationLayer::Wal => &self.wal,
            RotationLayer::Cold => &self.cold,
        }
    }
}

/// Old + new ciphers for one layer, built from a [`MekKeyset`] pair.
struct LayerCiphers {
    layer: RotationLayer,
    old: Arc<dyn Cipher>,
    new: Arc<dyn Cipher>,
}

/// Build the old→new cipher pair for every layer. Reads all four DEK fields of
/// both keysets (so the derived material is genuinely consumed, not dead), even
/// though PR1's driver only installs the index generation.
fn build_layer_ciphers(
    algorithm: Algorithm,
    old_deks: &MekKeyset,
    new_deks: &MekKeyset,
) -> Vec<LayerCiphers> {
    RotationLayer::ALL
        .iter()
        .map(|&layer| LayerCiphers {
            layer,
            old: Arc::from(create_cipher(algorithm, old_deks.dek(layer))),
            new: Arc::from(create_cipher(algorithm, new_deks.dek(layer))),
        })
        .collect()
}

/// Drive the forward re-encryption of each layer recorded in the ledger.
///
/// PR1 executes only the index domain: the index tree — and any checkpoint
/// file, which reuses the index format + index DEK — is re-encrypted by the
/// mature #488 [`IndexKeyRotation`] engine. WAL and cold are out of scope
/// (PR2/PR3); the cross-layer guard already refused a uniformly-encrypted DB,
/// so those layers hold no bytes to rewrite here and are simply recorded
/// `Skipped`.
fn drive_forward_layers(
    manager: &Arc<IndexPersistenceManager>,
    keyring: &IndexKeyring,
    old_version: u32,
    new_version: u32,
    layer_ciphers: &[LayerCiphers],
) -> Result<RotationProgress> {
    let mut progress = RotationProgress::default();
    for lc in layer_ciphers {
        match lc.layer {
            RotationLayer::Index => {
                // Install the new index generation (so live reads dispatch on
                // each file's header and writes stamp the new version), then
                // re-encrypt every old-key index file. Checkpoints ride this
                // pass (index format + index DEK).
                keyring.add_generation(new_version, Arc::clone(&lc.new));
                let engine = IndexKeyRotation::new(
                    manager.indexes_path(),
                    keyring.clone(),
                    old_version,
                    Arc::clone(&lc.old),
                    new_version,
                    Arc::clone(&lc.new),
                );
                progress = engine.re_encrypt(&mut |_| true).map_err(rotation_err)?;
                engine.complete().map_err(rotation_err)?;
            }
            RotationLayer::Checkpoint => {
                // Satisfied by the index pass above (same DEK + file format);
                // no separate work. Recorded complete in the ledger.
                //
                // INVARIANT (load-bearing for the checkpoint layer's coverage):
                // encrypted checkpoint files MUST live under
                // `manager.indexes_path()`, so the index `re_encrypt`/
                // `verify_complete` pass above (which enumerates only that tree)
                // actually rotates and verifies them. If a future checkpoint
                // writer ever emits encrypted files OUTSIDE `indexes_path()`,
                // this free-ride breaks two ways: (1) those files would not be
                // re-encrypted here, and (2) `conflicting_encrypted_layers`
                // would not see them, so the P0.1 cross-layer guard would not
                // refuse — silently stranding them under the old MEK. Such a
                // writer must add a guard entry in
                // `conflicting_encrypted_layers` (and a real re-encrypt arm
                // here), not rely on this comment.
            }
            RotationLayer::Wal | RotationLayer::Cold => {
                // Out of scope in PR1 (PR2/PR3). No re-encryption; recorded
                // Skipped. The derived DEKs (`lc.old`/`lc.new`) are ready for
                // when those engines land.
            }
        }
    }
    Ok(progress)
}

impl AletheiaDB {
    /// The encryption settings, with the source of the current master key.
    pub(crate) fn encryption_settings(&self) -> Option<EncryptionConfig> {
        self.encryption_config
            .as_ref()
            .map(|config| config.read().clone())
    }

    /// Makes `source` the current master key source of this database. A later
    /// rotation, disable, or erasure subject derives its keys from it.
    fn adopt_rotated_key(&self, source: KeyProviderConfig) {
        if let Some(config) = &self.encryption_config {
            config.write().key_provider = source;
        }
        #[cfg(feature = "audit-export")]
        self.crypto_shred.forget_wrap_cipher();
    }

    /// [`adopt_rotated_key`](Self::adopt_rotated_key), if the rotation to
    /// `source` that was pending is now finished.
    pub(crate) fn adopt_key_if_rotated(
        &self,
        manager: &IndexPersistenceManager,
        source: KeyProviderConfig,
    ) -> Result<()> {
        if !rotation_state_present(manager)? {
            self.adopt_rotated_key(source);
        }
        Ok(())
    }

    /// Classify the on-disk index files by key generation (read-only probe).
    ///
    /// Returns counts of files at the current key, at an old key, at an unknown
    /// key, and plaintext. Useful before/after a rotation and as the operator
    /// "how far along am I?" probe.
    ///
    /// # Errors
    ///
    /// Returns an error if index persistence or encryption is not configured, or
    /// if the index directory cannot be scanned.
    pub fn index_rotation_status(&self) -> Result<RotationStatus> {
        let manager = self.require_rotation_prereqs()?;
        let keyring = manager
            .keyring()
            .ok_or_else(|| rotation_err(RotationError::NotConfigured))?;
        let cipher = keyring
            .current_cipher()
            .ok_or_else(|| rotation_err(RotationError::NotConfigured))?;
        let version = keyring.current_version();
        // Status only reads headers; a single-generation engine suffices.
        let engine = IndexKeyRotation::new(
            manager.indexes_path(),
            keyring,
            version,
            cipher.clone(),
            version,
            cipher,
        );
        engine.status().map_err(rotation_err)
    }

    /// Actively probe that persisted index bodies decrypt under the live keyring
    /// (Issue #3618).
    ///
    /// [`index_rotation_status`](Self::index_rotation_status) classifies files by
    /// their `AEIX` header `key_version` only, which false-PASSes when a wrong key
    /// shares the same version number. This probe AEAD-decrypts representative
    /// index bodies (the manifest plus one file per distinct key generation) and
    /// reports which authenticated, so `encryption verify` fails on wrong key
    /// material or a corrupted body rather than trusting the header.
    ///
    /// # Errors
    ///
    /// Returns an error if index persistence or encryption is not configured, or
    /// if the index directory cannot be read. A body that does not decrypt is
    /// NOT an error here — it is recorded in
    /// [`DecryptProbeReport::decrypt_failed`] for the caller to act on.
    pub fn verify_index_decryptable(&self) -> Result<DecryptProbeReport> {
        let manager = self.require_rotation_prereqs()?;
        let keyring = manager
            .keyring()
            .ok_or_else(|| rotation_err(RotationError::NotConfigured))?;
        let cipher = keyring
            .current_cipher()
            .ok_or_else(|| rotation_err(RotationError::NotConfigured))?;
        let version = keyring.current_version();
        // The probe only reads/decrypts bodies; a single-generation engine
        // (mirroring index_rotation_status) suffices.
        let engine = IndexKeyRotation::new(
            manager.indexes_path(),
            keyring,
            version,
            cipher.clone(),
            version,
            cipher,
        );
        engine.verify_decryptable().map_err(rotation_err)
    }

    /// Rotate the index-encryption key to a new key source, re-encrypting every
    /// persisted index file from the current key to the new one.
    ///
    /// Synchronous: performs begin → re-encrypt → complete in one call. Both key
    /// generations are held for the duration so live reads stay correct, and the
    /// old generation is retired only after a verified full pass (so the old key
    /// can be safely dropped afterward).
    ///
    /// # Errors
    ///
    /// * index persistence or encryption is not configured;
    /// * another encrypted-at-rest layer (WAL / checkpoint / cold storage) is
    ///   present, so an index-only rotation would strand it
    ///   ([`RotationError::UnsupportedWhileEncryptedLayersPresent`]);
    /// * a rotation is already in progress
    ///   ([`RotationError::AlreadyInProgress`]) — resume or cancel it first;
    /// * the new key derives the same index DEK as the current key;
    /// * a key provider cannot source an MEK;
    /// * a filesystem or decryption error occurs during re-encryption.
    pub fn rotate_index_keys(&self, new_key_source: KeyProviderConfig) -> Result<RotationReport> {
        // The new key source must meet the crypto profile (ADR-0073).
        self.crypto_profile
            .check_key_provider(&new_key_source)
            .into_result()?;
        let manager = self.require_rotation_prereqs()?;
        let enc_cfg = self
            .encryption_settings()
            .ok_or_else(|| rotation_err(RotationError::NotConfigured))?;

        // P0.1 cross-layer guard: refuse an index-only rotation while any OTHER
        // layer is still encrypted under the current MEK — rotating the index
        // alone to a new MEK and switching the provider would leave those layers
        // undecryptable. Checked BEFORE the breadcrumb so a refused rotation
        // leaves no state behind.
        let conflicting = self.conflicting_encrypted_layers();
        if !conflicting.is_empty() {
            let err = rotation_err(RotationError::UnsupportedWhileEncryptedLayersPresent {
                layers: conflicting.join(", "),
            });
            self.log_rotation_failure(&manager, &err);
            return Err(err);
        }

        remove_finished_ledger(manager.base_path())?;

        // P0.3 refuse-if-in-progress: a lingering breadcrumb means a prior
        // rotation was interrupted. Starting a second one (which would reuse the
        // same new_version number) risks stranding files under a foreign key.
        // Offer resume/cancel instead.
        if rotation_state_present(&manager)? {
            let err = rotation_err(RotationError::AlreadyInProgress);
            self.log_rotation_failure(&manager, &err);
            return Err(err);
        }

        // The rotation knows only the full files.
        self.leave_incremental_saves()?;
        let started = Instant::now();
        let report = self.run_rotation(&manager, &enc_cfg, &new_key_source, started);

        // Emit through the encryption manager's configured audit logger (Issue
        // #489 / #488 P2.3), honoring `[encryption.audit]`. Never logs key
        // material; failures reduce to a key-safe category (P2.2).
        match &report {
            Ok(r) => {
                self.emit_rotation_audit(&AuditEvent::RotationCompleted {
                    new_version: r.new_version,
                    duration_ms: r.duration_ms,
                });
            }
            Err(e) => self.log_rotation_failure(&manager, e),
        }
        report
    }

    /// Emit a rotation audit event through the encryption manager's real,
    /// configured audit logger (Issue #488 P2.3), or nowhere if encryption is
    /// not configured. Keeps every `key.rotation.*` event on the one logger with
    /// the operator's configured level/destination/instance id.
    fn emit_rotation_audit(&self, event: &AuditEvent) {
        if let Some(mgr) = &self.encryption_manager {
            mgr.audit_logger().log(event);
        }
    }

    /// Emit a `RotationFailed` audit event carrying only a key-safe category
    /// token (never the raw error text), through the configured logger.
    fn log_rotation_failure(&self, manager: &Arc<IndexPersistenceManager>, e: &Error) {
        self.emit_rotation_audit(&AuditEvent::RotationFailed {
            version: manager.keyring().map(|k| k.current_version()).unwrap_or(0),
            error: rotation_failure_category(e).to_string(),
        });
    }

    /// Names of the encrypted-at-rest layers, OTHER than the index, currently
    /// active under the DB's single MEK (Issue #488 P0.1). Empty when the index
    /// is the sole encrypted surface — the only case an index-only key rotation
    /// is safe. Never exposes ciphers or key material.
    fn conflicting_encrypted_layers(&self) -> Vec<&'static str> {
        // Full-MEK rotation now covers every encrypted-at-rest layer (Issue
        // #3617): the index/checkpoint tree (PR1), the WAL (PR2, checkpoint →
        // force-roll under the new WAL DEK → truncate the old segments), and the
        // cold/redb tier (PR3, transactional bulk re-encrypt of every stored
        // value). None of them is a cross-layer conflict any more, so a uniformly
        // encrypted database rotates fully and this returns empty.
        //
        // Retained as the extension point the P0.1 guard consults: a FUTURE
        // encrypted-at-rest layer with no rotation support MUST push its name here
        // (and be re-encrypted by the driver) rather than silently stranding its
        // bytes under the old MEK after a provider switch.
        Vec::new()
    }

    /// Prerequisite check shared by status and rotate: index persistence must be
    /// enabled and encryption configured.
    fn require_rotation_prereqs(&self) -> Result<Arc<IndexPersistenceManager>> {
        let manager =
            self.persistence_manager
                .as_ref()
                .ok_or_else(|| StorageError::InconsistentState {
                    reason: "index persistence is not enabled; cannot rotate keys".to_string(),
                })?;
        if manager.keyring().is_none() {
            return Err(rotation_err(RotationError::NotConfigured));
        }
        Ok(Arc::clone(manager))
    }

    /// Cancel a pending (interrupted) index key rotation, rolling every
    /// already-migrated file back to the old key and retiring the new generation
    /// (Issue #488 P1.2).
    ///
    /// Crash-safe: a durable `direction=cancel` breadcrumb is published BEFORE
    /// the reverse pass begins, so an interrupted cancel resumes as a *cancel*
    /// on the next startup (rolling back to the old key) rather than rolling
    /// forward. Requires a rotation to be pending
    /// ([`RotationError::NotInProgress`] otherwise).
    ///
    /// # Arbitrary version transitions (Issue #3680)
    ///
    /// The generation to roll BACK to is derived from the pending ledger
    /// ([`RotationLedger::rotation_old_version`]), not assumed to be the base
    /// version. Cancelling the *second* (or n-th) rotation of a database — a
    /// `v2 → v3` pass, say — therefore rolls back to `v2`, the same authority
    /// [`resolve_provisioned_key_version`] uses to provision the startup keyring.
    /// Previously this was hard-coded to the base version, so any rotation other
    /// than the first `v1 → v2` cancelled into a keyring holding the wrong
    /// generation number: the un-migrated old-key files (stamped `v2`) matched no
    /// live generation and the reverse pass failed to decrypt them.
    ///
    /// An `enable` / `disable` migration ledger is NOT a rotation and is refused
    /// with [`RotationError::NotInProgress`] — its `new_version` does not mean
    /// `old + 1` (see [`RotationDirection::Disable`]), so driving it through the
    /// reverse rotation pass would target a bogus generation.
    ///
    /// # Scope: index/checkpoint ONLY — other re-keyed layers are refused (#3783)
    ///
    /// This drives exactly one engine, the index/checkpoint
    /// [`IndexKeyRotation`] reverse pass. A full-MEK forward rotation (#3617) also
    /// re-keys the WAL, the cold (redb) tier, and the crypto-shred subject
    /// keyring, and **none of those has a reverse pass**. So when the pending
    /// ledger records any of `layer.wal` / `layer.cold` /
    /// `layer.subject_keyring` as something other than `Skipped`, the cancel is
    /// **refused** with
    /// [`RotationError::UnsupportedCancelWithRekeyedLayers`] naming those layers,
    /// before anything is touched — the pending forward ledger is left
    /// byte-identical so the operator can roll FORWARD with
    /// [`resume_pending_index_rotation`](Self::resume_pending_index_rotation)
    /// instead (idempotent across every layer), keeping the old key available
    /// until it completes.
    ///
    /// Previously the cancel ran the index reverse pass regardless, cleared the
    /// ledger, and returned `Ok`, telling the operator the new key was never
    /// adopted while the WAL / cold / subject-keyring bytes were still on it —
    /// discarding the new key then made them permanently undecryptable. An
    /// index-only rotation (every non-index layer `Skipped`) is exactly what the
    /// reverse pass does cover, so it still cancels normally.
    ///
    /// # Errors
    ///
    /// * no rotation is pending (including when only an enable/disable migration
    ///   ledger is present);
    /// * the pending rotation already re-keyed a layer this reverse pass cannot
    ///   roll back ([`RotationError::UnsupportedCancelWithRekeyedLayers`]);
    /// * the breadcrumb is corrupt or its recorded key source cannot be sourced;
    /// * a filesystem or decryption error occurs during the reverse pass.
    pub fn cancel_pending_rotation(&self) -> Result<RotationReport> {
        let manager = self.require_rotation_prereqs()?;
        let enc_cfg = self
            .encryption_settings()
            .ok_or_else(|| rotation_err(RotationError::NotConfigured))?;

        remove_finished_ledger(manager.base_path())?;
        let Some(pending) = read_rotation_state(&manager)? else {
            return Err(rotation_err(RotationError::NotInProgress));
        };
        // An enable/disable migration ledger rides the same file but is NOT a
        // rotation (its `new_version` is not `old + 1`), so it has no old
        // generation to roll back to. Refuse rather than cancel it as a rotation.
        if matches!(
            pending.direction,
            RotationDirection::Enable | RotationDirection::Disable
        ) {
            return Err(rotation_err(RotationError::NotInProgress));
        }

        // Issue #3783: the reverse pass below drives ONLY the index/checkpoint
        // engine. If the interrupted forward rotation already moved the WAL, the
        // cold tier, or the crypto-shred subject keyring onto the new key, rolling
        // the index back would leave the database split-key while reporting
        // success. Refuse LOUDLY instead — before any keyring generation is
        // installed and before the cancel marker is published, so a refused cancel
        // leaves the pending forward ledger byte-identical for `--resume`.
        let blocked = pending.unrollbackable_layers();
        if !blocked.is_empty() {
            let err = rotation_err(RotationError::UnsupportedCancelWithRekeyedLayers {
                layers: blocked.join(", "),
            });
            self.log_rotation_failure(&manager, &err);
            return Err(err);
        }

        let started = Instant::now();
        let keyring = manager
            .keyring()
            .ok_or_else(|| rotation_err(RotationError::NotConfigured))?;
        // The keyring's current generation is the one written by the interrupted
        // forward pass; the *old* generation to roll back to is `enc_cfg`.
        let old_dek = derive_index_dek(
            load_mek(&enc_cfg.key_provider).map_err(rotation_err)?,
            enc_cfg.key_derivation,
        )
        .map_err(rotation_err)?;
        let old_cipher: Arc<dyn Cipher> = Arc::from(create_cipher(enc_cfg.algorithm, &old_dek));
        // Issue #3680: the generation being rolled back TO comes from the ledger,
        // never a hard-coded base version — a `vN → vN+1` rotation cancels back to
        // `vN` for any N, not just `v1`.
        let old_version = pending.rotation_old_version();

        let new_dek = derive_index_dek(
            load_mek(&pending.new_source).map_err(rotation_err)?,
            enc_cfg.key_derivation,
        )
        .map_err(rotation_err)?;
        let new_cipher: Arc<dyn Cipher> = Arc::from(create_cipher(enc_cfg.algorithm, &new_dek));
        // Ensure BOTH generations are live so the reverse pass can read new-key
        // files and re-stamp them old (add_generation replaces if present).
        keyring.add_generation(old_version, Arc::clone(&old_cipher));
        keyring.add_generation(pending.new_version, Arc::clone(&new_cipher));

        // Publish the cancel marker durably BEFORE rolling anything back. Derived
        // FROM the pending ledger (Issue #3783) so the per-layer statuses and the
        // #3620 `mek_kcv` survive the direction flip instead of being flattened to
        // an index-scope marker.
        write_ledger(&manager, &RotationLedger::cancel_scope(&pending))?;

        let engine = IndexKeyRotation::new(
            manager.indexes_path(),
            keyring,
            old_version,
            old_cipher,
            pending.new_version,
            new_cipher,
        );
        engine.cancel().map_err(rotation_err)?;
        clear_rotation_state(&manager);

        self.emit_rotation_audit(&AuditEvent::RotationCompleted {
            new_version: old_version,
            duration_ms: started.elapsed().as_millis() as u64,
        });

        Ok(RotationReport {
            old_version: pending.new_version,
            new_version: old_version,
            files_total: 0,
            files_reencrypted: 0,
            files_skipped: 0,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Resume an interrupted index key rotation (Issue #488), if one is pending.
    ///
    /// Thin `&self` wrapper over the free [`resume_pending_rotation`] that
    /// sources the (crate-private) persistence manager and startup encryption
    /// config from this instance, so operator surfaces (the CLI, Issue #490)
    /// can drive a manual resume without reaching into internals. Returns
    /// `Ok(None)` when no rotation was pending. Does not weaken any durability
    /// invariant — it only invokes the existing idempotent resume pass.
    ///
    /// # Errors
    ///
    /// * index persistence or encryption is not configured;
    /// * the breadcrumb is present but corrupt (fail-closed);
    /// * the recorded new key source cannot be sourced, or the pass fails.
    pub fn resume_pending_index_rotation(&self) -> Result<Option<RotationReport>> {
        let manager = self.require_rotation_prereqs()?;
        let enc_cfg = self
            .encryption_settings()
            .ok_or_else(|| rotation_err(RotationError::NotConfigured))?;
        remove_finished_ledger(manager.base_path())?;
        let rotating_to = pending_rotation_target(&manager)?;
        // Live-db resume: the index state is already loaded, so drive the WAL
        // layer with a REAL persist-before-retire closure (mirrors the forward
        // path). This keeps the resume lossless here too — the old no-op persist
        // could strand un-checkpointed writes on this path as well (Issue #3617
        // PR2). The startup path instead passes `None` and defers via
        // `finalize_resumed_wal_rotation`.
        let persist = || self.persist_indexes();
        let report = resume_pending_rotation(&manager, &enc_cfg, Some(&self.wal), Some(&persist))?;
        // Cold layer (Issue #3617 PR3): on the LIVE resume path the cold store is
        // already wired, so finish any pending cold rotation here (idempotent —
        // resumes from the redb cursor / skips already-wrapped values) and clear
        // the ledger. `resume_pending_rotation` deferred the clear while cold was
        // `Pending`. A no-op when cold is not in flight.
        if report.is_some()
            && let Some(tiered) = self.historical.read().tiered_storage_arc()
        {
            let _paused = self.pause_history_flush();
            finalize_resumed_cold_rotation(&manager, &enc_cfg, tiered.cold_storage())?;
        }
        if report.is_some() {
            finish_rotation_if_settled(&manager, &enc_cfg)?;
        }
        // Subject-keyring layer (Slice 5): the LAST layer to settle — finish any
        // pending re-wrap here (idempotent; skips already-rewrapped entries) and,
        // if it was the only remaining pending layer, clear the ledger. Runs AFTER
        // the cold finalize. A no-op when the layer is not in flight.
        #[cfg(feature = "audit-export")]
        if report.is_some() {
            finalize_resumed_subject_keyring_rotation(&manager, &enc_cfg, &self.crypto_shred)?;
        }
        if let Some(source) = rotating_to {
            self.adopt_key_if_rotated(&manager, source)?;
        }
        Ok(report)
    }

    fn run_rotation(
        &self,
        manager: &Arc<IndexPersistenceManager>,
        enc_cfg: &EncryptionConfig,
        new_key_source: &KeyProviderConfig,
        started: Instant,
    ) -> Result<RotationReport> {
        // Refuse an unsupported NEW source on its variant alone, BEFORE any
        // load_mek / network call — rotating to an unreachable KMS/Vault must
        // surface the clean refusal, not a transport error (Issue #3587).
        refuse_unsupported_new_source(new_key_source)?;
        // `remove_finished_ledger` tells a finished rotation from a pending one
        // by its key source, so the two sources must differ.
        if *new_key_source == enc_cfg.key_provider {
            return Err(rotation_err(RotationError::SameKey));
        }

        // Shared, mutable keyring handle (mutations are observed by the manager).
        let keyring = manager
            .keyring()
            .ok_or_else(|| rotation_err(RotationError::NotConfigured))?;
        // Verify the current index generation exists before doing any work.
        keyring
            .current_cipher()
            .ok_or_else(|| rotation_err(RotationError::NotConfigured))?;
        let old_version = keyring.current_version();
        let new_version = old_version + 1;

        // Load BOTH master keys and refuse an identical MEK in constant time
        // (Issue #3617). Comparing the *MEK* — not merely the index DEK — is
        // what makes a full-MEK rotation to the same key a refused no-op across
        // every layer, since a new MEK re-derives every layer's DEK. The MEKs
        // live only in `Zeroizing` and are dropped (zeroized) at scope end.
        let old_mek = load_mek(&enc_cfg.key_provider).map_err(rotation_err)?;
        let new_mek = load_mek(new_key_source).map_err(rotation_err)?;
        if bool::from(old_mek.as_ref().ct_eq(new_mek.as_ref())) {
            return Err(rotation_err(RotationError::SameKey));
        }

        // Derive old + new DEKs for ALL FOUR contexts (wal/index/cold/
        // checkpoint) from each MEK (Issue #3617 foundation). PR1 only
        // re-encrypts the index domain, so only the index generation is
        // installed into the live keyring and driven below; the wal/cold DEKs
        // are derived so PR2/PR3 install them without re-plumbing derivation.
        // No DEK ever leaves `Zeroizing`.
        let old_deks = MekKeyset::derive(&old_mek, enc_cfg.key_derivation).map_err(rotation_err)?;
        let new_deks = MekKeyset::derive(&new_mek, enc_cfg.key_derivation).map_err(rotation_err)?;
        let layer_ciphers = build_layer_ciphers(enc_cfg.algorithm, &old_deks, &new_deks);

        // Begin: record the durable v2 ledger BEFORE switching the live keyring
        // to stamp the new version, so no new-key file can ever be fsynced (via
        // a contract-violating concurrent index persist) before the ledger is on
        // stable storage — a power loss can then never strand a new-key file
        // with a lost ledger (Issue #488 P0.2, preserved per-layer for #3617).
        // The WAL layer is recorded `Pending` when it is encrypted, so crash
        // resume drives it; `write_ledger` fsyncs the file and its parent dir,
        // and only once it returns does the driver flip any keyring.
        let wal_in_scope = self.wal.is_encrypted();
        // Cold storage is in scope (Issue #3617 PR3) when encryption is
        // configured and a tiered/cold store is present — its values are under
        // the cold DEK from the same MEK and must be bulk re-encrypted.
        let cold_in_scope =
            self.encryption_manager.is_some() && self.historical.read().has_tiered_storage();
        // Subject-keyring layer (Slice 5): in scope when encryption is configured
        // AND the crypto-shred keyring holds a wrapped DEK stamped below the target
        // version (a new MEK re-derives the `subject-wrap` cipher, so those DEKs
        // must be re-wrapped). No subjects, or all already at the target, → Skipped.
        // Gated on `audit-export` (the crypto-shred module's feature); without it
        // there is no subject keyring, so the layer is never in scope.
        #[cfg(feature = "audit-export")]
        let subject_keyring_in_scope = self.encryption_manager.is_some()
            && self
                .crypto_shred
                .keyring_has_stale_wrapped_entries(new_version);
        #[cfg(not(feature = "audit-export"))]
        let subject_keyring_in_scope = false;

        // WAL-rotation invariant (Issue #3617): checkpoint BEFORE the ledger is
        // written. `persist_indexes` captures every committed entry into the
        // durable index snapshot and stamps the manifest, so once the ledger
        // exists ("a rotation is in flight") ALL pre-rotation WAL data is already
        // durable outside the WAL. Crash-resume can then retire the old-DEK
        // segments unconditionally without re-checkpointing (indexes are not
        // loaded yet at startup-resume time). Skipped for an index-only rotation,
        // preserving that path's exact behavior.
        if wal_in_scope {
            self.persist_indexes()?;
        }

        let mut forward_ledger = RotationLedger::forward_scope(
            new_version,
            new_key_source.clone(),
            wal_in_scope,
            cold_in_scope,
            subject_keyring_in_scope,
        );
        // Stamp the KCV of the new MEK (already loaded above) so a crash-resume
        // can detect a wrong/changed key at the source precisely (Issue #3620).
        attach_kcv_from_mek(&mut forward_ledger, &new_mek, enc_cfg.key_derivation)?;
        write_ledger(manager, &forward_ledger)?;
        self.emit_rotation_audit(&AuditEvent::RotationStarted {
            old_version,
            new_version,
        });

        // Drive the index/checkpoint domain through the mature #488 engine.
        let progress =
            drive_forward_layers(manager, &keyring, old_version, new_version, &layer_ciphers)?;

        // WAL layer (Issue #3617 PR2): re-key the WAL with no bulk rewrite —
        // checkpoint (persist) → force-roll under the new WAL DEK → truncate the
        // old-DEK segments. Runs after the index pass so `persist_indexes` writes
        // fresh index files under the already-installed new index generation.
        if wal_in_scope {
            let wal_new_cipher = layer_ciphers
                .iter()
                .find(|lc| lc.layer == RotationLayer::Wal)
                .map(|lc| Arc::clone(&lc.new))
                .ok_or_else(|| rotation_err(RotationError::NotConfigured))?;
            self.rotate_wal_layer(manager, wal_new_cipher, new_version)?;
        }

        // Cold layer (Issue #3617 PR3): transactional bulk re-encrypt of every
        // stored value from the old cold DEK to the new one. Runs after WAL; the
        // cold DEK is domain-separated (`"cold"` HKDF context) so there is no
        // cross-layer dependency. Completes #3617 — after this every
        // encrypted-at-rest byte decrypts under the new MEK's DEKs.
        if cold_in_scope {
            let cold_new_cipher = layer_ciphers
                .iter()
                .find(|lc| lc.layer == RotationLayer::Cold)
                .map(|lc| Arc::clone(&lc.new))
                .ok_or_else(|| rotation_err(RotationError::NotConfigured))?;
            self.rotate_cold_layer(manager, cold_new_cipher, new_version)?;
        }

        // Subject-keyring layer (Slice 5): re-wrap every per-subject wrapped DEK
        // from the old MEK's `subject-wrap` cipher to the new one. Runs at the TAIL
        // — after index/WAL/cold — so it settles last, immediately before the
        // ledger is cleared. Both MEKs are still in scope here. A no-op when the
        // keyring holds no stale-generation entries (layer recorded `Skipped`).
        #[cfg(feature = "audit-export")]
        if subject_keyring_in_scope {
            self.rotate_subject_keyring_layer(manager, enc_cfg, &old_mek, &new_mek, new_version)?;
        }

        finish_rotation(manager, enc_cfg, &forward_ledger)?;
        self.adopt_rotated_key(new_key_source.clone());

        Ok(RotationReport {
            old_version,
            new_version,
            files_total: progress.files_total,
            files_reencrypted: progress.files_reencrypted,
            files_skipped: progress.files_skipped,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Re-key the WAL layer to `new_wal_cipher` (Issue #3617 PR2), with no bulk
    /// rewrite of historical segments.
    ///
    /// Sequence (no cold storage — the only case the cross-layer guard allows a
    /// rotation through today):
    /// 1. **Checkpoint** — `persist_indexes` captures the current in-memory
    ///    state into the durable index snapshot and stamps the manifest with the
    ///    applied-watermark LSN, so all committed data below that LSN survives a
    ///    WAL truncation.
    /// 2. **Force-roll** — atomically seal the active (old-DEK) segment, advance
    ///    the WAL keyring to the new generation, and open a fresh segment written
    ///    under the new DEK.
    /// 3. **Re-checkpoint** — persist the index snapshot AGAIN, now that every
    ///    old-generation segment is sealed and no new old-gen data can appear, so
    ///    any write acknowledged between the pre-ledger checkpoint and the seal is
    ///    captured durably BEFORE its segment is retired (DEFECT #3617-PR2
    ///    data-loss fix — the old order retired it first, losing the write on a
    ///    crash before the next periodic checkpoint).
    /// 4. **Retire** — delete every sealed old-DEK segment (by header), now safe
    ///    because step 3 durably captured all their data; no old-DEK ciphertext
    ///    remains, so the old WAL DEK can be dropped after a provider switch.
    /// 5. **Complete** — flip `layer.wal=complete` in the durable ledger, but
    ///    only once no old-generation segment remains on disk (fail-safe: if a
    ///    tail could not be retired, return an error and leave it `pending` for a
    ///    later pass — never report success while a stranded old-DEK tail
    ///    survives).
    ///
    /// Assumes heavy writes are quiesced for its duration (the same contract as
    /// index rotation); an append racing the roll still recovers (durability),
    /// but full old-tail retirement assumes no post-checkpoint writes.
    fn rotate_wal_layer(
        &self,
        manager: &IndexPersistenceManager,
        new_wal_cipher: Arc<dyn Cipher>,
        new_key_version: u32,
    ) -> Result<()> {
        if !self.wal.is_encrypted() {
            return Ok(());
        }
        // Force-roll under the new DEK; the persist closure runs AFTER the seal
        // (capturing any post-checkpoint write now sealed into an old-gen
        // segment) and BEFORE the retire (DEFECT #3617-PR2 data-loss fix), so no
        // retired segment holds an un-snapshotted acknowledged write.
        roll_and_retire_wal(&self.wal, new_wal_cipher, new_key_version, || {
            self.persist_indexes()
        })?;

        // DEFECT #3617-PR2: gate completion/success on ACTUAL retirement. Mark
        // the WAL layer complete only once every old-generation segment is gone.
        // If a tail could not be retired (retire errored, or a stale old-gen
        // segment remains), the rotation did NOT complete: surface an error so
        // `run_rotation` leaves the ledger PENDING (never clears it) and never
        // reports success — the operator must NOT drop the old key; a later
        // resume finishes the retirement.
        if !self.wal.all_segments_use_key_version(new_key_version) {
            return Err(StorageError::InconsistentState {
                reason: "WAL key rotation incomplete: old-generation segment(s) remain after \
                         retirement. Rotation left pending for a later resume; do NOT drop the \
                         old key until it completes."
                    .to_string(),
            }
            .into());
        }
        mark_wal_complete(manager)?;
        Ok(())
    }

    /// Re-key the cold (redb) layer to `new_cold_cipher` (Issue #3617 PR3) by a
    /// transactional bulk re-encrypt of every stored value.
    ///
    /// Sequence:
    /// 1. **Reach the cold store** through `historical.tiered_storage_arc()`, then
    ///    DROP the `historical` guard — the redb write transactions self-serialize,
    ///    so no AletheiaDB primitive is held across the (potentially long) pass,
    ///    honoring the CLAUDE.md lock order (cold sits under `historical`).
    /// 2. **Install** the new cold DEK as generation `new_key_version`, keeping the
    ///    old generation live so a half-rotated store still reads old-generation
    ///    values under the `ACV1` wrapper dispatch.
    /// 3. **Bulk re-encrypt** every `node_versions`/`edge_versions` value to the
    ///    new generation, in redb-atomic batches, resumable via a durable redb
    ///    cursor; `flushed_lsn`/`temporal_extent` are never touched.
    /// 4. **Retire** the old generation (every value is now wrapped at the new
    ///    version), so the old cold DEK can be dropped after a provider switch.
    /// 5. **Complete** — flip `layer.cold=complete` in the durable ledger.
    ///
    /// A no-op when no cold store is configured or the cold store is unencrypted.
    fn rotate_cold_layer(
        &self,
        manager: &IndexPersistenceManager,
        new_cold_cipher: Arc<dyn Cipher>,
        new_key_version: u32,
    ) -> Result<()> {
        // Grab the cold-store handle under a brief `historical` read lock, then
        // drop the guard: the bulk pass runs WITHOUT holding `historical`.
        let Some(tiered) = self.historical.read().tiered_storage_arc() else {
            return Ok(());
        };
        let cold = tiered.cold_storage();
        if !cold.is_encrypted() {
            return Ok(());
        }
        // A flush that runs now could store a value under the old key after the
        // pass below has gone past it.
        let _paused = self.pause_history_flush();
        cold.install_cold_generation(new_key_version, new_cold_cipher)?;
        cold.reencrypt_cold_values(new_key_version)?;
        cold.retire_cold_generations(new_key_version)?;
        mark_cold_complete(manager)?;
        Ok(())
    }

    /// Re-wrap the crypto-shred subject keyring to the new MEK's `subject-wrap`
    /// cipher (Slice 5), then flip `layer.subject_keyring=complete`.
    ///
    /// A full-MEK rotation re-derives every per-component DEK, including the
    /// `subject-wrap` DEK used to wrap the random per-subject DEKs in
    /// `subject_keyring.dat`. Those wrapped DEKs are the ONLY durable copies of an
    /// active subject's key, so they must be re-wrapped under the new MEK before
    /// the operator drops the old key — otherwise the subjects (and every value
    /// sealed under them) become undecryptable. Derives the old + new
    /// subject-wrap ciphers from the two MEKs (already loaded in `run_rotation`),
    /// runs the idempotent [`CryptoShredState::rewrap_keyring`] pass (which is a
    /// no-op for erased subjects and for entries already at the target version),
    /// and marks the ledger layer complete.
    ///
    /// # Operational contract (keep the OLD MEK until this completes)
    /// Mirrors the cold layer's contract: while `layer.subject_keyring` is
    /// `Pending`, the OLD MEK must remain available (the resume derives the old
    /// subject-wrap cipher from it to unwrap the still-old-generation DEKs). A
    /// reopen under the NEW key alone mid-pass surfaces a loud AEAD failure, never
    /// silent wrong data; reopening under the OLD key lets the resume finish.
    #[cfg(feature = "audit-export")]
    fn rotate_subject_keyring_layer(
        &self,
        manager: &IndexPersistenceManager,
        enc_cfg: &EncryptionConfig,
        old_mek: &Zeroizing<[u8; 32]>,
        new_mek: &Zeroizing<[u8; 32]>,
        new_version: u32,
    ) -> Result<()> {
        #[cfg(test)]
        if FAIL_BEFORE_SUBJECT_KEYRING_REWRAP.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(StorageError::InconsistentState {
                reason: "injected fault before subject-keyring re-wrap (test)".to_string(),
            }
            .into());
        }

        let old_dek = derive_subject_wrap_dek(old_mek.clone(), enc_cfg.key_derivation)
            .map_err(rotation_err)?;
        let new_dek = derive_subject_wrap_dek(new_mek.clone(), enc_cfg.key_derivation)
            .map_err(rotation_err)?;
        let old_cipher: Arc<dyn Cipher> = Arc::from(create_cipher(enc_cfg.algorithm, &old_dek));
        let new_cipher: Arc<dyn Cipher> = Arc::from(create_cipher(enc_cfg.algorithm, &new_dek));

        self.crypto_shred
            .rewrap_keyring(old_cipher.as_ref(), &new_cipher, new_version)
            .map_err(|e| rotation_err(RotationError::KeyProvider(e.to_string())))?;
        mark_subject_keyring_complete(manager)?;
        Ok(())
    }
}

// ── Durable rotation-state breadcrumb (crash-resume) ─────────────────
//
// A tiny line-based file under the data dir recording that a rotation is in
// flight, its direction (forward re-encrypt, or reverse cancel), and the new
// key source needed to reconstruct the new cipher on resume. No key material is
// written — only the source *reference* (a file path or env var name), the
// version number, and the direction. The file is written DURABLY and ORDERED
// (temp → fsync → rename → parent-dir fsync) so a power loss can never strand a
// re-encrypted file with a lost breadcrumb (Issue #488 P0.2).

/// Direction of an in-flight rotation recorded in the breadcrumb (Issue #488
/// P1.2). Forward drives re-encrypt→complete; `Cancel` drives the reverse pass
/// (roll every migrated file back to the old key) so an interrupted cancel
/// resumes as a cancel instead of rolling forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RotationDirection {
    Forward,
    Cancel,
    /// A plaintext → encrypted **enable** migration (Issue #3616 PR3). Recorded
    /// on the same cross-layer ledger as a rotation, but distinguished by this
    /// direction so the rotation resume paths (which assume an already-encrypted
    /// old→new generation, gated on `encryption.enabled`) never touch an enable
    /// ledger — the enable engine's own `resume_pending_enable` drives it.
    Enable,
    /// An encrypted → plaintext **disable** migration (Issue #3616 PR4) — the
    /// mirror of [`Enable`](RotationDirection::Enable). Recorded on the same
    /// cross-layer ledger, but distinguished by this direction so the rotation
    /// resume paths (which assume an already-encrypted old→new generation) never
    /// touch a disable ledger — the disable engine's own resume drives it. On a
    /// disable ledger `new_version` / `new_source` name the CURRENT (to-be-retired)
    /// key coordinates, i.e. the key a resumed disable uses to DECRYPT each layer.
    Disable,
}

impl RotationDirection {
    fn as_str(self) -> &'static str {
        match self {
            RotationDirection::Forward => "forward",
            RotationDirection::Cancel => "cancel",
            RotationDirection::Enable => "enable",
            RotationDirection::Disable => "disable",
        }
    }
}

/// Per-layer completion status in the cross-layer ledger (Issue #3617).
///
/// The resumable engines are idempotent, so a distinct "started" state is
/// unnecessary: `Pending` means "this layer still has work", `Complete` means
/// "verified re-encrypted", `Skipped` means "not in scope for this rotation"
/// (PR1 records WAL and cold `Skipped`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerStatus {
    Pending,
    Complete,
    Skipped,
}

impl LayerStatus {
    fn as_str(self) -> &'static str {
        match self {
            LayerStatus::Pending => "pending",
            LayerStatus::Complete => "complete",
            LayerStatus::Skipped => "skipped",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(LayerStatus::Pending),
            "complete" => Some(LayerStatus::Complete),
            "skipped" => Some(LayerStatus::Skipped),
            _ => None,
        }
    }
}

/// The cross-layer rotation ledger (Issue #3617) — the `version=2` successor to
/// the #488 index-only breadcrumb.
///
/// Records the format version, the global target key version, the new key
/// SOURCE REFERENCE (never key bytes — File path / Env var name only; the same
/// constraint as #488), the rotation direction, and a per-layer completion
/// status for {index, checkpoint, wal, cold}. Written durably and ordered
/// (temp → fsync → rename → parent-dir fsync) BEFORE the live keyring flips to
/// stamp the new version, preserving the #488 P0.2 invariant per layer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RotationLedger {
    direction: RotationDirection,
    /// The global target key version being installed (was #488 `new_version`).
    new_version: u32,
    new_source: KeyProviderConfig,
    index: LayerStatus,
    checkpoint: LayerStatus,
    wal: LayerStatus,
    cold: LayerStatus,
    /// The plaintext → encrypted **enable** WAL-cleanup step (Issue #3616 PR3):
    /// after the WAL is rolled to encrypted AND the pre-enable state is durably in
    /// the encrypted (`AEIX`) index snapshot, the sealed pre-enable *plaintext*
    /// (v13) WAL segments are retired so no cleartext survives at rest. A distinct
    /// per-field breadcrumb (never positional) so a crash mid-retire re-runs it.
    /// Only ever `Pending` for an `enable` ledger with the index layer in scope
    /// (there must be a durable snapshot holding the pre-enable state before any
    /// plaintext WAL is deleted); `Skipped` for rotations and for an enable with no
    /// index snapshot.
    wal_retire: LayerStatus,
    /// MEK key-check value (Issue #3620, Approach C): a short, non-secret
    /// one-way check value of the NEW/current MEK this rotation targets.
    ///
    /// Computed as the first 8 bytes of an HKDF subkey derived from the MEK
    /// (`compute_mek_kcv`) rendered as lowercase hex. It reveals nothing about
    /// the key (HKDF is one-way) yet lets a crash-resume detect a *wrong-key*
    /// source (a passphrase/Vault/KMS value that changed out-of-band between
    /// rotation start and resume) and surface a precise, actionable error
    /// instead of a cryptic downstream AEAD failure.
    ///
    /// Persisted only in the `version=3` (serde) ledger; `None` for legacy v1/v2
    /// ledgers, for the two-string (non-serde) writer, and for the index-scope
    /// (`write_rotation_state`) / cancel markers that carry no loaded MEK. A
    /// `None` KCV makes resume verification a no-op, preserving prior behavior.
    mek_kcv: Option<String>,
    /// The crypto-shred subject-keyring re-wrap step (Slice 5): after a full-MEK
    /// rotation re-keys the index/WAL/cold layers, every per-subject wrapped DEK
    /// in `subject_keyring.dat` (still wrapped under the OLD MEK's `subject-wrap`
    /// cipher) is re-wrapped under the NEW MEK's `subject-wrap` cipher. Recorded
    /// `Pending` only for a forward rotation whose keyring holds stale-generation
    /// wrapped DEKs; `Skipped` otherwise (no subjects, all already at the target
    /// version, or for enable ledgers). A distinct per-field breadcrumb (mirroring
    /// `wal_retire` / `cold`) so a crash mid-re-wrap re-runs it. Absent in any
    /// pre-Slice-5 ledger, defaulting to `Skipped` on read.
    subject_keyring: LayerStatus,
    /// The CONCRETE (resolved) AEAD algorithm a plaintext → encrypted **enable**
    /// migration is wrapping every at-rest layer under (Issue #3708). Stamped at
    /// enable-start as `algorithm.resolve()` so `Auto` is NEVER persisted here:
    /// pinning the concrete variant lets an interrupted-enable resume detect a
    /// host/config algorithm change (a cross-CPU-class reopen where `Auto`
    /// resolves differently, or an operator TOML edit) and refuse BEFORE wrapping
    /// the remaining files under a *different* algorithm than the already-wrapped
    /// ones — the split-algorithm corruption the MEK-only `mek_kcv` cannot catch.
    ///
    /// `Some` only for a `direction=enable` ledger written by a post-#3708 binary;
    /// `None` for every rotation/disable ledger, and for a legacy enable ledger
    /// written before this field existed. A resume reading `None` on an enable
    /// ledger fails **closed** (`verify_resumed_enable_algorithm`): it cannot
    /// prove the resume host's algorithm matches what the already-wrapped files
    /// used, so it retains the ledger and refuses rather than risk a split.
    algorithm: Option<Algorithm>,
}

impl RotationLedger {
    /// The OLD (pre-rotation) key generation a `forward` / `cancel` ledger is
    /// rotating away from — the single authority both the cancel driver
    /// ([`AletheiaDB::cancel_pending_rotation`]) and startup keyring provisioning
    /// ([`resolve_provisioned_key_version`]) resolve it from (Issue #3680).
    ///
    /// A forward rotation always targets `new_version = old_version + 1`
    /// (`run_rotation`), and the currently CONFIGURED key still corresponds to the
    /// OLD generation while a rotation is pending (the provider switch happens
    /// only after a rotation COMPLETES). So the old generation is `new_version - 1`
    /// for ANY rotation of the database, not only the first `v1 → v2` one. Floored
    /// at the base version so a malformed/legacy `target_version=0` ledger can
    /// never resolve to a nonexistent generation.
    ///
    /// Only meaningful for `Forward` / `Cancel`. An `Enable` ledger records
    /// `new_version == BASE` (no prior generation) and a `Disable` ledger records
    /// the CURRENT to-be-retired version verbatim (see
    /// [`RotationDirection::Disable`]) — neither is `old + 1`, so callers must
    /// screen those directions out first (both do).
    fn rotation_old_version(&self) -> u32 {
        debug_assert!(
            matches!(
                self.direction,
                RotationDirection::Forward | RotationDirection::Cancel
            ),
            "rotation_old_version is only defined for forward/cancel ledgers",
        );
        self.new_version
            .saturating_sub(1)
            .max(ENC_INDEX_KEY_VERSION_V1)
    }

    /// The non-index layers whose recorded status BLOCKS a cancel (reverse) pass,
    /// rendered as `layer=status` pairs (Issue #3783).
    ///
    /// The cancel driver reverses only the index/checkpoint tree. A full-MEK
    /// forward rotation (#3617) also re-keys the WAL, the cold (redb) tier, and the
    /// crypto-shred subject keyring, and there is no reverse pass for any of them —
    /// so a cancel from a ledger recording ANY of those as `Pending` or `Complete`
    /// would roll the index back to the old key while leaving those layers on the
    /// new one (a split-key database) and then report success.
    ///
    /// `Pending` blocks just as `Complete` does, deliberately: the ledger cannot
    /// distinguish "the layer's pass never started" from "it was interrupted
    /// half-way", and a half-rolled WAL has already had its old-generation segments
    /// retired. Fail closed on the ambiguity — the operator rolls FORWARD instead
    /// (`--resume`), which IS symmetric and idempotent across every layer.
    ///
    /// Empty for an index-scope ledger (every non-index layer `Skipped`), which is
    /// exactly the case the reverse pass does cover, so cancelling stays available
    /// for an index-only rotation. `wal_retire` is deliberately absent: it is an
    /// enable/disable cleanup step, always `Skipped` on a rotation ledger, and
    /// names no key generation to roll back.
    fn unrollbackable_layers(&self) -> Vec<String> {
        [
            ("wal", self.wal),
            ("cold", self.cold),
            ("subject_keyring", self.subject_keyring),
        ]
        .into_iter()
        .filter(|(_, status)| !matches!(status, LayerStatus::Skipped))
        .map(|(name, status)| format!("{name}={}", status.as_str()))
        .collect()
    }

    /// The reverse (cancel) plan derived FROM the pending forward ledger being
    /// cancelled (Issue #3783).
    ///
    /// The index/checkpoint layers are reset to `Pending` because the reverse pass
    /// still has to run over them. Every OTHER per-layer status — and the `mek_kcv`
    /// — is **preserved verbatim** rather than flattened to `Skipped`/`None` the way
    /// [`index_scope`](RotationLedger::index_scope) does:
    ///
    /// * the non-index statuses are the only durable record of which layers the
    ///   interrupted forward pass had already moved onto the new key, so flattening
    ///   them would make an interrupted cancel unable to tell what still needs
    ///   undoing (and would silently erase the evidence the
    ///   [`unrollbackable_layers`](RotationLedger::unrollbackable_layers) guard
    ///   reads);
    /// * dropping `mek_kcv` would lose the #3620 wrong-key detection across a
    ///   cancel, downgrading a precise "the source secret changed" error back to a
    ///   cryptic downstream AEAD failure.
    ///
    /// In practice the guard means a cancel marker written by this binary always
    /// carries `Skipped` non-index layers — but recording the truth is what lets a
    /// future symmetric reverse pass (or a diagnosing operator) reconstruct the
    /// state, and it keeps the marker honest if the guard is ever relaxed.
    fn cancel_scope(pending: &RotationLedger) -> Self {
        Self {
            direction: RotationDirection::Cancel,
            new_version: pending.new_version,
            new_source: pending.new_source.clone(),
            // The reverse index/checkpoint pass has not run yet.
            index: LayerStatus::Pending,
            checkpoint: LayerStatus::Pending,
            // PRESERVE — never flatten: what the forward pass already re-keyed.
            wal: pending.wal,
            cold: pending.cold,
            wal_retire: pending.wal_retire,
            subject_keyring: pending.subject_keyring,
            // PRESERVE the key-check value so #3620 wrong-key detection survives.
            mek_kcv: pending.mek_kcv.clone(),
            // Enable-only (`None` on any rotation ledger); carried through so a
            // future direction that does pin one cannot lose it here.
            algorithm: pending.algorithm,
        }
    }

    /// The default PR1 cross-layer plan: index and checkpoint re-key through
    /// the index engine (checkpoints ride the index DEK), while WAL and cold
    /// are out of scope and recorded `Skipped`.
    ///
    /// Test-only since Issue #3783: the cancel driver was its last production
    /// caller and now derives its marker from the pending ledger
    /// ([`cancel_scope`](RotationLedger::cancel_scope)) instead of flattening the
    /// per-layer statuses through this constructor. Retained because the ledger
    /// tests use it to plant index-scope forward/cancel/enable/disable ledgers.
    #[cfg(test)]
    fn index_scope(
        direction: RotationDirection,
        new_version: u32,
        new_source: KeyProviderConfig,
    ) -> Self {
        Self {
            direction,
            new_version,
            new_source,
            index: LayerStatus::Pending,
            checkpoint: LayerStatus::Pending,
            wal: LayerStatus::Skipped,
            cold: LayerStatus::Skipped,
            wal_retire: LayerStatus::Skipped,
            mek_kcv: None,
            // The index-only PR1 path never re-wraps the subject keyring.
            subject_keyring: LayerStatus::Skipped,
            // Algorithm pinning is an ENABLE-only concern (Issue #3708).
            algorithm: None,
        }
    }

    /// The full-MEK cross-layer plan (Issue #3617): index + checkpoint always
    /// re-key through the index engine; the WAL is `Pending` when it is
    /// encrypted (the full-MEK driver force-rolls it), else `Skipped`; cold is
    /// `Pending` when a tiered/cold store is encrypted (PR3 bulk re-encrypts it),
    /// else `Skipped`.
    fn forward_scope(
        new_version: u32,
        new_source: KeyProviderConfig,
        wal_in_scope: bool,
        cold_in_scope: bool,
        subject_keyring_in_scope: bool,
    ) -> Self {
        let scope = |in_scope: bool| {
            if in_scope {
                LayerStatus::Pending
            } else {
                LayerStatus::Skipped
            }
        };
        Self {
            direction: RotationDirection::Forward,
            new_version,
            new_source,
            index: LayerStatus::Pending,
            checkpoint: LayerStatus::Pending,
            wal: scope(wal_in_scope),
            cold: scope(cold_in_scope),
            // A key rotation never retires pre-enable plaintext WAL (there is none).
            wal_retire: LayerStatus::Skipped,
            mek_kcv: None,
            // Slice 5: re-wrap the subject keyring when it holds stale-generation
            // wrapped DEKs (else nothing to do — record Skipped).
            subject_keyring: scope(subject_keyring_in_scope),
            // Algorithm pinning is an ENABLE-only concern (Issue #3708).
            algorithm: None,
        }
    }

    /// The plaintext → encrypted **enable** plan (Issue #3616 PR3).
    ///
    /// The WAL is ALWAYS `Pending` (an enable's whole point is to encrypt the
    /// live WAL). Index / checkpoint / cold are `Pending` only when there are
    /// bytes of that layer to wrap (`*_in_scope`), else `Skipped` — the WAL-first
    /// engine records index/checkpoint/cold `Skipped` until their bare→encrypted
    /// wrap passes land (a follow-up worker flips them to `Pending`). Callers and
    /// the resumer MUST drive off each per-field [`LayerStatus`], never a count of
    /// layers, so adding a future layer cannot silently skip migration or resume.
    fn enable_scope(
        new_version: u32,
        new_source: KeyProviderConfig,
        index_in_scope: bool,
        cold_in_scope: bool,
        algorithm: Algorithm,
    ) -> Self {
        let scope = |in_scope: bool| {
            if in_scope {
                LayerStatus::Pending
            } else {
                LayerStatus::Skipped
            }
        };
        Self {
            direction: RotationDirection::Enable,
            new_version,
            new_source,
            index: scope(index_in_scope),
            checkpoint: scope(index_in_scope),
            wal: LayerStatus::Pending,
            cold: scope(cold_in_scope),
            // Retire the pre-enable plaintext WAL only when there is an index
            // snapshot to durably hold the pre-enable state first (index in scope).
            // With no snapshot, retiring plaintext WAL could lose data, so Skip it.
            wal_retire: scope(index_in_scope),
            mek_kcv: None,
            // Enabling encryption from plaintext establishes the FIRST MEK; there
            // is no prior subject-wrap generation to re-wrap from, so the
            // subject-keyring re-wrap step never runs on an enable.
            subject_keyring: LayerStatus::Skipped,
            // Pin the CONCRETE algorithm (Issue #3708). `.resolve()` here means
            // `Auto` is never persisted, so a cross-host/config resume can detect a
            // divergence instead of silently wrapping under a different algorithm.
            algorithm: Some(algorithm.resolve()),
        }
    }

    /// The encrypted → plaintext **disable** plan (Issue #3616 PR4) — the exact
    /// mirror of [`enable_scope`](RotationLedger::enable_scope).
    ///
    /// The WAL is ALWAYS `Pending` (a disable's whole point is to strip the live
    /// WAL's encryption). Index / checkpoint / cold are `Pending` only when there
    /// are encrypted bytes of that layer to UNWRAP back to plaintext
    /// (`*_in_scope`), else `Skipped`. `new_version` / `new_source` carry the
    /// CURRENT (to-be-retired) key coordinates so a resumed disable can rebuild the
    /// DECRYPT cipher from the same recorded source.
    ///
    /// Callers and the resumer MUST drive off each per-field [`LayerStatus`] BY
    /// NAME — never a positional index or a count of layers — so a future layer
    /// added the same by-name way (e.g. the GDPR `subject_keyring` layer) composes
    /// without editing the disable path.
    //
    // Consumed in non-test builds by the disable-engine driver
    // (`write_disable_ledger` → `disable_encryption` / `resume_pending_disable`,
    // Issue #3616 PR4).
    fn disable_scope(
        current_version: u32,
        current_source: KeyProviderConfig,
        index_in_scope: bool,
        cold_in_scope: bool,
    ) -> Self {
        let scope = |in_scope: bool| {
            if in_scope {
                LayerStatus::Pending
            } else {
                LayerStatus::Skipped
            }
        };
        Self {
            direction: RotationDirection::Disable,
            new_version: current_version,
            new_source: current_source,
            index: scope(index_in_scope),
            checkpoint: scope(index_in_scope),
            wal: LayerStatus::Pending,
            cold: scope(cold_in_scope),
            // Retire the pre-disable ENCRYPTED WAL only when there is an index
            // snapshot to durably hold the decrypted state first (index in scope) —
            // the mirror of the enable retire guard. With no snapshot, retiring the
            // encrypted WAL could lose data, so Skip it.
            wal_retire: scope(index_in_scope),
            mek_kcv: None,
            // Disabling encryption RETIRES the MEK entirely; there is no new
            // subject-wrap generation to re-wrap the keyring into (the mirror of the
            // enable case), so the subject-keyring re-wrap step never runs on a
            // disable — always `Skipped`, never `Pending`.
            subject_keyring: LayerStatus::Skipped,
            // Algorithm pinning is an ENABLE-only concern (Issue #3708); a disable
            // strips encryption, so there is no target algorithm to pin.
            algorithm: None,
        }
    }
}

fn rotation_state_path(manager: &IndexPersistenceManager) -> std::path::PathBuf {
    manager.base_path().join("rotation.state")
}

/// Is a rotation breadcrumb present on disk? A present-but-corrupt breadcrumb is
/// surfaced as an error (fail-closed, Issue #488 P1.1) rather than reported as
/// "present" or "absent".
pub(crate) fn rotation_state_present(manager: &IndexPersistenceManager) -> Result<bool> {
    Ok(read_rotation_state(manager)?.is_some())
}

/// Write the default PR1 index-scope ledger (index + checkpoint pending, WAL +
/// cold skipped). Signature-compatible with the #488 breadcrumb writer; the
/// on-disk format is now `version=3` (the serde full-config writer; `version=2`
/// only on a non-serde build).
///
/// Test-only since Issue #3783 — see
/// [`RotationLedger::index_scope`] for why the cancel driver stopped using it.
#[cfg(test)]
fn write_rotation_state(
    manager: &IndexPersistenceManager,
    new_version: u32,
    new_source: &KeyProviderConfig,
    direction: RotationDirection,
) -> Result<()> {
    write_ledger(
        manager,
        &RotationLedger::index_scope(direction, new_version, new_source.clone()),
    )
}

/// Durably write a cross-layer rotation ledger.
///
/// **Format history:** `version=1` (#488, index-only), `version=2` (#3617,
/// cross-layer, two-string `new_source_kind`/`new_source_value` reference —
/// File/Env only), `version=3` (#3620, the FULL non-secret [`KeyProviderConfig`]
/// serialized with serde_json on a single `new_source_json=` line, plus an
/// optional `mek_kcv=` key-check value). v3 is what a serde-enabled build emits;
/// it round-trips passphrase/KMS/Vault sources that the two-string form could
/// not. No key material is ever written — the config carries file paths, env-var
/// NAMES, a KMS-wrapped (CMK-useless) blob, or a Vault address, never a secret
/// (verified by `ledger_v3_never_contains_plaintext_secret`).
///
/// A build compiled WITHOUT `serde` falls back to the `version=2` writer and
/// still refuses secret-backed sources, exactly preserving prior behavior.
fn write_ledger(manager: &IndexPersistenceManager, ledger: &RotationLedger) -> Result<()> {
    let base = manager.base_path();
    std::fs::create_dir_all(base)
        .map_err(|e| StorageError::io_error(format!("Failed to create data dir: {e}")))?;
    let body = serialize_ledger(ledger)?;
    write_durable(&rotation_state_path(manager), body.as_bytes())
}

/// Serialize a ledger's on-disk body. `version=3` under serde (full config +
/// optional KCV); `version=2` two-string form otherwise.
///
/// Note: a non-UTF-8 key-source path (e.g. a `File { path }` with invalid UTF-8)
/// now fails **closed** here — `serde_json` refuses to serialize it and the
/// write errors — rather than being silently mangled through the old v2
/// writer's `to_string_lossy()`. Failing the rotation write is strictly safer:
/// a lossily-rewritten path would round-trip to the WRONG file on resume.
#[cfg(feature = "serde")]
fn serialize_ledger(ledger: &RotationLedger) -> Result<String> {
    // Compact serde_json is single-line (string values escape newlines as `\n`
    // literals, never a raw LF), so it is a newline-safe token in the line-based
    // ledger. `split_once('=')` in the reader splits only the FIRST `=`, so any
    // `=` inside the JSON (e.g. base64 `=` padding in a KMS blob) is preserved.
    let new_source_json = serde_json::to_string(&ledger.new_source).map_err(|e| {
        StorageError::PersistenceError(format!("failed to serialize rotation new_source: {e}"))
    })?;
    debug_assert!(
        !new_source_json.contains('\n'),
        "compact serde_json must be single-line"
    );
    let mut body = format!(
        "version=3\ndirection={}\ntarget_version={}\nnew_source_json={new_source_json}\n",
        ledger.direction.as_str(),
        ledger.new_version,
    );
    if let Some(kcv) = &ledger.mek_kcv {
        body.push_str(&format!("mek_kcv={kcv}\n"));
    }
    // The enable-pinned concrete AEAD algorithm (Issue #3708). Additive line,
    // present only for a `direction=enable` ledger; absent for rotation/disable.
    if let Some(algorithm) = ledger.algorithm {
        body.push_str(&format!("algorithm={}\n", algorithm_token(algorithm)));
    }
    body.push_str(&format!(
        "layer.index={}\nlayer.checkpoint={}\nlayer.wal={}\nlayer.cold={}\nlayer.wal_retire={}\nlayer.subject_keyring={}\n",
        ledger.index.as_str(),
        ledger.checkpoint.as_str(),
        ledger.wal.as_str(),
        ledger.cold.as_str(),
        ledger.wal_retire.as_str(),
        ledger.subject_keyring.as_str(),
    ));
    Ok(body)
}

/// Non-serde fallback: the legacy `version=2` two-string writer. File/Env only;
/// secret-backed sources are refused (they cannot round-trip without serde).
#[cfg(not(feature = "serde"))]
fn serialize_ledger(ledger: &RotationLedger) -> Result<String> {
    let (kind, value) = match &ledger.new_source {
        KeyProviderConfig::File { path } => ("file", path.to_string_lossy().into_owned()),
        KeyProviderConfig::Env { variable } => ("env", variable.clone()),
        KeyProviderConfig::PassphraseFile { .. }
        | KeyProviderConfig::Kms { .. }
        | KeyProviderConfig::Vault { .. } => {
            let (provider_type, _) = ledger.new_source.describe();
            return Err(StorageError::PersistenceError(format!(
                "key rotation to a {provider_type} key source requires the serde feature"
            ))
            .into());
        }
    };
    // The enable-pinned concrete AEAD algorithm (Issue #3708). Additive line,
    // present only for a `direction=enable` ledger; absent for rotation/disable.
    let algorithm_line = match ledger.algorithm {
        Some(algorithm) => format!("algorithm={}\n", algorithm_token(algorithm)),
        None => String::new(),
    };
    Ok(format!(
        "version=2\ndirection={}\ntarget_version={}\nnew_source_kind={kind}\nnew_source_value={value}\n{algorithm_line}layer.index={}\nlayer.checkpoint={}\nlayer.wal={}\nlayer.cold={}\nlayer.wal_retire={}\nlayer.subject_keyring={}\n",
        ledger.direction.as_str(),
        ledger.new_version,
        ledger.index.as_str(),
        ledger.checkpoint.as_str(),
        ledger.wal.as_str(),
        ledger.cold.as_str(),
        ledger.wal_retire.as_str(),
        ledger.subject_keyring.as_str(),
    ))
}

/// Durable, ordered file write: temp file → `sync_all` → atomic rename → fsync
/// of the parent directory.
///
/// Moved to [`crate::db::durable_write`] (an always-compiled module) so the
/// small set of durable-breadcrumb writers can share it without depending on the
/// disk/encryption-only rotation engine. Re-exported here so the historical
/// `crate::db::rotation::write_durable` path (and this module's internal ledger
/// writers) keep working unchanged.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use crate::db::durable_write::write_durable;

/// Ends a rotation whose layers all have the new key: records the key in
/// `encryption.state`, then removes the ledger.
///
/// Open takes the key from `encryption.state`, so the order matters. After a
/// crash between the two steps, [`remove_finished_ledger`] does the second one.
/// In the other order, no file would name the new key.
///
/// A database without `encryption.state` takes its key from the config. It gets
/// no record here, because a record overrides the config.
fn finish_rotation(
    manager: &IndexPersistenceManager,
    enc_cfg: &EncryptionConfig,
    ledger: &RotationLedger,
) -> Result<()> {
    let data_dir = manager.base_path();
    if ledger.direction == RotationDirection::Forward
        && read_encryption_state(data_dir)?.is_some_and(|state| state.enabled)
    {
        write_encryption_state_durable(
            data_dir,
            &EncryptionState::enabled_with_algorithm(ledger.new_source.clone(), enc_cfg.algorithm),
        )?;
    }
    clear_rotation_state(manager);
    Ok(())
}

/// [`finish_rotation`], if a rotation is pending and its WAL, cold and
/// subject-keyring layers have no work left. Call it after
/// [`resume_pending_rotation`], which finishes the index layer.
pub(crate) fn finish_rotation_if_settled(
    manager: &IndexPersistenceManager,
    enc_cfg: &EncryptionConfig,
) -> Result<()> {
    let Some(ledger) = read_rotation_state(manager)? else {
        return Ok(());
    };
    let settled =
        ![ledger.wal, ledger.cold, ledger.subject_keyring].contains(&LayerStatus::Pending);
    if ledger.direction == RotationDirection::Forward && settled {
        finish_rotation(manager, enc_cfg, &ledger)?;
    }
    Ok(())
}

/// Removes the ledger of a rotation that has recorded its key in
/// `encryption.state`. See [`finish_rotation`].
///
/// # Errors
///
/// Returns an error if a file is corrupt, or if the ledger cannot be removed.
/// With the ledger there, open would take the new key for the old one.
pub(crate) fn remove_finished_ledger(data_dir: &std::path::Path) -> Result<()> {
    let path = data_dir.join("rotation.state");
    let Some(ledger) = read_rotation_state_at(&path)? else {
        return Ok(());
    };
    if ledger.direction != RotationDirection::Forward {
        return Ok(());
    }
    let recorded = read_encryption_state(data_dir)?.and_then(|state| state.key_source);
    if recorded.as_ref() == Some(&ledger.new_source) {
        std::fs::remove_file(&path).map_err(|e| {
            StorageError::io_error(format!(
                "cannot remove the ledger of a finished key rotation ({}): {e}",
                path.display()
            ))
        })?;
        crate::core::durable_fs::fsync_dir(data_dir);
    }
    Ok(())
}

/// The new key source of a pending rotation. `None` with no ledger, and for a
/// cancel, an enable or a disable.
pub(crate) fn pending_rotation_target(
    manager: &IndexPersistenceManager,
) -> Result<Option<KeyProviderConfig>> {
    Ok(read_rotation_state(manager)?
        .filter(|ledger| ledger.direction == RotationDirection::Forward)
        .map(|ledger| ledger.new_source))
}

pub(crate) fn clear_rotation_state(manager: &IndexPersistenceManager) {
    let path = rotation_state_path(manager);
    if std::fs::remove_file(&path).is_ok()
        && let Some(parent) = path.parent()
    {
        // Make the removal durable too, so a crash right after clearing does not
        // resurrect a completed rotation's breadcrumb.
        crate::core::durable_fs::fsync_dir(parent);
    }
}

/// Read and parse the cross-layer rotation ledger (Issue #3617).
///
/// Returns `Ok(None)` when absent (no rotation pending), `Ok(Some(_))` when
/// present and well-formed, and `Err(_)` when PRESENT BUT CORRUPT (Issue #488
/// P1.1, preserved for #3617). A malformed ledger must never be treated as "no
/// rotation" — that would silently skip resuming a real in-flight rotation and,
/// after a key-provider change, leave new-key files undecryptable. Fail closed
/// instead so startup aborts loudly for manual intervention.
///
/// **Backward compatibility:** a legacy `version=1` #488 breadcrumb (index-only,
/// with `new_version` and no `layer.*` lines) is *parsed* into the v2 shape —
/// the index layer takes the recorded direction (`Pending`), and the layers
/// #3617 adds (checkpoint/wal/cold) are `Skipped`, since a #488 database had no
/// separate checkpoint/WAL/cold rotation in flight. This is the safest choice:
/// an interrupted #488 rotation still resumes its index pass rather than being
/// rejected and left half-rotated. New fields fail closed: an unknown
/// `version`, `layer.*` value, missing `target_version`/`new_version`, or a
/// `new_source_kind` outside File/Env aborts.
///
/// **`version=` is MANDATORY.** Both #488 (v1) and #3617 (v2) writers ALWAYS
/// emit a `version=` line, so a ledger reaching this reader without one is
/// corrupt, not a pre-versioning legacy artifact — it fails closed
/// (`missing version`) rather than being silently assumed to be any format.
/// This is what lets the version dispatch below trust the number it reads.
fn read_rotation_state(manager: &IndexPersistenceManager) -> Result<Option<RotationLedger>> {
    read_rotation_state_at(&rotation_state_path(manager))
}

/// Path-based core of [`read_rotation_state`] (Issue #3617 PR2): read + parse the
/// ledger directly from `path`, so startup wiring that does not yet hold an
/// [`IndexPersistenceManager`] (the pre-replay dual-generation WAL install) can
/// consult the ledger from the persistence `data_dir` alone. Same fail-closed
/// semantics: absent → `Ok(None)`, present-but-corrupt → `Err`.
fn read_rotation_state_at(path: &std::path::Path) -> Result<Option<RotationLedger>> {
    let body = match std::fs::read_to_string(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(StorageError::io_error(format!(
                "rotation.state present but unreadable ({e}); manual intervention required"
            ))
            .into());
        }
    };

    let corrupt = |detail: &str| -> Error {
        StorageError::InconsistentState {
            reason: format!(
                "rotation.state present but corrupt ({detail}); manual intervention required"
            ),
        }
        .into()
    };

    let mut version = None;
    let mut direction = RotationDirection::Forward; // default for legacy breadcrumbs
    let mut target_version = None;
    let mut kind = None;
    let mut value = None;
    // v3 (#3620): full serde_json config + optional KCV.
    let mut new_source_json = None;
    let mut mek_kcv = None;
    let mut algorithm_line = None;
    let mut layer_index = None;
    let mut layer_checkpoint = None;
    let mut layer_wal = None;
    let mut layer_cold = None;
    let mut layer_wal_retire = None;
    let mut layer_subject_keyring = None;
    for line in body.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(corrupt("malformed line"));
        };
        let parse_layer = |v: &str, name: &str| -> Result<LayerStatus> {
            LayerStatus::parse(v).ok_or_else(|| corrupt(&format!("unknown {name} {v:?}")))
        };
        match k {
            "version" => version = Some(v.parse::<u32>().map_err(|_| corrupt("bad version"))?),
            "direction" => {
                direction = match v {
                    "forward" => RotationDirection::Forward,
                    "cancel" => RotationDirection::Cancel,
                    "enable" => RotationDirection::Enable,
                    "disable" => RotationDirection::Disable,
                    other => return Err(corrupt(&format!("unknown direction {other:?}"))),
                }
            }
            // v2 uses `target_version`; v1 used `new_version`. Accept both.
            "target_version" | "new_version" => {
                target_version = Some(
                    v.parse::<u32>()
                        .map_err(|_| corrupt("bad target_version"))?,
                )
            }
            "new_source_kind" => kind = Some(v.to_string()),
            "new_source_value" => value = Some(v.to_string()),
            // v3 (#3620): the value is the remainder of the line after the first
            // `=`, i.e. the full compact JSON (internal `=` preserved).
            "new_source_json" => new_source_json = Some(v.to_string()),
            "mek_kcv" => mek_kcv = Some(v.to_string()),
            // Issue #3708: the enable-pinned concrete AEAD algorithm token.
            "algorithm" => algorithm_line = Some(v.to_string()),
            "layer.index" => layer_index = Some(parse_layer(v, "layer.index")?),
            "layer.checkpoint" => layer_checkpoint = Some(parse_layer(v, "layer.checkpoint")?),
            "layer.wal" => layer_wal = Some(parse_layer(v, "layer.wal")?),
            "layer.cold" => layer_cold = Some(parse_layer(v, "layer.cold")?),
            "layer.wal_retire" => layer_wal_retire = Some(parse_layer(v, "layer.wal_retire")?),
            "layer.subject_keyring" => {
                layer_subject_keyring = Some(parse_layer(v, "layer.subject_keyring")?)
            }
            _ => {}
        }
    }

    // Fail closed on an absent or unknown format version. v1 (index-only), v2
    // (cross-layer, two-string source) and v3 (#3620, serde source + KCV) are the
    // only supported shapes.
    let version = version.ok_or_else(|| corrupt("missing version"))?;
    let (def_index, def_checkpoint, def_wal, def_cold) = match version {
        // Legacy #488: index takes the recorded direction; #3617's added layers
        // were never in flight, so Skipped.
        1 => (
            LayerStatus::Pending,
            LayerStatus::Skipped,
            LayerStatus::Skipped,
            LayerStatus::Skipped,
        ),
        // v2 / v3: an absent `layer.*` line defaults to Pending (forward-safe).
        // v3 differs from v2 ONLY in how `new_source` is encoded (full serde JSON
        // + optional KCV) — the per-layer semantics are identical, so they share
        // these defaults.
        2 | 3 => (
            LayerStatus::Pending,
            LayerStatus::Pending,
            LayerStatus::Pending,
            LayerStatus::Pending,
        ),
        other => return Err(corrupt(&format!("unsupported ledger version {other}"))),
    };

    // Issue #3708: a present `algorithm=` token must parse to a known concrete
    // algorithm; an unrecognized token is corrupt (fail-closed, never a silent
    // wrong-cipher resume). Absent → `None` (a legacy enable ledger with no pin, or
    // any rotation/disable ledger); the resume verifier fails closed on `None`.
    let algorithm = match algorithm_line {
        Some(token) => Some(
            algorithm_from_token(&token)
                .ok_or_else(|| corrupt(&format!("unknown algorithm {token:?}")))?,
        ),
        None => None,
    };

    let new_version = target_version.ok_or_else(|| corrupt("missing target_version"))?;
    // Reconstruct the new-key SOURCE. Prefer the v3 full-config JSON when present
    // (round-trips passphrase/KMS/Vault); fall back to the v1/v2 two-string
    // File/Env reference otherwise. A `new_source_json` line on a build without
    // serde fails closed (it cannot be deserialized) rather than silently
    // dropping a real in-flight rotation.
    let new_source = if let Some(json) = new_source_json {
        reconstruct_new_source_json(&json, &corrupt)?
    } else {
        let value = value.ok_or_else(|| corrupt("missing new_source_value"))?;
        match kind.as_deref() {
            Some("file") => KeyProviderConfig::File { path: value.into() },
            Some("env") => KeyProviderConfig::Env { variable: value },
            Some(other) => return Err(corrupt(&format!("unknown new_source_kind {other:?}"))),
            None => return Err(corrupt("missing new_source_kind")),
        }
    };
    Ok(Some(RotationLedger {
        direction,
        new_version,
        new_source,
        index: layer_index.unwrap_or(def_index),
        checkpoint: layer_checkpoint.unwrap_or(def_checkpoint),
        wal: layer_wal.unwrap_or(def_wal),
        cold: layer_cold.unwrap_or(def_cold),
        // Absent `layer.wal_retire` (any legacy ledger, v1 or a pre-#3616-PR3 v2)
        // defaults to `Skipped`: the plaintext-WAL-retire step did not exist, so a
        // resume must NOT delete any WAL segment based on an ambiguous absent field.
        wal_retire: layer_wal_retire.unwrap_or(LayerStatus::Skipped),
        mek_kcv,
        // Absent `layer.subject_keyring` (any pre-Slice-5 ledger) defaults to
        // `Skipped`, mirroring `wal_retire`: a pre-Slice-5 rotation never re-wrapped
        // the subject keyring, so a resume must never fabricate a Pending re-wrap
        // pass from an ambiguous absent field.
        subject_keyring: layer_subject_keyring.unwrap_or(LayerStatus::Skipped),
        // Issue #3708: absent `algorithm=` (any pre-#3708 ledger, or a
        // rotation/disable ledger) loads `None`; the enable-resume verifier fails
        // closed on `None`.
        algorithm,
    }))
}

/// Deserialize a v3 `new_source_json` value back into a [`KeyProviderConfig`]
/// (Issue #3620). Present-but-unparseable JSON fails closed as `corrupt`.
#[cfg(feature = "serde")]
fn reconstruct_new_source_json(
    json: &str,
    corrupt: &impl Fn(&str) -> Error,
) -> Result<KeyProviderConfig> {
    serde_json::from_str::<KeyProviderConfig>(json)
        .map_err(|e| corrupt(&format!("unparseable new_source_json ({e})")))
}

/// Non-serde builds cannot deserialize a v3 ledger; fail closed rather than
/// mis-resume. (A v3 ledger can only have been written by a serde build.)
#[cfg(not(feature = "serde"))]
fn reconstruct_new_source_json(
    _json: &str,
    corrupt: &impl Fn(&str) -> Error,
) -> Result<KeyProviderConfig> {
    Err(corrupt(
        "version=3 rotation.state requires the serde feature to reconstruct new_source",
    ))
}

/// Resolve the key version the index and WAL keyrings should be PROVISIONED to
/// at `open()` (Issue #488 version-provisioning fast-follow).
///
/// # The bug this fixes
///
/// At `open()` the keyrings were built at the hard-coded base version
/// ([`IndexKeyring::single`] → `ENC_INDEX_KEY_VERSION_V1`,
/// [`WalKeyring::single`] → `INITIAL_WAL_KEY_VERSION`), because the
/// post-rotation key version is never persisted where `open()` reads it (the
/// rotation ledger is cleared on completion). After a rotate-then-cold-reopen
/// under the new key that mis-provisioned `current_version == 1` makes
/// `index_rotation_status` / `encryption verify` FALSE-FAIL (v2 files classify
/// as "unknown") and wedges the *next* rotation (it recomputes `new_version =
/// 1 + 1 = 2` and hits the P0.3 `ForeignKeyVersionFile` identity check against
/// the existing v2 files).
///
/// # Precedence
///
/// 1. **Pending rotation ledger** — the provisioned version is resolved
///    per-direction, because `new_version` does NOT mean the same thing for
///    every direction:
///    * `Forward` / `Cancel` — the currently CONFIGURED key still corresponds
///      to the OLD generation (the provider switch happens only after a
///      rotation COMPLETES), and `new_version = old_version + 1` by
///      construction, so we provision to `ledger.new_version - 1` (the old
///      version) and let startup [`resume_pending_rotation`] drive the keyring
///      to the ledger target. Provisioning to the *max on-disk* here would
///      instead be the target itself and would mis-label the configured (old)
///      cipher as the new version, breaking resume; the ledger target is
///      therefore the authority for the *final* `current_version` (reached via
///      resume), not the build version. This holds for a `cancel` ledger too
///      (old = target - 1).
///    * `Disable` — a `disable_scope` ledger records `new_version =
///      current_version` (the key still protecting the on-disk ciphertext, the
///      key a resumed disable DECRYPTS with — see [`RotationDirection::Disable`]),
///      NOT `old + 1`. Subtracting 1 here would provision `current_version - 1`
///      and leave startup unable to decrypt files stamped `current_version`
///      after a mid-disable crash, so we provision to `ledger.new_version`
///      verbatim.
///    * `Enable` — a plaintext → encrypted ledger has `new_version == BASE`, so
///      `new_version` (no subtraction) equals the base and matches the old
///      formula's result; kept in the exhaustive match for clarity.
/// 2. **No pending ledger** (a completed rotation, or never rotated) — provision
///    to the MAX stamped key version across BOTH persisted layers: index-file
///    `AEIX` headers folded with WAL segment headers. A never-rotated database
///    has no stamped version above the base, so this resolves to the base and
///    reproduces prior behavior exactly.
pub(crate) fn resolve_provisioned_key_version(
    indexes_dir: &std::path::Path,
    wal_dir: &std::path::Path,
    rotation_state_dir: &std::path::Path,
) -> Result<u32> {
    const BASE: u32 = crate::storage::index_persistence::common::ENC_INDEX_KEY_VERSION_V1;

    // 1. A pending ledger is the authority for a mid-rotation-crash state.
    let ledger_path = rotation_state_dir.join("rotation.state");
    if let Some(ledger) = read_rotation_state_at(&ledger_path)? {
        let version = match ledger.direction {
            // Issue #3680: shared with the cancel driver so the two can never
            // disagree about which generation a pending rotation came from.
            RotationDirection::Forward | RotationDirection::Cancel => ledger.rotation_old_version(),
            // A disable ledger's `new_version` is the CURRENT (to-be-retired)
            // key version protecting on-disk ciphertext, not `old + 1`; an
            // enable ledger's is `BASE`. Both provision to `new_version` as-is.
            RotationDirection::Enable | RotationDirection::Disable => ledger.new_version,
        };
        return Ok(version);
    }

    // 2. Otherwise the max stamped version across the index and WAL layers.
    let index_v =
        crate::storage::index_persistence::reencrypt::max_index_key_version_in_dir(indexes_dir)
            .map_err(rotation_err)?
            .unwrap_or(BASE);
    let wal_v =
        crate::storage::wal::segment_reader::max_key_version_in_dir(wal_dir).unwrap_or(BASE);
    Ok(index_v.max(wal_v).max(BASE))
}

/// Install BOTH WAL key generations into the live WAL keyring when a rotation
/// ledger is PENDING at startup — BEFORE the startup replay read (Issue #3617
/// PR2 crash-consistency).
///
/// # Why (DEFECT: half-rotated WAL undecryptable at startup)
///
/// A mid-rotation crash leaves the WAL directory holding BOTH generations:
/// old-DEK segments (not yet retired) and new-DEK segments (fresh appends after
/// the roll). Startup's `wal.read_from` runs BEFORE [`resume_pending_rotation`]
/// installs the new generation, so with only the single (old) keyring it cannot
/// decrypt the new-DEK frames and the replay read fails before resume can help.
///
/// This installs the recorded new generation (derived from the ledger's
/// `new_source`) alongside the old one FIRST, so the replay read decrypts each
/// segment under its own generation. Additive and fail-closed: a no-op when no
/// ledger is present, the WAL layer is `Skipped`, or the WAL is unencrypted.
/// Never logs or returns key material.
pub fn install_pending_wal_generations(
    wal: &ConcurrentWalSystem,
    enc_cfg: &EncryptionConfig,
    data_dir: &std::path::Path,
) -> Result<()> {
    let ledger_path = data_dir.join("rotation.state");
    let Some(ledger) = read_rotation_state_at(&ledger_path)? else {
        return Ok(());
    };
    // A plaintext → encrypted ENABLE ledger (Issue #3616 PR3) is driven by the
    // enable engine's own pre-read hook + `resume_pending_enable`, never by the
    // rotation resume paths (which assume an already-encrypted old→new gen).
    if matches!(
        ledger.direction,
        RotationDirection::Enable | RotationDirection::Disable
    ) {
        return Ok(());
    }
    // `Complete` counts too: a rotation can stop in a later layer, and then every
    // segment has the new key.
    if matches!(ledger.wal, LayerStatus::Skipped) {
        return Ok(());
    }
    let Some(wal_keyring) = wal.wal_keyring() else {
        return Ok(());
    };
    // The old generation is already the single cipher in the startup keyring;
    // re-derive the NEW WAL DEK from the ledger's recorded source. Both live only
    // in `Zeroizing` and never leave it.
    let Some((old_cipher, old_version)) = wal_keyring.current() else {
        return Ok(());
    };
    let new_wal_dek = derive_wal_dek(
        load_mek_checked(&ledger, enc_cfg.key_derivation)?,
        enc_cfg.key_derivation,
    )
    .map_err(rotation_err)?;
    let new_wal_cipher: Arc<dyn Cipher> = Arc::from(create_cipher(enc_cfg.algorithm, &new_wal_dek));
    // Re-assert the old generation (flips the keyring to strict per-version
    // dispatch) then add the new one, so legacy/old-kv segments resolve to the
    // old DEK and new-kv segments to the new DEK.
    wal_keyring.add_generation(old_version, Arc::clone(&old_cipher));
    wal_keyring.add_generation(ledger.new_version, new_wal_cipher);
    Ok(())
}

// ── Plaintext → encrypted ENABLE engine ledger helpers (Issue #3616 PR3) ──────
//
// The enable engine reuses the cross-layer rotation ledger + `LayerStatus`, but
// records `direction=enable` (see [`RotationDirection::Enable`]) so the rotation
// resume paths never touch it. These `pub(crate)` helpers are the seam the
// engine in `crate::db::encryption_enable` drives; all ledger internals stay
// private to this module.

/// The fresh-enable key generation. A plaintext database has no prior key
/// version, so its first (and only) generation is the base version, matching the
/// WAL's [`INITIAL_WAL_KEY_VERSION`](crate::encryption::wal_encryption::INITIAL_WAL_KEY_VERSION)
/// and the index base [`ENC_INDEX_KEY_VERSION_V1`] (both `1`).
pub(crate) const ENABLE_KEY_VERSION: u32 = ENC_INDEX_KEY_VERSION_V1;

/// Per-field view of an in-flight enable ledger for the resume driver — exposes
/// the recorded key source and each layer's pending/complete state WITHOUT
/// leaking the private [`RotationLedger`] / [`LayerStatus`] types.
pub(crate) struct EnableLedgerView {
    /// The File/Env key-source reference recorded in the ledger.
    pub(crate) new_source: KeyProviderConfig,
    /// `true` while the WAL layer still needs its keyring install + roll.
    pub(crate) wal_pending: bool,
    /// `true` once the WAL layer's roll+retire is durably complete.
    pub(crate) wal_complete: bool,
    /// `true` while the index layer still needs its plaintext→AEIX wrap pass.
    pub(crate) index_pending: bool,
    /// `true` once the index layer's plaintext→AEIX wrap is durably complete —
    /// i.e. the encrypted snapshot holds the pre-enable state, so it is safe to
    /// retire the pre-enable plaintext WAL segments.
    pub(crate) index_complete: bool,
    /// `true` while the checkpoint layer is still pending.
    pub(crate) checkpoint_pending: bool,
    /// `true` while the cold layer still needs its bare→ACV1 wrap pass.
    pub(crate) cold_pending: bool,
    /// `true` while the pre-enable plaintext WAL segments still need retiring
    /// (Issue #3616 PR3). Only ever set for an enable ledger whose index layer is
    /// in scope (there is a durable snapshot to hold the pre-enable state first).
    pub(crate) wal_retire_pending: bool,
    /// The KCV of the new MEK stamped when the enable was started (Issue #3620),
    /// or `None` on a legacy/non-serde ledger. A crash-resume verifies the MEK
    /// re-derived from `new_source` against this BEFORE any wrap pass, so a
    /// changed source secret is refused precisely instead of silently wrapping
    /// the still-plaintext files under a different key.
    pub(crate) mek_kcv: Option<String>,
    /// The CONCRETE (resolved) AEAD algorithm the enable pinned at start (Issue
    /// #3708), or `None` for a legacy enable ledger written before pinning existed.
    /// Every resume path verifies the now-resolved algorithm against this via
    /// [`verify_resumed_enable_algorithm`] BEFORE any wrap/unwrap, failing closed on
    /// a mismatch (or on `None`) so a cross-host/config resume can never wrap the
    /// remaining files under a different algorithm than the already-wrapped ones.
    pub(crate) algorithm: Option<Algorithm>,
}

impl EnableLedgerView {
    fn from_ledger(ledger: RotationLedger) -> Self {
        Self {
            wal_pending: matches!(ledger.wal, LayerStatus::Pending),
            wal_complete: matches!(ledger.wal, LayerStatus::Complete),
            index_pending: matches!(ledger.index, LayerStatus::Pending),
            index_complete: matches!(ledger.index, LayerStatus::Complete),
            checkpoint_pending: matches!(ledger.checkpoint, LayerStatus::Pending),
            cold_pending: matches!(ledger.cold, LayerStatus::Pending),
            wal_retire_pending: matches!(ledger.wal_retire, LayerStatus::Pending),
            new_source: ledger.new_source,
            mek_kcv: ledger.mek_kcv,
            algorithm: ledger.algorithm,
        }
    }

    /// Every non-WAL layer is settled (none still `Pending`), so the only
    /// remaining enable work is the authority flip + ledger clear.
    ///
    /// The enable engine completes the index + checkpoint layers *inline* (their
    /// plaintext → `AEIX` wrap pass runs in `resume_pending_enable`, before the
    /// index directory is read back), so once that pass marks them `Complete`
    /// this predicate depends only on whether the cold layer is still `Pending`.
    /// Cold is completed in a *later* phase (`resume_pending_enable_cold`, after
    /// the cold store is wired), so a cold-in-scope resume keeps the ledger and
    /// defers the flip until that phase.
    ///
    /// The plaintext-WAL-retire cleanup (`wal_retire`) is also included: the
    /// authority must not flip until the pre-enable plaintext WAL is retired (the
    /// retire runs inline in `resume_pending_enable`, right after the index wrap).
    pub(crate) fn non_wal_layers_settled(&self) -> bool {
        !self.index_pending
            && !self.checkpoint_pending
            && !self.cold_pending
            && !self.wal_retire_pending
    }
}

/// Read the in-flight ENABLE ledger for `manager`, if one is present. Returns
/// `Ok(None)` when absent OR when a ledger is present but is a rotation (not an
/// enable) ledger. Fail-closed on a corrupt ledger (propagates the error).
pub(crate) fn read_enable_ledger(
    manager: &IndexPersistenceManager,
) -> Result<Option<EnableLedgerView>> {
    Ok(read_rotation_state(manager)?
        .filter(|l| matches!(l.direction, RotationDirection::Enable))
        .map(EnableLedgerView::from_ledger))
}

/// Path-based twin of [`read_enable_ledger`] for the pre-manager startup hook.
pub(crate) fn read_enable_ledger_at(path: &std::path::Path) -> Result<Option<EnableLedgerView>> {
    Ok(read_rotation_state_at(path)?
        .filter(|l| matches!(l.direction, RotationDirection::Enable))
        .map(EnableLedgerView::from_ledger))
}

/// Durably write the pending-enable ledger BEFORE any layer is touched (Issue
/// #3616 PR3). WAL is always `Pending`; index/checkpoint/cold are `Pending` iff
/// their `*_in_scope` bytes exist, else `Skipped`. Same crash-safe ordering as
/// the rotation ledger (temp → fsync → rename → parent-dir fsync).
pub(crate) fn write_enable_ledger(
    manager: &IndexPersistenceManager,
    new_source: &KeyProviderConfig,
    index_in_scope: bool,
    cold_in_scope: bool,
    algorithm: Algorithm,
    kdf: KeyDerivationAlgorithm,
) -> Result<()> {
    let mut ledger = RotationLedger::enable_scope(
        ENABLE_KEY_VERSION,
        new_source.clone(),
        index_in_scope,
        cold_in_scope,
        algorithm,
    );
    // Stamp the KCV of the new MEK so a crash-resume can detect a wrong/changed
    // key at the source precisely (Issue #3620).
    attach_kcv_from_source(&mut ledger, new_source, kdf)?;
    write_ledger(manager, &ledger)
}

/// Build the WAL DEK keyring to install for an enable, derived from the recorded
/// key `source` (`MEK → HKDF wal DEK → cipher`), stamped at
/// [`ENABLE_KEY_VERSION`]. No key material leaves `Zeroizing`.
pub(crate) fn build_enable_wal_keyring(
    source: &KeyProviderConfig,
    algorithm: Algorithm,
    kdf: KeyDerivationAlgorithm,
) -> Result<WalKeyring> {
    let wal_dek =
        derive_wal_dek(load_mek(source).map_err(rotation_err)?, kdf).map_err(rotation_err)?;
    let cipher: Arc<dyn Cipher> = Arc::from(create_cipher(algorithm, &wal_dek));
    Ok(WalKeyring::single_versioned(cipher, ENABLE_KEY_VERSION))
}

/// Install the WAL keyring for an INTERRUPTED enable BEFORE the startup replay
/// read (Issue #3616 PR3) — the crux crash-consistency hook.
///
/// A crash after the enable rolled the WAL to encrypted (v18) but before the
/// authority flip leaves `config.encryption.enabled == false`, so the WAL was
/// built with a `None` keyring and the replay read would hit encrypted frames
/// with no cipher and fail — mis-reading encrypted bytes as (undecodable)
/// plaintext. This hook, run in the `!config.encryption.enabled` startup branch,
/// detects a pending ENABLE ledger whose WAL layer is `Pending`/`Complete` and
/// installs the keyring (derived from the ledger's recorded source) via the PR2
/// `install_wal_keyring` seam, so the read decrypts. Idempotent / fail-closed: a
/// no-op when no enable ledger is pending or the WAL is already encrypted.
pub(crate) fn install_pending_enable_wal_keyring(
    wal: &ConcurrentWalSystem,
    enc_cfg: &EncryptionConfig,
    data_dir: &std::path::Path,
) -> Result<()> {
    let ledger_path = data_dir.join("rotation.state");
    let Some(view) = read_enable_ledger_at(&ledger_path)? else {
        return Ok(());
    };
    // The WAL is in the encrypted picture whenever its layer is Pending (roll may
    // have started) or Complete (roll finished). Already-encrypted → nothing to do.
    if !(view.wal_pending || view.wal_complete) || wal.is_encrypted() {
        return Ok(());
    }
    // Issue #3708 (MEDIUM): verify the pinned algorithm AND the source-secret KCV
    // BEFORE building/installing the keyring, because installing SEALS the active
    // plaintext segment and FORCE-ROLLS a fresh encrypted segment — an irreversible
    // side effect. A changed algorithm or out-of-band-changed source secret must
    // refuse HERE (ledger retained, no seal/roll) so the resume surfaces the precise
    // KCV/algorithm error and leaves NO stray wrong-key segment on disk — instead of
    // the pre-fix behavior that sealed a wrong-key segment and only failed later at
    // the KCV check in `resume_pending_enable`, bricking the DB even with the correct
    // key restored.
    let algorithm = verify_resumed_enable_algorithm(view.algorithm, enc_cfg.algorithm)?;
    let kdf = enc_cfg.key_derivation;
    verify_resumed_source_kcv(&view.new_source, view.mek_kcv.as_deref(), kdf)?;
    let keyring = build_enable_wal_keyring(&view.new_source, algorithm, kdf)?;
    wal.install_wal_keyring(keyring)
}

/// Build the index DEK cipher for an enable, derived from the recorded key
/// `source` (`MEK → HKDF index DEK → cipher`). Checkpoints ride this same DEK and
/// format. No key material leaves `Zeroizing`.
pub(crate) fn build_enable_index_cipher(
    source: &KeyProviderConfig,
    algorithm: Algorithm,
    kdf: KeyDerivationAlgorithm,
) -> Result<Arc<dyn Cipher>> {
    let index_dek =
        derive_index_dek(load_mek(source).map_err(rotation_err)?, kdf).map_err(rotation_err)?;
    Ok(Arc::from(create_cipher(algorithm, &index_dek)))
}

/// Build the cold-storage DEK cipher for an enable, derived from the recorded key
/// `source` (`MEK → HKDF cold DEK → cipher`). No key material leaves `Zeroizing`.
pub(crate) fn build_enable_cold_cipher(
    source: &KeyProviderConfig,
    algorithm: Algorithm,
    kdf: KeyDerivationAlgorithm,
) -> Result<Arc<dyn Cipher>> {
    let cold_dek =
        derive_cold_dek(load_mek(source).map_err(rotation_err)?, kdf).map_err(rotation_err)?;
    Ok(Arc::from(create_cipher(algorithm, &cold_dek)))
}

/// Run the plaintext → `AEIX` wrap pass over the manager's `indexes/` directory
/// for an enable (Issue #3616 PR3), stamping [`ENABLE_KEY_VERSION`]. Idempotent /
/// resumable: files already carrying the `AEIX` header are skipped. Checkpoint
/// files ride the index DEK/format and are covered by this same pass.
pub(crate) fn wrap_enable_index_files(
    manager: &IndexPersistenceManager,
    source: &KeyProviderConfig,
    algorithm: Algorithm,
    kdf: KeyDerivationAlgorithm,
) -> Result<()> {
    let cipher = build_enable_index_cipher(source, algorithm, kdf)?;
    crate::storage::index_persistence::reencrypt::wrap_plaintext_index_dir(
        &manager.indexes_path(),
        &cipher,
        ENABLE_KEY_VERSION,
    )
    .map_err(rotation_err)?;
    Ok(())
}

/// Rewrite the durable ledger flipping BOTH `layer.index` and `layer.checkpoint`
/// to `complete` (Issue #3616 PR3), preserving every other field. Checkpoints
/// ride the index DEK/format, so the index wrap pass settles both at once. A
/// no-op when no ledger is present.
pub(crate) fn mark_index_complete(manager: &IndexPersistenceManager) -> Result<()> {
    if let Some(mut ledger) = read_rotation_state(manager)? {
        let mut changed = false;
        if ledger.index != LayerStatus::Complete {
            ledger.index = LayerStatus::Complete;
            changed = true;
        }
        if ledger.checkpoint != LayerStatus::Complete {
            ledger.checkpoint = LayerStatus::Complete;
            changed = true;
        }
        if changed {
            write_ledger(manager, &ledger)?;
        }
    }
    Ok(())
}

/// Rewrite the durable ledger flipping `layer.wal_retire=complete` (Issue #3616
/// PR3), preserving every other field. Recorded AFTER the pre-enable plaintext WAL
/// segments are retired, so a crash mid-retire leaves it `Pending` and the resume
/// re-runs the (idempotent) retire. A no-op when no ledger is present.
pub(crate) fn mark_wal_retire_complete(manager: &IndexPersistenceManager) -> Result<()> {
    if let Some(mut ledger) = read_rotation_state(manager)?
        && ledger.wal_retire != LayerStatus::Complete
    {
        ledger.wal_retire = LayerStatus::Complete;
        write_ledger(manager, &ledger)?;
    }
    Ok(())
}

/// Retire the pre-enable **plaintext** (v13) WAL segments after an enable has
/// rolled the WAL to encrypted AND durably captured the pre-enable state into the
/// encrypted (`AEIX`) index snapshot (Issue #3616 PR3).
///
/// # Safety (no data loss)
///
/// The caller MUST guarantee the encrypted index snapshot already holds every
/// pre-enable record (as of the seal LSN) before calling this — the enable engine
/// does a synchronous `persist_indexes()` while the DB is still plaintext and then
/// wraps that snapshot to `AEIX`, and the resume path relies on that same durable
/// snapshot plus the startup replay having already read every segment into memory.
/// [`retire_old_generation_segments`] keeps the active (fresh encrypted) segment
/// and removes only the sealed legacy (`(_, None)`) plaintext segments, so no
/// cleartext survives at rest while the reopen still reconstructs from the
/// snapshot. Idempotent: a re-run after a crash mid-retire removes any remaining
/// old-generation segments.
///
/// [`retire_old_generation_segments`]: crate::storage::wal::concurrent_system::ConcurrentWalSystem::retire_old_generation_segments
pub(crate) fn retire_enable_plaintext_wal(wal: &ConcurrentWalSystem) -> Result<usize> {
    wal.retire_old_generation_segments(ENABLE_KEY_VERSION)
}

/// The at-rest ciphers an INTERRUPTED plaintext → encrypted enable must build its
/// layers under on the resuming `open()` (Issue #3616 PR3).
///
/// A crash before the authority flip leaves `config.encryption.enabled == false`,
/// so `open()` would build the index manager and cold store *plaintext* — and
/// then fail to read (or, worse, over-write with plaintext) the bytes the resume
/// wrap passes are turning into `AEIX` / `ACV1`. This bundle lets `open()` build
/// those layers under the enable DEKs derived from the pending ledger's recorded
/// source, so the resumed session reads its own freshly-wrapped bytes. The WAL is
/// handled separately by [`install_pending_enable_wal_keyring`].
pub(crate) struct EnableResumeCiphers {
    /// The index DEK cipher (checkpoints ride it).
    pub(crate) index: Arc<dyn Cipher>,
    /// The cold-storage DEK cipher.
    pub(crate) cold: Arc<dyn Cipher>,
}

/// Resolve the [`EnableResumeCiphers`] for a pending ENABLE ledger at `data_dir`,
/// or `Ok(None)` when no enable migration is pending (the common path). Called on
/// the `!config.encryption.enabled` startup branch (authority not yet flipped) so
/// the index manager + cold store are built under the enable DEKs. Fail-closed on
/// a corrupt ledger.
pub(crate) fn enable_resume_ciphers(
    data_dir: &std::path::Path,
    algorithm: Algorithm,
    kdf: KeyDerivationAlgorithm,
) -> Result<Option<EnableResumeCiphers>> {
    let ledger_path = data_dir.join("rotation.state");
    let Some(view) = read_enable_ledger_at(&ledger_path)? else {
        return Ok(None);
    };
    // Issue #3708: this is the EARLIEST resume touch-point (it builds the ciphers
    // `open()` reads the at-rest layers under). Verify the pinned algorithm matches
    // the resume host/config and build under the ledger's CONCRETE pinned algorithm,
    // so a cross-host/config divergence refuses here (ledger retained, startup
    // aborts) before any wrap can split the tier.
    let resolved = verify_resumed_enable_algorithm(view.algorithm, algorithm)?;
    Ok(Some(EnableResumeCiphers {
        index: build_enable_index_cipher(&view.new_source, resolved, kdf)?,
        cold: build_enable_cold_cipher(&view.new_source, resolved, kdf)?,
    }))
}

// ── Encrypted → plaintext DISABLE engine ledger helpers (Issue #3616 PR4) ──────
//
// The exact mirror of the ENABLE helpers above. The disable engine reuses the
// cross-layer rotation ledger + `LayerStatus`, but records `direction=disable`
// (see [`RotationDirection::Disable`]) so the rotation resume paths never touch
// it. On a disable ledger `new_version` / `new_source` name the CURRENT
// (to-be-retired) key coordinates — the key a resumed disable DECRYPTS each layer
// with. These `pub(crate)` helpers are the seam the engine in
// `crate::db::encryption_disable` drives; all ledger internals stay private here.

/// The keep-version sentinel a disable WAL retire passes to
/// [`retire_old_generation_segments`](ConcurrentWalSystem::retire_old_generation_segments):
/// `0` is never a real key generation (both index and WAL bases are `1`), so every
/// keyversioned (encrypted) sealed segment classifies as "old generation" and is
/// deleted, while the fresh PLAINTEXT active segment is kept by the retire's own
/// current-segment protection. This is how disable retires the encrypted WAL tail
/// while keeping the post-uninstall plaintext segment.
const DISABLE_WAL_RETIRE_KEEP_VERSION: u32 = 0;

/// Per-field view of an in-flight DISABLE ledger for the resume driver — the
/// mirror of [`EnableLedgerView`], exposing the recorded (to-be-retired) key
/// source + version and each layer's pending/complete state WITHOUT leaking the
/// private [`RotationLedger`] / [`LayerStatus`] types.
pub(crate) struct DisableLedgerView {
    /// The File/Env key-source reference the on-disk ciphertext is protected by
    /// (the key a resumed disable DECRYPTS with).
    pub(crate) current_source: KeyProviderConfig,
    /// The key version the on-disk encrypted bytes are stamped with (used to
    /// build the decrypt WAL / cold keyrings at the correct generation).
    pub(crate) current_version: u32,
    /// `true` while the index layer still needs its `AEIX` → plaintext unwrap.
    pub(crate) index_pending: bool,
    /// `true` while the checkpoint layer is still pending.
    pub(crate) checkpoint_pending: bool,
    /// `true` while the cold layer still needs its `ACV1` → bare unwrap pass.
    pub(crate) cold_pending: bool,
    /// `true` while the pre-disable ENCRYPTED WAL segments still need retiring.
    pub(crate) wal_retire_pending: bool,
    /// `true` once the encrypted WAL segments have been retired — the signal that
    /// the WAL is fully plaintext at rest and needs no decrypt keyring to replay.
    pub(crate) wal_retire_complete: bool,
    /// The KCV of the CURRENT (to-be-retired) MEK stamped when the disable was
    /// started (Issue #3620), or `None` on a legacy/non-serde ledger. A
    /// crash-resume verifies the MEK re-derived from `current_source` against
    /// this BEFORE any unwrap pass, turning a changed source secret into a
    /// precise error rather than a cryptic downstream AEAD decrypt failure.
    pub(crate) mek_kcv: Option<String>,
}

impl DisableLedgerView {
    fn from_ledger(ledger: RotationLedger) -> Self {
        Self {
            current_version: ledger.new_version,
            index_pending: matches!(ledger.index, LayerStatus::Pending),
            checkpoint_pending: matches!(ledger.checkpoint, LayerStatus::Pending),
            cold_pending: matches!(ledger.cold, LayerStatus::Pending),
            wal_retire_pending: matches!(ledger.wal_retire, LayerStatus::Pending),
            wal_retire_complete: matches!(ledger.wal_retire, LayerStatus::Complete),
            current_source: ledger.new_source,
            mek_kcv: ledger.mek_kcv,
        }
    }

    /// Every non-WAL layer is settled (none still `Pending`), so the only
    /// remaining disable work is the authority flip + ledger clear. The mirror of
    /// [`EnableLedgerView::non_wal_layers_settled`]: the index + checkpoint unwrap
    /// runs inline in `resume_pending_disable` (before the index dir is read back),
    /// while cold is completed in a later phase (`resume_pending_disable_cold`,
    /// after the cold store is wired), so a cold-in-scope resume keeps the ledger
    /// and defers the flip. `wal_retire` is included: the authority must not flip
    /// until the encrypted WAL tail is retired.
    pub(crate) fn non_wal_layers_settled(&self) -> bool {
        !self.index_pending
            && !self.checkpoint_pending
            && !self.cold_pending
            && !self.wal_retire_pending
    }

    /// Whether the on-disk WAL may still carry ENCRYPTED segments needing a
    /// decrypt keyring for the startup replay read — true until the encrypted
    /// tail has been retired. Once `wal_retire` is `Complete` the WAL is plaintext
    /// at rest and installing a keyring would needlessly RE-ENCRYPT the fresh
    /// active segment.
    pub(crate) fn wal_encrypted_on_disk(&self) -> bool {
        !self.wal_retire_complete
    }
}

/// Read the in-flight DISABLE ledger for `manager`, if one is present. Returns
/// `Ok(None)` when absent OR when a present ledger is a rotation / enable (not a
/// disable) ledger. Fail-closed on a corrupt ledger (propagates the error).
pub(crate) fn read_disable_ledger(
    manager: &IndexPersistenceManager,
) -> Result<Option<DisableLedgerView>> {
    Ok(read_rotation_state(manager)?
        .filter(|l| matches!(l.direction, RotationDirection::Disable))
        .map(DisableLedgerView::from_ledger))
}

/// Path-based twin of [`read_disable_ledger`] for the pre-manager startup hook.
pub(crate) fn read_disable_ledger_at(path: &std::path::Path) -> Result<Option<DisableLedgerView>> {
    Ok(read_rotation_state_at(path)?
        .filter(|l| matches!(l.direction, RotationDirection::Disable))
        .map(DisableLedgerView::from_ledger))
}

/// Durably write the pending-disable ledger BEFORE any layer is touched (Issue
/// #3616 PR4). WAL is always `Pending`; index/checkpoint/cold are `Pending` iff
/// their `*_in_scope` bytes exist, else `Skipped`. `current_version` /
/// `current_source` record the CURRENT (to-be-retired) key coordinates so a
/// resumed disable can rebuild the decrypt cipher. Same crash-safe ordering as
/// the enable ledger (temp → fsync → rename → parent-dir fsync).
pub(crate) fn write_disable_ledger(
    manager: &IndexPersistenceManager,
    current_source: &KeyProviderConfig,
    current_version: u32,
    index_in_scope: bool,
    cold_in_scope: bool,
    kdf: KeyDerivationAlgorithm,
) -> Result<()> {
    let mut ledger = RotationLedger::disable_scope(
        current_version,
        current_source.clone(),
        index_in_scope,
        cold_in_scope,
    );
    // Stamp the KCV of the CURRENT (to-be-retired) MEK so a resumed disable that
    // re-derives the decrypt key from the recorded source can detect a changed
    // key precisely (Issue #3620).
    attach_kcv_from_source(&mut ledger, current_source, kdf)?;
    write_ledger(manager, &ledger)
}

/// Build the WAL DEK keyring to install for a DISABLE resume — the DECRYPT keyring
/// derived from the recorded (to-be-retired) key `source`, stamped at the recorded
/// `version` so `read_from` decrypts each still-encrypted segment. No key material
/// leaves `Zeroizing`. (The disable DRIVER does not need this — it strips the WAL
/// via [`ConcurrentWalSystem::uninstall_wal_keyring`] on the live encrypted WAL —
/// only the resume path, whose WAL was built plaintext, does.)
pub(crate) fn build_disable_wal_keyring(
    source: &KeyProviderConfig,
    algorithm: Algorithm,
    version: u32,
    kdf: KeyDerivationAlgorithm,
) -> Result<WalKeyring> {
    let wal_dek =
        derive_wal_dek(load_mek(source).map_err(rotation_err)?, kdf).map_err(rotation_err)?;
    let cipher: Arc<dyn Cipher> = Arc::from(create_cipher(algorithm, &wal_dek));
    Ok(WalKeyring::single_versioned(cipher, version))
}

/// Build the index DEK cipher for a disable, derived from the recorded key
/// `source` — the cipher the `AEIX` → plaintext unwrap pass decrypts with (a
/// single index DEK decrypts every version the enable wrap stamped; the version is
/// authenticated as AAD, not used to select the key). Checkpoints ride this same
/// DEK/format. Delegates to the shared derivation. No key material leaves
/// `Zeroizing`.
pub(crate) fn build_disable_index_cipher(
    source: &KeyProviderConfig,
    algorithm: Algorithm,
    kdf: KeyDerivationAlgorithm,
) -> Result<Arc<dyn Cipher>> {
    build_enable_index_cipher(source, algorithm, kdf)
}

/// Build the cold-storage DEK cipher for a disable, derived from the recorded key
/// `source` — the cipher the cold store is built under so the `ACV1` → bare unwrap
/// pass can decrypt each wrapped value. Delegates to the shared derivation. No key
/// material leaves `Zeroizing`.
pub(crate) fn build_disable_cold_cipher(
    source: &KeyProviderConfig,
    algorithm: Algorithm,
    kdf: KeyDerivationAlgorithm,
) -> Result<Arc<dyn Cipher>> {
    build_enable_cold_cipher(source, algorithm, kdf)
}

/// Install the DECRYPT WAL keyring for an INTERRUPTED disable BEFORE the startup
/// replay read (Issue #3616 PR4) — the mirror of
/// [`install_pending_enable_wal_keyring`].
///
/// A crash mid-disable leaves the authority STILL enabled, but `open()` builds the
/// at-rest layers PLAINTEXT (the disable end state — see `db::config`), so the WAL
/// is built with NO keyring and the replay read would hit the still-encrypted
/// segments with no cipher and fail. This hook detects a pending DISABLE ledger
/// whose encrypted WAL tail has not yet been retired and installs the keyring
/// (derived from the ledger's recorded source + version) via the PR2
/// `install_wal_keyring` seam, so the read decrypts. `resume_pending_disable` then
/// uninstalls it back to plaintext + retires the encrypted tail. Idempotent /
/// fail-closed: a no-op when no disable ledger is pending, the encrypted tail is
/// already retired (installing would needlessly re-encrypt), or the WAL is already
/// encrypted (double-install guard).
pub(crate) fn install_pending_disable_wal_keyring(
    wal: &ConcurrentWalSystem,
    enc_cfg: &EncryptionConfig,
    data_dir: &std::path::Path,
) -> Result<()> {
    let ledger_path = data_dir.join("rotation.state");
    let Some(view) = read_disable_ledger_at(&ledger_path)? else {
        return Ok(());
    };
    if !view.wal_encrypted_on_disk() || wal.is_encrypted() {
        return Ok(());
    }
    let keyring = build_disable_wal_keyring(
        &view.current_source,
        enc_cfg.algorithm,
        view.current_version,
        enc_cfg.key_derivation,
    )?;
    wal.install_wal_keyring(keyring)
}

/// Retire the pre-disable ENCRYPTED WAL segments after the keyring has been
/// uninstalled (Issue #3616 PR4) — the mirror of [`retire_enable_plaintext_wal`].
///
/// After [`uninstall_wal_keyring`](ConcurrentWalSystem::uninstall_wal_keyring) the
/// WAL directory holds sealed ENCRYPTED (v18) segments plus one fresh PLAINTEXT
/// (v13) active segment. This retires the encrypted tail (now undecryptable
/// through the plaintext live cell, and no longer needed because the durable index
/// snapshot holds every pre-disable record) while keeping the plaintext active
/// segment (the retire protects the current segment by id). Idempotent: a re-run
/// after a crash mid-retire removes any remaining encrypted segments.
///
/// # Safety (no data loss)
///
/// The caller MUST guarantee the durable index snapshot already holds every
/// pre-disable record before calling this — the disable engine does a synchronous
/// `persist_indexes()` while the WAL is still encrypted (capturing the `AEIX`
/// snapshot) BEFORE writing the disable ledger, and the resume path additionally
/// has the startup replay read every segment into memory first.
pub(crate) fn retire_disable_encrypted_wal(wal: &ConcurrentWalSystem) -> Result<usize> {
    wal.retire_old_generation_segments(DISABLE_WAL_RETIRE_KEEP_VERSION)
}

/// Run the `AEIX` → plaintext unwrap pass over the manager's `indexes/` directory
/// for a disable (Issue #3616 PR4), decrypting under the index DEK derived from
/// `source`. Idempotent / resumable: files already bare are skipped. Checkpoint
/// files ride the index DEK/format and are covered by this same pass. The mirror
/// of [`wrap_enable_index_files`].
pub(crate) fn unwrap_disable_index_files(
    manager: &IndexPersistenceManager,
    source: &KeyProviderConfig,
    algorithm: Algorithm,
    kdf: KeyDerivationAlgorithm,
) -> Result<()> {
    let cipher = build_disable_index_cipher(source, algorithm, kdf)?;
    crate::storage::index_persistence::reencrypt::unwrap_encrypted_index_dir(
        &manager.indexes_path(),
        &cipher,
    )
    .map_err(rotation_err)?;
    Ok(())
}

/// The at-rest DECRYPT ciphers an INTERRUPTED encrypted → plaintext disable must
/// build its still-encrypted layers under on the resuming `open()` (Issue #3616
/// PR4) — the mirror of [`EnableResumeCiphers`], inverted.
///
/// A crash mid-disable leaves the authority STILL enabled, so `open()` would
/// normally build every layer ENCRYPTED — but the disable end state is PLAINTEXT,
/// and a live encrypted index manager / cold store would RE-ENCRYPT over the
/// freshly-unwrapped bytes on the next background persist / cold migration. So
/// `db::config` forces the layers PLAINTEXT (the end state) when this resolves to
/// `Some`, and uses these ciphers only for the transient read passes: the cold
/// store is built under `cold` (at `version`) so its `ACV1` → bare unwrap can
/// decrypt. (The index unwrap re-derives its cipher from the ledger's recorded
/// source in [`unwrap_disable_index_files`], reading the `AEIX` files directly, so
/// it needs no cipher threaded here; and the WAL is handled separately by
/// [`install_pending_disable_wal_keyring`].)
pub(crate) struct DisableResumeCiphers {
    /// The cold-storage DEK cipher the cold store is built under to unwrap `ACV1`.
    pub(crate) cold: Arc<dyn Cipher>,
    /// The key version the on-disk ciphertext is stamped with (the cold keyring is
    /// built at this generation).
    pub(crate) version: u32,
}

/// Resolve the [`DisableResumeCiphers`] for a pending DISABLE ledger at `data_dir`,
/// or `Ok(None)` when no disable migration is pending (the common path). Called on
/// the encrypted-authority startup branch (authority not yet flipped to disabled)
/// so `db::config` can force the layers plaintext and thread the decrypt cold
/// cipher into the transient resume read pass. Fail-closed on a corrupt ledger.
pub(crate) fn disable_resume_ciphers(
    data_dir: &std::path::Path,
    algorithm: Algorithm,
    kdf: KeyDerivationAlgorithm,
) -> Result<Option<DisableResumeCiphers>> {
    let ledger_path = data_dir.join("rotation.state");
    let Some(view) = read_disable_ledger_at(&ledger_path)? else {
        return Ok(None);
    };
    Ok(Some(DisableResumeCiphers {
        cold: build_disable_cold_cipher(&view.current_source, algorithm, kdf)?,
        version: view.current_version,
    }))
}

/// Resume an interrupted index key rotation on startup (Issue #488).
///
/// If a `rotation.state` breadcrumb is present, reconstruct the new generation
/// from the recorded source (the current `enc_cfg` supplies the old key) and
/// finish the pass recorded in the breadcrumb's direction:
///
/// * `forward` — re-run the idempotent forward re-encryption pass (skipping
///   already-migrated files by header + key identity), complete, clear the
///   breadcrumb.
/// * `cancel` — run the reverse pass (roll every migrated file back to the old
///   key), retire the new generation, clear the breadcrumb. An interrupted
///   cancel thus resumes as a cancel, never rolls forward (Issue #488 P1.2).
///   Refused up front (Issue #3783, ledger retained) when the cancel ledger
///   records `layer.wal` / `layer.cold` / `layer.subject_keyring` as anything
///   other than `Skipped`: the reverse pass covers only the index/checkpoint
///   tree, so completing it would leave those layers on the new key while
///   reporting success.
///
/// A no-op when no rotation was in flight. A present-but-corrupt breadcrumb
/// aborts startup (Issue #488 P1.1).
///
/// # Errors
///
/// Returns an error if the breadcrumb is corrupt, the recorded new key source
/// cannot be sourced, a cancel ledger records a layer the reverse pass cannot roll
/// back ([`RotationError::UnsupportedCancelWithRekeyedLayers`]), or the
/// re-encryption pass fails.
pub fn resume_pending_rotation(
    manager: &Arc<IndexPersistenceManager>,
    enc_cfg: &EncryptionConfig,
    wal: Option<&ConcurrentWalSystem>,
    wal_persist: Option<&dyn Fn() -> Result<()>>,
) -> Result<Option<RotationReport>> {
    let Some(ledger) = read_rotation_state(manager)? else {
        return Ok(None);
    };
    // An ENABLE ledger (Issue #3616 PR3) is not a rotation — leave it for
    // `resume_pending_enable`, never resume it as an old→new-generation rotation.
    if matches!(
        ledger.direction,
        RotationDirection::Enable | RotationDirection::Disable
    ) {
        return Ok(None);
    }
    // Issue #3783: the same refusal the live `cancel_pending_rotation` driver
    // applies, re-asserted here so resuming an interrupted cancel can never clear
    // the ledger and report success while a non-index layer sits on the new key.
    // Checked FIRST — before any keyring generation is installed and before the WAL
    // block below (which would otherwise roll the WAL *forward* off a cancel
    // ledger) — so the refusal leaves the ledger and every layer untouched. A
    // cancel marker written by this binary always records those layers `Skipped`
    // (the driver's guard runs before the marker is published), so this is a
    // fail-closed backstop for a hand-edited or future-written ledger.
    if matches!(ledger.direction, RotationDirection::Cancel) {
        let blocked = ledger.unrollbackable_layers();
        if !blocked.is_empty() {
            return Err(rotation_err(
                RotationError::UnsupportedCancelWithRekeyedLayers {
                    layers: blocked.join(", "),
                },
            ));
        }
    }
    let Some(keyring) = manager.keyring() else {
        // Encryption not configured on this startup; leave the ledger.
        return Ok(None);
    };
    let started = Instant::now();
    let old_cipher = keyring
        .current_cipher()
        .ok_or_else(|| rotation_err(RotationError::NotConfigured))?;
    let old_version = keyring.current_version();

    // Index DEK (index + checkpoint ride it). PR3 will add the cold DEK here.
    let new_dek = derive_index_dek(
        load_mek_checked(&ledger, enc_cfg.key_derivation)?,
        enc_cfg.key_derivation,
    )
    .map_err(rotation_err)?;
    let new_cipher: Arc<dyn Cipher> = Arc::from(create_cipher(enc_cfg.algorithm, &new_dek));

    keyring.add_generation(ledger.new_version, Arc::clone(&new_cipher));

    // WAL layer (Issue #3617 PR2): when the ledger records the WAL as in flight
    // and a WAL system is available, add BOTH generations to its keyring — so a
    // half-rotated directory (old-DEK + new-DEK segments) replays correctly on
    // this open — and drive the layer to completion idempotently.
    //
    // Retirement (physically deleting the old-generation segments) is only safe
    // once every write those segments hold is durable in the index snapshot. The
    // `wal_persist` argument selects HOW that guarantee is met:
    //
    // * `Some(persist)` — LIVE-db resume (`resume_pending_index_rotation`): the
    //   index state is already loaded, so we persist-then-retire INLINE, exactly
    //   like the forward `rotate_wal_layer` path (seal → persist → retire).
    //
    // * `None` — STARTUP resume (`db::config`): indexes are NOT loaded yet (index
    //   load + WAL replay run AFTER this pass), so a persist here would snapshot
    //   EMPTY state and retiring the old-generation segments would strand every
    //   write in `[checkpoint, seal)` that lives only in the in-RAM replay buffer
    //   until the async checkpoint — a second crash would lose it (DEFECT
    //   #3617-PR2 resume-path double-crash window). We therefore DEFER the
    //   roll+retire+ledger-clear to `finalize_resumed_wal_rotation`, run after
    //   replay + a SYNCHRONOUS `persist_indexes()`. Both WAL generations are
    //   already installed here (and by `install_pending_wal_generations` before
    //   the replay read), so replay decrypts every segment regardless of
    //   generation; the ledger stays PENDING for the finalize pass.
    let wal_pending = matches!(ledger.wal, LayerStatus::Pending);
    // Cold layer (Issue #3617 PR3): the cold store is NOT reachable here (on the
    // startup path it is constructed AFTER this pass; a free function has no `self`
    // to reach it). When cold is in scope the ledger MUST survive this pass so
    // the cold re-encrypt + final clear run in `finalize_resumed_cold_rotation`
    // once the cold store exists. Both the live and startup resume paths honor
    // this by gating the clear below on `!cold_in_scope`.
    let cold_in_scope = !matches!(ledger.cold, LayerStatus::Skipped);
    // Subject-keyring layer (Slice 5): the LAST layer to settle. When it is still
    // `Pending`, this resume pass must NOT clear the ledger — the deferred
    // `finalize_resumed_subject_keyring_rotation` (run after the cold finalize)
    // performs the re-wrap and the final clear.
    let subject_keyring_pending = matches!(ledger.subject_keyring, LayerStatus::Pending);
    // DEFECT #3617-PR2: track whether the WAL layer actually finished retiring so
    // the final `clear_rotation_state` below is GATED on real completion (never
    // clears the ledger while an old-generation segment survives).
    let mut wal_incomplete = false;
    // DEFECT #3617-PR2 (resume-path double-crash): set when the startup path
    // defers WAL retirement to `finalize_resumed_wal_rotation`; the ledger MUST
    // NOT be cleared here while an un-snapshotted old-generation segment survives.
    let mut wal_finalize_deferred = false;
    if wal_pending
        && let Some(wal) = wal
        && let Some(wal_keyring) = wal.wal_keyring()
    {
        // Always install BOTH generations so a half-rotated directory replays
        // correctly regardless of which mode drives retirement.
        let new_wal_dek = derive_wal_dek(
            load_mek_checked(&ledger, enc_cfg.key_derivation)?,
            enc_cfg.key_derivation,
        )
        .map_err(rotation_err)?;
        let new_wal_cipher: Arc<dyn Cipher> =
            Arc::from(create_cipher(enc_cfg.algorithm, &new_wal_dek));
        // The startup keyring is `single(old_wal_dek)`; adding the new generation
        // makes both live (legacy/old-kv → old, new-kv → new).
        wal_keyring.add_generation(ledger.new_version, Arc::clone(&new_wal_cipher));
        match wal_persist {
            Some(persist) => {
                // Live-db resume: persist-before-retire is lossless (mirrors the
                // forward path — the seal runs first, then `persist` captures any
                // post-checkpoint write now sealed into an old-gen segment, then
                // the retire deletes segments whose data is already snapshotted).
                roll_and_retire_wal(wal, new_wal_cipher, ledger.new_version, persist)?;
                if wal.all_segments_use_key_version(ledger.new_version) {
                    mark_wal_complete(manager)?;
                } else {
                    wal_incomplete = true;
                }
            }
            None => {
                // Startup resume: defer roll+retire+ledger-clear to
                // `finalize_resumed_wal_rotation` (after replay + sync persist).
                wal_finalize_deferred = true;
            }
        }
    }

    let engine = IndexKeyRotation::new(
        manager.indexes_path(),
        keyring,
        old_version,
        old_cipher,
        ledger.new_version,
        new_cipher,
    );

    // Drive resume from the ledger's per-layer state. In PR1 the index domain
    // (index + checkpoint, which rides the index DEK) is the only executable
    // layer; WAL and cold are recorded `Skipped` and need no resume work. If
    // that domain is still `Pending` we re-run the idempotent pass; if it is
    // already `Complete` we skip straight to verification/clear.
    let index_domain_pending = matches!(ledger.index, LayerStatus::Pending)
        || matches!(ledger.checkpoint, LayerStatus::Pending);

    let logger = EncryptionAuditLogger::from_audit_config(&enc_cfg.audit);
    let report = match ledger.direction {
        RotationDirection::Forward => {
            let progress = if index_domain_pending {
                engine.re_encrypt(&mut |_| true).map_err(rotation_err)?
            } else {
                RotationProgress::default()
            };
            engine.complete().map_err(rotation_err)?;
            // DEFECT #3617-PR2: only clear the ledger when the WAL layer actually
            // finished retiring its old generation. If an old-gen segment still
            // survives, leave the ledger PENDING and surface an error so a later
            // resume completes it — never report a completed resume while a
            // stranded old-DEK tail remains (which would let the operator drop the
            // old key and wedge startup).
            if wal_incomplete {
                return Err(StorageError::InconsistentState {
                    reason: "WAL key rotation resume incomplete: old-generation segment(s) remain \
                             after retirement. Ledger left pending for a later resume; do NOT drop \
                             the old key until it completes."
                        .to_string(),
                }
                .into());
            }
            // DEFECT #3617-PR2 (resume-path double-crash): when the startup path
            // deferred WAL retirement, the ledger MUST stay PENDING until
            // `finalize_resumed_wal_rotation` has synchronously snapshotted the
            // replayed state and retired the old-generation segments. Clearing it
            // here (before the deferred retire) would re-open the very data-loss
            // window this fix closes. The index re-encrypt + `complete()` above
            // are durable and idempotent, so leaving the ledger for the finalize
            // pass is safe and re-entrant across another crash.
            //
            // A cold layer that is `Complete` defers it too: the cold store opens
            // later, and it takes the new key from the ledger.
            if !wal_finalize_deferred && !cold_in_scope && !subject_keyring_pending {
                finish_rotation(manager, enc_cfg, &ledger)?;
                logger.log(&AuditEvent::RotationCompleted {
                    new_version: ledger.new_version,
                    duration_ms: started.elapsed().as_millis() as u64,
                });
            }
            RotationReport {
                old_version,
                new_version: ledger.new_version,
                files_total: progress.files_total,
                files_reencrypted: progress.files_reencrypted,
                files_skipped: progress.files_skipped,
                duration_ms: started.elapsed().as_millis() as u64,
            }
        }
        RotationDirection::Cancel => {
            // Reverse pass: roll every migrated file back to the OLD key and
            // retire the new generation. The dataset returns to the pre-rotation
            // (old-key) state; the breadcrumb records old_version as "new" so
            // report.new_version reflects the surviving generation.
            engine.cancel().map_err(rotation_err)?;
            clear_rotation_state(manager);
            logger.log(&AuditEvent::RotationCompleted {
                new_version: old_version,
                duration_ms: started.elapsed().as_millis() as u64,
            });
            RotationReport {
                old_version: ledger.new_version,
                new_version: old_version,
                files_total: 0,
                files_reencrypted: 0,
                files_skipped: 0,
                duration_ms: started.elapsed().as_millis() as u64,
            }
        }
        // A `direction=enable` (or `direction=disable`, Issue #3616 PR4) ledger is
        // short-circuited to `Ok(None)` at the top of this function (the rotation
        // resume paths never drive a migration engine), so it can never reach this
        // match.
        RotationDirection::Enable | RotationDirection::Disable => {
            unreachable!("enable/disable ledgers are skipped before rotation resume")
        }
    };

    Ok(Some(report))
}

/// Phase 2 of a startup-resumed WAL key rotation (Issue #3617 PR2): retire the
/// old-generation WAL segments and clear the ledger, AFTER the startup replay has
/// been captured by a synchronous persist.
///
/// This closes the resume-path double-crash data-loss window. On the startup
/// path [`resume_pending_rotation`] (called with `wal_persist = None`) installs
/// both WAL generations but does NOT retire — because at that point the index
/// state is not loaded, so a persist would snapshot empty state and retiring the
/// old-generation segments would strand the `[checkpoint, seal)` writes that live
/// only in the in-RAM replay buffer. Once `db::config` has loaded the snapshot
/// and replayed the WAL into current state, it calls this function, which:
///
/// 1. re-installs the new WAL generation (idempotent),
/// 2. force-rolls under the new DEK, runs `persist` (a SYNCHRONOUS
///    `persist_indexes()` capturing the now-replayed state) AFTER the seal and
///    BEFORE the retire — reusing the forward-path `roll_and_retire_wal`
///    ordering verbatim — then retires the sealed old-generation segments, and
/// 3. once no old-generation segment remains, marks the WAL layer complete and
///    clears the ledger.
///
/// So no old-generation WAL segment is ever deleted until its entries are durable
/// in the index snapshot — on BOTH the forward and resume paths.
///
/// A no-op (returns `Ok(())`) when no ledger is present, the WAL layer is not
/// `Pending`, or the WAL is unencrypted — so `db::config` can call it
/// unconditionally on the encrypted-persistent startup path. Completion-gated
/// exactly like the forward path: if a stale old-generation segment cannot be
/// retired, the ledger is left PENDING and an error is surfaced so a later resume
/// finishes it (never reports success while a stranded old-DEK tail survives).
///
/// # Errors
///
/// Returns an error if the recorded new key source cannot be sourced, the persist
/// fails, the roll/retire fails, or a stale old-generation segment survives
/// retirement (ledger left pending).
pub fn finalize_resumed_wal_rotation(
    manager: &Arc<IndexPersistenceManager>,
    enc_cfg: &EncryptionConfig,
    wal: &ConcurrentWalSystem,
    persist: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let Some(ledger) = read_rotation_state(manager)? else {
        return Ok(());
    };
    if matches!(
        ledger.direction,
        RotationDirection::Enable | RotationDirection::Disable
    ) {
        return Ok(());
    }
    if !matches!(ledger.wal, LayerStatus::Pending) {
        return Ok(());
    }
    let Some(wal_keyring) = wal.wal_keyring() else {
        return Ok(());
    };

    // Re-derive + re-install the new WAL generation (idempotent: it was already
    // installed by `resume_pending_rotation` / `install_pending_wal_generations`).
    let new_wal_dek = derive_wal_dek(
        load_mek_checked(&ledger, enc_cfg.key_derivation)?,
        enc_cfg.key_derivation,
    )
    .map_err(rotation_err)?;
    let new_wal_cipher: Arc<dyn Cipher> = Arc::from(create_cipher(enc_cfg.algorithm, &new_wal_dek));
    wal_keyring.add_generation(ledger.new_version, Arc::clone(&new_wal_cipher));

    // Seal → persist (captures the replayed `[checkpoint, seal)` writes into the
    // durable index snapshot) → retire. Identical ordering to the forward path.
    roll_and_retire_wal(wal, new_wal_cipher, ledger.new_version, persist)?;

    // Completion-gated: only mark complete + clear once every old-generation
    // segment is gone; otherwise leave the ledger PENDING for a later resume.
    if !wal.all_segments_use_key_version(ledger.new_version) {
        return Err(StorageError::InconsistentState {
            reason:
                "WAL key rotation resume-finalize incomplete: old-generation segment(s) remain \
                     after retirement. Ledger left pending for a later resume; do NOT drop the old \
                     key until it completes."
                    .to_string(),
        }
        .into());
    }
    mark_wal_complete(manager)?;
    // Issue #3617 PR3: if the cold layer is still `Pending`, LEAVE the ledger for
    // `finalize_resumed_cold_rotation` (which runs after the cold store is built)
    // to complete cold and clear it. Clearing here would drop the ledger while
    // cold values are still half-rotated, wedging a provider switch. Slice 5: the
    // subject-keyring layer settles even later, so also defer while it is
    // `Pending` (its finalize runs after the cold finalize and clears last).
    finish_rotation_if_settled(manager, enc_cfg)
}

/// Install the new cold DEK generation of a pending rotation, so that the cold
/// store reads the values of both generations. A no-op when no pending rotation has
/// a cold layer. A cold layer that is done counts too: the rotation can stop after
/// it, and then every value has the new key.
///
/// Idempotent: a re-run replaces the same-version generation. The old generation
/// is the cold store's provisioned single generation, still live for reading
/// old-DEK values.
///
/// # Errors
///
/// Returns an error if the recorded new key source cannot be sourced.
pub(crate) fn install_pending_cold_generation(
    manager: &Arc<IndexPersistenceManager>,
    enc_cfg: &EncryptionConfig,
    cold: &RedbColdStorage,
) -> Result<()> {
    pending_cold_rotation(manager, enc_cfg, cold).map(|_| ())
}

/// [`install_pending_cold_generation`]. Returns the ledger if the rotation has a
/// cold layer.
fn pending_cold_rotation(
    manager: &Arc<IndexPersistenceManager>,
    enc_cfg: &EncryptionConfig,
    cold: &RedbColdStorage,
) -> Result<Option<RotationLedger>> {
    let Some(ledger) = read_rotation_state(manager)? else {
        return Ok(None);
    };
    let is_key_change = matches!(
        ledger.direction,
        RotationDirection::Enable | RotationDirection::Disable
    );
    if is_key_change || matches!(ledger.cold, LayerStatus::Skipped) || !cold.is_encrypted() {
        return Ok(None);
    }
    let new_cold_dek = derive_cold_dek(
        load_mek_checked(&ledger, enc_cfg.key_derivation)?,
        enc_cfg.key_derivation,
    )
    .map_err(rotation_err)?;
    let new_cold_cipher: Arc<dyn Cipher> =
        Arc::from(create_cipher(enc_cfg.algorithm, &new_cold_dek));
    cold.install_cold_generation(ledger.new_version, new_cold_cipher)?;
    Ok(Some(ledger))
}

/// Finalize a startup-resumed COLD (redb) key rotation (Issue #3617 PR3),
/// completing the transactional bulk re-encrypt and clearing the ledger.
///
/// The durable `open()` path calls this AFTER [`resume_pending_rotation`] and
/// [`finalize_resumed_wal_rotation`] have run (index + WAL are re-keyed first),
/// so cold is the LAST layer to settle and this function performs the final ledger clear. It is
/// idempotent and resumable:
///
/// 1. re-derive + install the new cold DEK generation (the old generation is
///    already the cold store's provisioned single generation);
/// 2. run [`RedbColdStorage::reencrypt_cold_values`], which resumes from the
///    durable redb cursor and skips any value already wrapped at the target
///    version — so a crash mid-batch resumes with no double-encrypt;
/// 3. retire the old cold generation, mark `layer.cold=complete`, and clear the
///    ledger (every layer has now settled).
///
/// A no-op (`Ok(())`) when no ledger is present, the cold layer is `Skipped`,
/// or the cold store is unencrypted — so `db::config` can call it unconditionally
/// on the encrypted-persistent startup path.
///
/// # Crash caveat: resume under the OLD key, THEN switch (inherited from PR2)
///
/// This is the inherent "resume under old key, then switch" contract of a
/// full-MEK rotation, structurally identical to PR2's WAL resume contract
/// (`install_pending_wal_generations`). While a rotation is `Pending`, the
/// **old** MEK must remain available to finish it: the cold store is opened at
/// its provisioned OLD generation, and the still-half-rotated `ACV1@base`
/// (old-DEK) values are decrypted with that old cold DEK during the resumed bulk
/// pass. If instead the operator reopens under the **new** key alone while a
/// rotation crashed mid-cold-pass, the surviving old-DEK values can no longer be
/// decrypted — the read is a **loud** AEAD authentication failure, so `open()`
/// returns `Err` and the DB is unopenable rather than silently returning wrong
/// data. Recovery is straightforward and lossless: reopen once under the OLD key
/// so this resume completes (re-wrapping every value at the new generation and
/// clearing the ledger), after which the new key alone reads everything. The
/// fault is therefore availability-only and fully recoverable, never integrity
/// loss.
///
/// # Errors
///
/// Returns an error if the recorded new key source cannot be sourced or the bulk
/// re-encrypt pass fails (a genuine wrong/absent key surfaces loudly; the ledger
/// is left `Pending` for a later resume).
pub fn finalize_resumed_cold_rotation(
    manager: &Arc<IndexPersistenceManager>,
    enc_cfg: &EncryptionConfig,
    cold: &RedbColdStorage,
) -> Result<()> {
    let Some(ledger) = pending_cold_rotation(manager, enc_cfg, cold)? else {
        return Ok(());
    };

    // Resume the bulk re-encrypt from the redb cursor (skips already-wrapped
    // values), retire the old generation, then complete + clear the ledger —
    // UNLESS the subject-keyring layer is still `Pending` (Slice 5), in which case
    // leave the ledger for `finalize_resumed_subject_keyring_rotation` to settle
    // last (mirrors how `finalize_resumed_wal_rotation` defers to cold).
    if matches!(ledger.cold, LayerStatus::Pending) {
        cold.reencrypt_cold_values(ledger.new_version)?;
    }
    cold.retire_cold_generations(ledger.new_version)?;
    mark_cold_complete(manager)?;
    finish_rotation_if_settled(manager, enc_cfg)
}

/// Finalize a startup- or live-resumed crypto-shred SUBJECT-KEYRING re-wrap
/// (Slice 5), completing the re-wrap pass and clearing the rotation ledger.
///
/// The subject keyring is the LAST layer to settle in a full-MEK rotation: it
/// runs after index / WAL / cold have all been re-keyed (each of those finalize
/// passes now defers the ledger clear while `layer.subject_keyring` is
/// `Pending`), so this function performs the final ledger clear. It is
/// idempotent and resumable:
///
/// 1. re-derive the OLD subject-wrap cipher from the CURRENT (live) MEK — during
///    a resume-under-old-key the encryption config still points at the old key —
///    and the NEW subject-wrap cipher from the ledger's recorded new source;
/// 2. run [`CryptoShredState::rewrap_keyring`], which skips erased subjects and
///    entries already at the target version, so a crash mid-pass resumes with no
///    double-wrap and no error;
/// 3. mark `layer.subject_keyring=complete` and clear the ledger.
///
/// A no-op (`Ok(())`) when no ledger is present, the layer is not `Pending`, or
/// the direction is `enable` — so `db::config` and the live resume can call it
/// unconditionally.
///
/// # Crash caveat: keep the OLD MEK available until this completes
///
/// Identical in spirit to the cold layer's contract
/// ([`finalize_resumed_cold_rotation`]): while `layer.subject_keyring` is
/// `Pending`, the OLD MEK must remain the live encryption source so the old
/// subject-wrap cipher can unwrap the still-old-generation per-subject DEKs
/// during this resumed pass. If the operator instead reopens under the NEW key
/// alone while the re-wrap crashed mid-pass, the surviving old-generation wrapped
/// DEKs can no longer be unwrapped — a **loud** AEAD authentication failure, so
/// the pass returns `Err` rather than silently corrupting the keyring. Recovery
/// is lossless: reopen once under the OLD key so this resume completes (re-wrapping
/// every entry at the new generation and clearing the ledger), after which the new
/// key alone unwraps everything. The fault is availability-only, never data loss.
///
/// # Errors
///
/// Returns an error if the old or new MEK cannot be sourced, or the re-wrap pass
/// fails (a genuine wrong/absent key surfaces loudly; the ledger is left
/// `Pending` for a later resume).
#[cfg(feature = "audit-export")]
pub fn finalize_resumed_subject_keyring_rotation(
    manager: &Arc<IndexPersistenceManager>,
    enc_cfg: &EncryptionConfig,
    crypto_shred: &crate::db::crypto_shred::CryptoShredState,
) -> Result<()> {
    let Some(ledger) = read_rotation_state(manager)? else {
        return Ok(());
    };
    if matches!(ledger.direction, RotationDirection::Enable) {
        return Ok(());
    }
    if !matches!(ledger.subject_keyring, LayerStatus::Pending) {
        return Ok(());
    }

    // OLD subject-wrap cipher from the live (old) MEK; NEW from the ledger source.
    let old_dek = derive_subject_wrap_dek(
        load_mek(&enc_cfg.key_provider).map_err(rotation_err)?,
        enc_cfg.key_derivation,
    )
    .map_err(rotation_err)?;
    let new_dek = derive_subject_wrap_dek(
        load_mek(&ledger.new_source).map_err(rotation_err)?,
        enc_cfg.key_derivation,
    )
    .map_err(rotation_err)?;
    let old_cipher: Arc<dyn Cipher> = Arc::from(create_cipher(enc_cfg.algorithm, &old_dek));
    let new_cipher: Arc<dyn Cipher> = Arc::from(create_cipher(enc_cfg.algorithm, &new_dek));

    crypto_shred
        .rewrap_keyring(old_cipher.as_ref(), &new_cipher, ledger.new_version)
        .map_err(|e| rotation_err(RotationError::KeyProvider(e.to_string())))?;
    mark_subject_keyring_complete(manager)?;

    // The subject keyring normally settles last, so it clears the rotation
    // ledger — BUT only when no other layer is still `Pending`. If a
    // cold+keyring rotation crashed and was reopened WITHOUT the cold tier
    // (cold stays `Pending`), clearing here would DROP the still-pending cold
    // layer, a regression from the pre-Slice-5 safe wedge. Gate the clear on
    // the OTHER layers being settled. If a layer is left pending, leave the ledger for
    // that layer's own finalize (or a reopen with the missing tier) to settle.
    finish_rotation_if_settled(manager, enc_cfg)
}

/// Fail-closed guard for a crypto-shred subject-keyring re-wrap left `Pending`
/// by a crash, when THIS binary was built WITHOUT the crypto-shred
/// (`audit-export`) feature (Slice 5 review 4b).
///
/// The only finalizer that can complete a subject-keyring re-wrap
/// ([`finalize_resumed_subject_keyring_rotation`]) is `#[cfg(feature =
/// "audit-export")]`. So an `audit-export` binary that crashed mid-keyring
/// (ledger `subject_keyring = Pending`), then reopened by a NON-`audit-export`
/// binary, would have NO finalizer and NO diagnostic — the ledger would wedge
/// `Pending` forever. Mirror
/// [`AletheiaDB::fail_if_pending_enable_cold_without_tier`]: surface the stuck
/// state as an actionable `FailedPrecondition` instead of silent limbo. Wired
/// into the startup path (`db::config`) on the non-`audit-export` side. This
/// function is deliberately NOT feature-gated so it compiles and runs when
/// crypto-shred is absent.
///
/// A guarded no-op when no ledger is present, it is an `enable` ledger, or the
/// subject-keyring layer is not `Pending`.
///
/// # Errors
/// [`Error::FailedPrecondition`] when a forward/cancel rotation ledger records
/// `subject_keyring = Pending` and the crypto-shred feature is absent.
///
/// Gated to the non-`audit-export` build: when the crypto-shred feature IS
/// present, [`finalize_resumed_subject_keyring_rotation`] completes the re-wrap
/// instead, so this guard would be dead code.
#[cfg(not(feature = "audit-export"))]
pub(crate) fn fail_if_pending_subject_keyring_without_crypto_shred(
    manager: &IndexPersistenceManager,
) -> Result<()> {
    let Some(ledger) = read_rotation_state(manager)? else {
        return Ok(());
    };
    if matches!(ledger.direction, RotationDirection::Enable) {
        return Ok(());
    }
    if matches!(ledger.subject_keyring, LayerStatus::Pending) {
        return Err(Error::FailedPrecondition(
            "rotation ledger records a pending crypto-shred subject-keyring re-wrap, but this \
             binary was built without the crypto-shred / `audit-export` feature; reopen with the \
             crypto-shred / `audit-export` feature enabled to complete the subject-keyring re-wrap"
                .to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
