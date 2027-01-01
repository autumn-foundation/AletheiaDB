//! Index-layer key-rotation re-encryption engine (Issue #488).
//!
//! Rebuilds every encrypted index file under a data directory from an old key
//! generation to a new one, in place, crash-safely, and resumably. It is the
//! real work behind key rotation: the counter-only
//! [`KeyRotationManager`](crate::encryption::KeyRotationManager) tracks the
//! version state machine, while this engine actually rewrites persisted bytes.
//!
//! # How it works
//!
//! Every encrypted index file is self-describing: Issue #481's 10-byte plaintext
//! header carries the `key_version` that wrote it. During a rotation the data
//! dir holds a MIX of old- and new-key files; the engine:
//!
//! 1. Holds BOTH generations in an [`IndexKeyring`](super::common::IndexKeyring)
//!    (so live reads dispatch on the header `key_version`).
//! 2. Walks the `indexes/` tree and, for each file still tagged with the OLD
//!    `key_version`, decrypts it with the old generation and re-encrypts it with
//!    the NEW generation, publishing atomically via temp-write + rename
//!    (a crash mid-file leaves either the intact old or the intact new file,
//!    never a torn one).
//! 3. Skips files already at the new `key_version` — the per-file header IS the
//!    progress marker, so a resumed pass converges idempotently.
//!
//! `complete` refuses while any old-key file remains; only then is the old
//! generation retired. `cancel` re-encrypts any already-migrated file back to
//! the old generation (a reverse pass) and retires the new generation, leaving
//! a uniform old-key dataset identical to the pre-`begin` state. Both
//! generations stay live for the whole operation, so reads never fail.

use crate::storage::sorted_files::{check_key_of, key_version_of};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::atomic_write;
use super::common::{
    ENC_HEADER_LEN, IndexKeyring, decrypt_index_bytes, decrypt_index_bytes_with_keyring,
    encrypt_index_bytes_versioned, index_file_algorithm_id, index_file_key_version,
    is_encrypted_index,
};
use crate::encryption::cipher::Cipher;

/// Errors from the index key-rotation engine.
#[derive(Debug, thiserror::Error)]
pub enum RotationError {
    /// Encryption is not configured (no cipher), so there is nothing to rotate.
    #[error("index encryption is not configured; cannot rotate keys")]
    NotConfigured,
    /// The new key derives the same index DEK as the old key.
    #[error("new key equals the current key; rotation would be a no-op and risk nonce reuse")]
    SameKey,
    /// Index-only key rotation was requested while one or more OTHER layers
    /// (WAL / checkpoint / cold storage) are still encrypted under the current
    /// MEK. Rotating only the index tree to a new MEK and then switching the key
    /// provider would leave those layers undecryptable — catastrophic loss — so
    /// v1 refuses (Issue #488 P0.1). Full-MEK rotation across every layer is a
    /// documented follow-up.
    #[error(
        "index-only key rotation is unsupported while other encrypted-at-rest \
         layers are present ({layers}); rotating the index alone to a new key \
         would leave those layers undecryptable"
    )]
    UnsupportedWhileEncryptedLayersPresent {
        /// Comma-separated names of the still-encrypted layers (e.g. "wal").
        layers: String,
    },
    /// A cancel (reverse) pass was requested for a rotation whose durable ledger
    /// records one or more NON-index layers — the WAL, the cold (redb) tier, or
    /// the crypto-shred subject keyring — as in flight or already re-keyed
    /// (Issue #3783).
    ///
    /// The cancel driver only reverses the index/checkpoint tree; it has no
    /// counterpart to the forward path's WAL / cold / subject-keyring passes. So
    /// cancelling from such a ledger would roll the index back to the OLD key
    /// while leaving those layers on the NEW one — a **split-key** database — and
    /// then report success, telling the operator the new key was never adopted
    /// and can be discarded. Discarding it would make every new-DEK WAL segment,
    /// every re-wrapped cold value, and every re-wrapped per-subject DEK
    /// permanently undecryptable.
    ///
    /// Refusing turns that silent corruption into a loud, actionable failure:
    /// roll FORWARD with `keys rotate --resume` (the forward pass IS symmetric
    /// and idempotent across every layer), keeping the old key available until it
    /// completes. Mirrors the shape of
    /// [`UnsupportedWhileEncryptedLayersPresent`](RotationError::UnsupportedWhileEncryptedLayersPresent).
    #[error(
        "cannot cancel this key rotation: it already moved other encrypted-at-rest \
         layer(s) onto the new key ({layers}), and the cancel pass only rolls back \
         the index/checkpoint layer — rolling back now would leave the database \
         split-key (index on the old key, those layers on the new one). Roll \
         FORWARD instead with `keys rotate --resume`, and keep the old key \
         available until it completes; do NOT discard the new key"
    )]
    UnsupportedCancelWithRekeyedLayers {
        /// Comma-separated `layer=status` pairs naming the layers that block the
        /// cancel (e.g. `"wal=complete, cold=pending"`). Never key material.
        layers: String,
    },
    /// A rotation is already in progress.
    #[error("a key rotation is already in progress")]
    AlreadyInProgress,
    /// No rotation is in progress.
    #[error("no key rotation is in progress")]
    NotInProgress,
    /// A file is stamped with the current (new) `key_version` but does NOT
    /// authenticate under the current key — evidence of a foreign key
    /// generation (e.g. an earlier interrupted rotation stamped the same version
    /// number with a *different* key). Treating it as already-migrated would let
    /// `complete` retire the old key over a file only the old key can read, so
    /// the rotation wedges here instead (Issue #488 P0.3).
    #[error(
        "index file {path} is stamped with the current key_version but does not \
         decrypt under the current key (foreign key generation); manual \
         intervention required"
    )]
    ForeignKeyVersionFile {
        /// The offending file.
        path: PathBuf,
    },
    /// `complete` was called while old-key files remain.
    #[error("cannot complete rotation: {remaining} index file(s) still hold the old key")]
    OldKeyFilesRemain {
        /// How many files are still tagged with a non-current key_version.
        remaining: usize,
    },
    /// A key provider failed while sourcing an MEK.
    #[error("key provider error: {0}")]
    KeyProvider(String),
    /// Filesystem error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// Index persistence error (decrypt/encrypt/serialize).
    #[error("index error: {0}")]
    Index(#[from] super::error::IndexPersistenceError),
}

/// Progress of a re-encryption pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RotationProgress {
    /// Total encrypted index files considered in this pass.
    pub files_total: usize,
    /// Files processed so far (re-encrypted + skipped).
    pub files_done: usize,
    /// Files re-encrypted to the new key so far.
    pub files_reencrypted: usize,
    /// Files skipped because they were already at the new key.
    pub files_skipped: usize,
}

/// Read-only classification of the on-disk index files by key generation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RotationStatus {
    /// Encrypted files stamped with the current (new) `key_version`.
    pub at_current: usize,
    /// Encrypted files stamped with a non-current (old) `key_version`.
    pub at_old: usize,
    /// Encrypted files whose `key_version` matches no held generation.
    pub unknown: usize,
    /// Plaintext (non-encrypted) files encountered.
    pub plaintext: usize,
}

impl RotationStatus {
    /// True when no old-key or unknown-key encrypted files remain.
    #[must_use]
    pub fn is_fully_rotated(&self) -> bool {
        self.at_old == 0 && self.unknown == 0
    }
}

/// Result of the manifest-/index-body decrypt probe (Issue #3618).
///
/// [`RotationStatus`] classifies files by their 10-byte `AEIX` header
/// `key_version` ONLY; it never AEAD-decrypts the body. A wrong key that happens
/// to share the same `key_version` number therefore passes header classification
/// (`unknown == 0`) even though it cannot actually decrypt anything — a
/// false-PASS for `encryption verify`. This report captures an *active* decrypt
/// probe: it attempts to AEAD-decrypt representative index bodies with the live
/// keyring and records what actually authenticated.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecryptProbeReport {
    /// Number of encrypted files whose body the probe actually attempted to
    /// decrypt (bounded — see [`IndexKeyRotation::verify_decryptable`]).
    pub probed: usize,
    /// Probed files whose body AEAD-decrypted successfully under the keyring.
    pub decrypted_ok: usize,
    /// Plaintext (non-`AEIX`) files encountered — skipped, NOT a failure.
    pub plaintext: usize,
    /// Paths of probed files whose body did NOT decrypt (wrong key material or
    /// corruption). Path only — never any key bytes.
    pub decrypt_failed: Vec<PathBuf>,
}

impl DecryptProbeReport {
    /// True when the probe attempted at least one decrypt and none failed.
    #[must_use]
    pub fn all_decrypted(&self) -> bool {
        self.decrypt_failed.is_empty()
    }
}

/// Per-file outcome of the byte-level re-encryption primitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileOutcome {
    Reencrypted,
    SkippedAlreadyNew,
    SkippedPlaintext,
}

/// The index re-encryption engine. Holds both key generations for the duration
/// of a rotation and rewrites files from the old generation to the new.
pub struct IndexKeyRotation {
    /// The `indexes/` directory whose encrypted files are rotated.
    indexes_dir: PathBuf,
    /// Shared keyring holding both generations (dispatches live reads/writes).
    keyring: IndexKeyring,
    /// Old (retiring) generation.
    old_version: u32,
    old_cipher: Arc<dyn Cipher>,
    /// New (current) generation.
    new_version: u32,
    new_cipher: Arc<dyn Cipher>,
}

impl IndexKeyRotation {
    /// Construct an engine over `indexes_dir` for a rotation from `old` to
    /// `new`. The `keyring` MUST already hold both generations (the new one
    /// current); the engine mutates it only at `complete`/`cancel` to retire a
    /// generation.
    pub(crate) fn new(
        indexes_dir: impl Into<PathBuf>,
        keyring: IndexKeyring,
        old_version: u32,
        old_cipher: Arc<dyn Cipher>,
        new_version: u32,
        new_cipher: Arc<dyn Cipher>,
    ) -> Self {
        Self {
            indexes_dir: indexes_dir.into(),
            keyring,
            old_version,
            old_cipher,
            new_version,
            new_cipher,
        }
    }

    /// The `key_version` new files are stamped with.
    #[must_use]
    pub fn new_version(&self) -> u32 {
        self.new_version
    }

    /// The retiring `key_version`.
    #[must_use]
    pub fn old_version(&self) -> u32 {
        self.old_version
    }

    /// Scan the index files and classify them by key generation without
    /// rewriting anything (dry-run / verify probe).
    pub fn status(&self) -> Result<RotationStatus, RotationError> {
        let mut status = RotationStatus::default();
        for path in self.enumerate_index_files()? {
            match peek_key_version(&path)? {
                None => status.plaintext += 1,
                Some(v) if v == self.new_version => status.at_current += 1,
                Some(v) if v == self.old_version => status.at_old += 1,
                Some(_) => status.unknown += 1,
            }
        }
        for (_, version) in self.sorted_files()? {
            match version {
                None => status.plaintext += 1,
                Some(v) if v == self.new_version => status.at_current += 1,
                Some(v) if v == self.old_version => status.at_old += 1,
                Some(_) => status.unknown += 1,
            }
        }
        Ok(status)
    }

    /// Actively probe that index bodies decrypt under the live keyring
    /// (Issue #3618).
    ///
    /// [`status`](Self::status) classifies files by their `AEIX` header
    /// `key_version` alone and cannot catch a wrong key that shares the same
    /// version number (the body is never touched). This probe closes that hole:
    /// it AEAD-decrypts representative index *bodies* through the keyring and
    /// reports which authenticated. A wrong key (or a corrupted body) fails the
    /// AEAD auth tag — the header is AAD — so `decrypt_failed` becomes non-empty.
    ///
    /// **Bounded cost.** `verify` is an operator command, not a hot path, and
    /// decrypting every file of a huge database would be wasteful. The probe
    /// therefore decrypts the manifest body (the small canonical file every
    /// encrypted database writes) plus ONE representative encrypted file per
    /// distinct `key_version` actually present on disk. That fully catches a
    /// uniformly-wrong configured key — the Issue #3618 scenario — since a wrong
    /// key fails on the very first file of each generation.
    ///
    /// Plaintext (non-`AEIX`) files are counted under `plaintext` and skipped;
    /// they are not decrypt failures. Recorded failure paths never carry key
    /// material.
    pub fn verify_decryptable(&self) -> Result<DecryptProbeReport, RotationError> {
        use std::collections::HashSet;

        let mut report = DecryptProbeReport::default();
        let mut probed_versions: HashSet<u32> = HashSet::new();
        let mut probed_sorted: HashSet<u32> = HashSet::new();
        let manifest_path = self.indexes_dir.join("manifest.idx");

        // Walk EVERY non-scratch file (not just encrypted ones) so plaintext
        // files are counted rather than silently invisible. Sorted for a
        // deterministic representative per key-version.
        let mut files = Vec::new();
        if self.indexes_dir.exists() {
            collect_all_files(&self.indexes_dir, &mut files)?;
        }
        files.sort();

        for path in files {
            // verify may run against a LIVE db: a file listed a moment ago can be
            // removed/renamed by a concurrent writer's atomic_write between the
            // scan and this read. A vanished file is benign — skip it rather than
            // fail the probe; any OTHER io error still propagates. Peek only the
            // 10-byte header first (index files can be up to ~100GB, so reading a
            // whole body just to read its key_version would risk OOM); the full
            // body is read ONLY for a file we actually decrypt-probe.
            if let Some(version) = sorted_file_key_version(&path)? {
                match version {
                    None => report.plaintext += 1,
                    // Its number has to be new to the probe, as below.
                    Some(version) if probed_sorted.insert(version) => {
                        report.probed += 1;
                        if check_key_of(&path, &self.keyring).is_ok() {
                            report.decrypted_ok += 1;
                        } else if path.exists() {
                            report.decrypt_failed.push(path);
                        }
                    }
                    Some(_) => {}
                }
                continue;
            }
            let key_version = match peek_key_version(&path) {
                Ok(Some(v)) => v,
                // Not an AEIX-encrypted file: plaintext, skip (not a failure).
                Ok(None) => {
                    report.plaintext += 1;
                    continue;
                }
                Err(RotationError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            // Bounded cost: always probe the manifest body; otherwise probe only
            // the first file seen for each distinct key_version.
            let is_manifest = path == manifest_path;
            let first_of_version = probed_versions.insert(key_version);
            if !is_manifest && !first_of_version {
                continue;
            }
            // Only now read the full body — the file we will actually
            // decrypt-probe (bounded to the manifest + one file per key_version).
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            report.probed += 1;
            match decrypt_index_bytes_with_keyring(&bytes, &path, Some(&self.keyring)) {
                Ok(_) => report.decrypted_ok += 1,
                // Path only — never any key bytes.
                Err(_) => report.decrypt_failed.push(path),
            }
        }
        Ok(report)
    }

    /// Re-encrypt every old-key file to the new key (forward pass).
    ///
    /// Idempotent and resumable: files already at the new key are skipped, so a
    /// crash-interrupted pass converges when re-run. `progress` is invoked after
    /// each file; returning `false` stops the pass early (used to simulate a
    /// crash mid-rotation in tests), leaving a valid mix that a later call
    /// finishes.
    pub fn re_encrypt(
        &self,
        progress: &mut dyn FnMut(RotationProgress) -> bool,
    ) -> Result<RotationProgress, RotationError> {
        let files = self.enumerate_index_files()?;
        let mut p = RotationProgress {
            files_total: files.len(),
            ..Default::default()
        };
        for path in files {
            match self.reencrypt_one(&path, self.new_version, &self.new_cipher)? {
                FileOutcome::Reencrypted => p.files_reencrypted += 1,
                FileOutcome::SkippedAlreadyNew | FileOutcome::SkippedPlaintext => {
                    p.files_skipped += 1
                }
            }
            p.files_done += 1;
            if !progress(p) {
                break;
            }
        }
        Ok(p)
    }

    /// Verify a full pass completed (zero old/unknown encrypted files remain)
    /// AND that every file claiming the new `key_version` actually authenticates
    /// under the new key.
    ///
    /// Binding verification to key IDENTITY, not just the version NUMBER, closes
    /// the double-rotation hole (Issue #488 P0.3): a file stamped with
    /// `new_version` by a *different* key (from an earlier interrupted rotation)
    /// is not silently counted as migrated — it wedges the rotation with
    /// [`RotationError::ForeignKeyVersionFile`] so [`complete`](Self::complete)
    /// can never retire the old key over a file only the old key can read.
    pub fn verify_complete(&self) -> Result<(), RotationError> {
        let mut remaining = 0;
        for path in self.enumerate_index_files()? {
            let bytes = std::fs::read(&path)?;
            match index_file_key_version(&bytes) {
                // Not an encrypted-index file (enumeration already excludes
                // these, but stay defensive).
                None => {}
                Some(v) if v == self.new_version => {
                    // Version says "new" — prove it with an AEAD auth check under
                    // the current key, not the bare number.
                    if decrypt_index_bytes(&bytes, &path, Some(&self.new_cipher)).is_err() {
                        return Err(RotationError::ForeignKeyVersionFile { path });
                    }
                }
                // Old or unknown key generation still present.
                Some(_) => remaining += 1,
            }
        }
        // This engine cannot rewrite these. The database replaces them before it
        // starts a rotation, so none is left here.
        let is_old = |version: &Option<u32>| *version != Some(self.new_version);
        remaining += self
            .sorted_files()?
            .iter()
            .filter(|(_, v)| is_old(v))
            .count();
        if remaining > 0 {
            return Err(RotationError::OldKeyFilesRemain { remaining });
        }
        Ok(())
    }

    /// Finish the rotation: require a fully-rotated dataset, then retire the old
    /// generation from the keyring so the old key can be dropped.
    pub fn complete(&self) -> Result<(), RotationError> {
        self.verify_complete()?;
        self.keyring.retain_only(self.new_version);
        Ok(())
    }

    /// Roll back: re-encrypt any already-migrated files back to the OLD key,
    /// then retire the new generation. Leaves a uniform old-key dataset. Both
    /// generations remain live until the reverse pass finishes, so reads stay
    /// correct throughout.
    pub fn cancel(&self) -> Result<(), RotationError> {
        for path in self.enumerate_index_files()? {
            // Reverse: rewrite files currently at the new key back to old.
            self.reencrypt_one(&path, self.old_version, &self.old_cipher)?;
        }
        self.keyring.retain_only(self.old_version);
        Ok(())
    }

    /// Byte-level, format-agnostic re-encryption of a single file to
    /// `target_version` using `target_cipher`. Reads the whole file, dispatches
    /// the decrypt cipher on the header `key_version` via the keyring, and
    /// publishes atomically. Files already at `target_version`, and plaintext
    /// files, are left untouched.
    fn reencrypt_one(
        &self,
        path: &Path,
        target_version: u32,
        target_cipher: &Arc<dyn Cipher>,
    ) -> Result<FileOutcome, RotationError> {
        let bytes = std::fs::read(path)?;
        if !is_encrypted_index(&bytes) {
            return Ok(FileOutcome::SkippedPlaintext);
        }
        let current = index_file_key_version(&bytes).unwrap_or(0);
        if current == target_version {
            // Key-identity binding (Issue #488 P0.3): a matching version NUMBER
            // is not proof this file was written by `target_cipher`. A prior
            // interrupted rotation could have stamped `target_version` with a
            // DIFFERENT key. Confirm the file authenticates under the target key
            // before trusting it as already-migrated; otherwise wedge rather
            // than skip, so a later `complete` never retires the old key over a
            // foreign-key file.
            return match decrypt_index_bytes(&bytes, path, Some(target_cipher)) {
                Ok(_) => Ok(FileOutcome::SkippedAlreadyNew),
                Err(_) => Err(RotationError::ForeignKeyVersionFile {
                    path: path.to_path_buf(),
                }),
            };
        }
        // Decrypt with whichever generation wrote this file (keyring dispatch).
        let plaintext = decrypt_index_bytes_with_keyring(&bytes, path, Some(&self.keyring))?;
        let reencrypted = encrypt_index_bytes_versioned(&plaintext, target_cipher, target_version)?;
        atomic_write(path, &reencrypted)?;
        Ok(FileOutcome::Reencrypted)
    }

    /// Recursively collect every regular file under `indexes_dir` that carries
    /// the encrypted-index header. Temp files (atomic-write scratch and the
    /// native-index decrypt scratch) are skipped by name.
    fn enumerate_index_files(&self) -> Result<Vec<PathBuf>, RotationError> {
        let mut out = Vec::new();
        if self.indexes_dir.exists() {
            collect_index_files(&self.indexes_dir, &mut out)?;
        }
        out.sort();
        Ok(out)
    }

    /// The sorted files of incremental saves, with their key versions.
    fn sorted_files(&self) -> Result<Vec<(PathBuf, Option<u32>)>, RotationError> {
        let mut paths = Vec::new();
        if self.indexes_dir.exists() {
            collect_all_files(&self.indexes_dir, &mut paths)?;
        }
        let mut found = Vec::new();
        for path in paths {
            if let Some(version) = sorted_file_key_version(&path)? {
                found.push((path, version));
            }
        }
        Ok(found)
    }
}

/// Like [`key_version_of`]. A file that a merge removed since is not one.
fn sorted_file_key_version(path: &Path) -> Result<Option<Option<u32>>, RotationError> {
    match key_version_of(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        other => Ok(other?),
    }
}

/// Read only the header bytes of `path` and return its `key_version`, or `None`
/// for a plaintext file or a file too short to carry a header.
fn peek_key_version(path: &Path) -> Result<Option<u32>, RotationError> {
    Ok(peek_header(path)?.and_then(|header| index_file_key_version(&header)))
}

/// Read the header of `path`, or `None` for a file too short to carry one.
fn peek_header(path: &Path) -> Result<Option<[u8; ENC_HEADER_LEN]>, RotationError> {
    use std::io::Read;
    let mut header = [0u8; ENC_HEADER_LEN];
    let mut file = std::fs::File::open(path)?;
    let mut filled = 0usize;
    loop {
        match file.read(&mut header[filled..]) {
            Ok(0) => break,
            Ok(n) => {
                filled += n;
                if filled == header.len() {
                    break;
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok((filled == header.len()).then_some(header))
}

/// The maximum `key_version` stamped across the persisted index files under
/// `indexes_dir` (Issue #488 version-provisioning).
///
/// Reads only file *headers* via [`peek_key_version`]; returns `None` when the
/// directory holds no encrypted-index files (plaintext or empty). The durable
/// `open()` path folds this with the WAL segment version to provision the index
/// keyring's current version, so a rotated-then-reopened database reports the
/// real version instead of a hard-coded 1.
pub(crate) fn max_index_key_version_in_dir(
    indexes_dir: &Path,
) -> Result<Option<u32>, RotationError> {
    let mut files = Vec::new();
    if indexes_dir.exists() {
        collect_index_files(indexes_dir, &mut files)?;
    }
    let mut max: Option<u32> = None;
    for path in files {
        if let Some(v) = peek_key_version(&path)? {
            max = Some(max.map_or(v, |m| m.max(v)));
        }
    }
    Ok(max)
}

/// An encrypted index file and what its header says.
pub(crate) struct EncryptedIndexFile {
    pub(crate) path: PathBuf,
    pub(crate) algorithm_id: u8,
    pub(crate) key_version: u32,
}

/// The encrypted index files under `indexes_dir`, smallest first. Reads only
/// the headers.
pub(crate) fn encrypted_index_files(
    indexes_dir: &Path,
) -> Result<Vec<EncryptedIndexFile>, RotationError> {
    let mut paths = Vec::new();
    if indexes_dir.exists() {
        collect_index_files(indexes_dir, &mut paths)?;
    }
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        if let Some(header) = peek_header(&path)?
            && let Some(key_version) = index_file_key_version(&header)
            && let Some(algorithm_id) = index_file_algorithm_id(&header)
        {
            let len = std::fs::metadata(&path)?.len();
            files.push((
                len,
                EncryptedIndexFile {
                    path,
                    algorithm_id,
                    key_version,
                },
            ));
        }
    }
    files.sort_by(|(a_len, a), (b_len, b)| (a_len, &a.path).cmp(&(b_len, &b.path)));
    Ok(files.into_iter().map(|(_, file)| file).collect())
}

/// Progress of a plaintext → `AEIX` wrap pass (Issue #3616 PR3 enable).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WrapProgress {
    /// Total files considered under the indexes dir (plaintext + already-`AEIX`).
    pub files_total: usize,
    /// Bare plaintext files freshly wrapped into `AEIX` this pass.
    pub files_wrapped: usize,
    /// Files already carrying the `AEIX` header, left untouched (idempotency).
    pub files_skipped: usize,
}

/// Wrap every **bare plaintext** index file under `indexes_dir` into the
/// encrypted `AEIX` format under `cipher`, stamping `key_version` (Issue #3616
/// PR3 — the plaintext → encrypted *enable* migration).
///
/// This is the counterpart the `enable` engine needs but
/// [`IndexKeyRotation::re_encrypt`] cannot provide: `re_encrypt` walks only files
/// that already carry the `AEIX` header and returns
/// [`FileOutcome::SkippedPlaintext`] for a bare file (it rekeys old-gen → new-gen
/// *encrypted* files). Enabling encryption over a plaintext database must do the
/// opposite — take each bare file and produce an `AEIX` file.
///
/// A plaintext index file on disk is exactly the AEAD *plaintext* an encrypted
/// index file wraps (both are `[bitcode_body][crc32:4]` before the header — see
/// [`save_encoded_encrypted`](super::common::save_encoded_encrypted)), so this
/// pass reads the whole file and re-publishes it as
/// `[header][AEAD(whole_file, aad=header)]` atomically (temp-write + rename). The
/// transform is byte-preserving: the encrypted reader (`read_index_file`) decrypts
/// back to the identical original bytes, so a checkpoint / native-`usearch` / any
/// index file round-trips regardless of its internal shape.
///
/// **Idempotent / resumable / crash-safe.** A file already carrying the `AEIX`
/// header is skipped, so a re-run after a crash mid-pass converges (each file is
/// published atomically, so a crash leaves either the intact plaintext or the
/// intact `AEIX` file, never a torn one). Checkpoint files ride the index DEK and
/// format and so are covered by this same pass. Every non-scratch regular file
/// under `indexes_dir` participates (control-plane files such as
/// `rotation.state` / `encryption.state` live in the manager's *base* dir, one
/// level up, and are never enumerated here).
///
/// # Errors
///
/// Returns an error if a file cannot be read, encrypted, or atomically written.
pub(crate) fn wrap_plaintext_index_dir(
    indexes_dir: &Path,
    cipher: &Arc<dyn Cipher>,
    key_version: u32,
) -> Result<WrapProgress, RotationError> {
    let mut files = Vec::new();
    if indexes_dir.exists() {
        collect_all_files(indexes_dir, &mut files)?;
    }
    files.sort();

    let mut progress = WrapProgress {
        files_total: files.len(),
        ..Default::default()
    };
    for path in files {
        let bytes = std::fs::read(&path)?;
        if is_encrypted_index(&bytes) {
            // Already wrapped (a resumed pass, or an interleaved encrypted write).
            progress.files_skipped += 1;
            continue;
        }
        let wrapped = encrypt_index_bytes_versioned(&bytes, cipher, key_version)?;
        atomic_write(&path, &wrapped)?;
        progress.files_wrapped += 1;
    }
    Ok(progress)
}

/// Progress of an `AEIX` → plaintext unwrap pass (Issue #3616 PR4 disable).
///
/// Consumed in non-test builds by the disable-engine driver (via
/// `unwrap_disable_index_files` in `db/rotation.rs`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnwrapProgress {
    /// Total files considered under the indexes dir (`AEIX` + already-plaintext).
    pub files_total: usize,
    /// `AEIX` files freshly decrypted back to bare plaintext this pass.
    pub files_unwrapped: usize,
    /// Files already bare (no `AEIX` header), left untouched (idempotency).
    pub files_skipped: usize,
}

/// Unwrap every **`AEIX`-encrypted** index file under `indexes_dir` back to bare
/// plaintext, decrypting under `cipher` (Issue #3616 PR4 — the encrypted →
/// plaintext *disable* migration; the exact inverse of
/// [`wrap_plaintext_index_dir`]).
///
/// This is the counterpart the `disable` engine needs and the mirror of the
/// enable engine's [`wrap_plaintext_index_dir`]: enable takes each bare file and
/// produces an `AEIX` file; disable takes each `AEIX` file and produces the bare
/// plaintext body it wraps. The wrap is byte-preserving
/// (`[header][AEAD(whole_file, aad=header)]` decrypts back to the identical
/// original `[bitcode_body][crc32:4]` bytes — see
/// [`save_encoded_encrypted`](super::common::save_encoded_encrypted)), so a
/// checkpoint / native-`usearch` / any index file round-trips regardless of its
/// internal shape and the resulting file is byte-identical to the pre-enable
/// plaintext. Every non-header index file is republished atomically (temp-write +
/// rename), exactly as the wrap pass does.
///
/// The decrypt `cipher` is passed explicitly (mirroring the wrap's explicit
/// encrypt cipher): the disable driver derives it once from the recorded key
/// source. A single cipher decrypts every file the enable wrap stamped, since the
/// stamped `key_version` is authenticated as AAD but the key itself is the sole
/// index DEK a disable retires.
///
/// **Idempotent / resumable / crash-safe.** A file already bare (no `AEIX`
/// header) is skipped, so a re-run after a crash mid-pass converges (each file is
/// published atomically, so a crash leaves either the intact `AEIX` file or the
/// intact plaintext file, never a torn one). Control-plane files
/// (`rotation.state` / `encryption.state`) live one level up in the manager's
/// base dir and are never enumerated here.
///
/// # Errors
///
/// Returns an error if a file cannot be read, decrypted (a genuine wrong/absent
/// key — surfaced loudly, never silently left encrypted), or atomically written.
pub(crate) fn unwrap_encrypted_index_dir(
    indexes_dir: &Path,
    cipher: &Arc<dyn Cipher>,
) -> Result<UnwrapProgress, RotationError> {
    let mut files = Vec::new();
    if indexes_dir.exists() {
        collect_all_files(indexes_dir, &mut files)?;
    }
    files.sort();

    let mut progress = UnwrapProgress {
        files_total: files.len(),
        ..Default::default()
    };
    for path in files {
        let bytes = std::fs::read(&path)?;
        if !is_encrypted_index(&bytes) {
            // Already bare (a resumed pass, or a never-encrypted file).
            progress.files_skipped += 1;
            continue;
        }
        let plaintext = decrypt_index_bytes(&bytes, &path, Some(cipher))?;
        atomic_write(&path, &plaintext)?;
        progress.files_unwrapped += 1;
    }
    Ok(progress)
}

/// A temp/scratch file the rotation engine must never treat as an index file.
fn is_scratch_file(name: &str) -> bool {
    name.ends_with(".tmp") || name.contains(".tmp.") || name.starts_with(".aeix-usearch-tmp-")
}

/// Recursively collect every regular, non-scratch file under `dir` — encrypted
/// AND plaintext. Unlike [`collect_index_files`], this does NOT filter to files
/// carrying the `AEIX` header, so the decrypt probe (Issue #3618) can count
/// plaintext files instead of treating them as absent.
fn collect_all_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), RotationError> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_all_files(&path, out)?;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if is_scratch_file(&name) {
            continue;
        }
        out.push(path);
    }
    Ok(())
}

fn collect_index_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), RotationError> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_index_files(&path, out)?;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if is_scratch_file(&name) {
            continue;
        }
        // Only files that are actually encrypted-index files participate.
        if peek_key_version(&path)?.is_some() {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
