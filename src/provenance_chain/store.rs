//! Append-only persistence for the provenance hash chain (Issue #3351).
//!
//! Layout under the chain directory:
//! - `chain.log` — a header (`ALCHAIN1` magic + format-version `u32`) followed by
//!   length-prefixed [`ChainTxRecord`]s (`u32` big-endian frame length, then the
//!   record's binary payload).
//! - `head` — an atomically-rewritten [`ChainHead`] checkpoint (`ALCHEAD1` magic +
//!   version + payload), enabling fast startup without replaying the whole log.
//!
//! The format version names the chain's hash (ADR-0073 Phase 3) and its leaf
//! form (ADR-0092):
//!
//! | Leaves | SHA-256 (32 bytes) | SHA-384 (48 bytes) |
//! |---|---|---|
//! | 0.6.0 and older: an update can bind the id of a structural version | 1 | 2 |
//! | No leaf binds such an id | 3 | 4 |
//!
//! A new store takes the hash it is opened with; an existing store keeps the
//! hash its files record. The first record written to an old store changes its
//! version, so that an old build refuses the chain. It would report the new
//! leaves as tampering.
//!
//! Torn-tail tolerance: [`ChainStore::load`] returns the longest valid prefix of
//! records. A partially-written trailing frame (crash mid-append) is dropped
//! rather than failing the load, mirroring WAL recovery.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::canonical::ChainHashAlgorithm;
use super::config::ChainFsyncMode;
use super::error::{ChainError, ChainResult};
use super::record::{ChainHead, ChainTxRecord};
use crate::core::durable_fs::fsync_parent_dir;

const LOG_MAGIC: &[u8; 8] = b"ALCHAIN1";
const HEAD_MAGIC: &[u8; 8] = b"ALCHEAD1";
/// SHA-256 chain with old leaves.
const FORMAT_VERSION_SHA256_V1: u32 = 1;
/// SHA-384 chain with old leaves.
const FORMAT_VERSION_SHA384_V1: u32 = 2;
/// SHA-256 chain.
const FORMAT_VERSION_SHA256: u32 = 3;
/// SHA-384 chain.
const FORMAT_VERSION_SHA384: u32 = 4;
/// Offset of the version in a header, after the magic.
const VERSION_OFFSET: usize = 8;
const HEADER_LEN: usize = 12; // magic(8) + version(4)

const fn format_version(hash: ChainHashAlgorithm) -> u32 {
    match hash {
        ChainHashAlgorithm::Sha256 => FORMAT_VERSION_SHA256,
        ChainHashAlgorithm::Sha384 => FORMAT_VERSION_SHA384,
    }
}

const fn hash_for_version(version: u32) -> Option<ChainHashAlgorithm> {
    match version {
        FORMAT_VERSION_SHA256_V1 | FORMAT_VERSION_SHA256 => Some(ChainHashAlgorithm::Sha256),
        FORMAT_VERSION_SHA384_V1 | FORMAT_VERSION_SHA384 => Some(ChainHashAlgorithm::Sha384),
        _ => None,
    }
}

/// Append-only store for the sealed portion of a provenance hash chain.
pub struct ChainStore {
    log_path: PathBuf,
    head_path: PathBuf,
    fsync: ChainFsyncMode,
    /// The chain's hash, from its files (or the caller, for a new store).
    hash: ChainHashAlgorithm,
    /// The log, guarded for cross-thread appends.
    append: Mutex<Log>,
}

/// The open log file.
struct Log {
    file: File,
    /// The format version in its header.
    version: u32,
}

impl ChainStore {
    /// Open (creating if necessary) the chain store under `dir`.
    ///
    /// Creates the directory and writes a fresh log header if the log does not
    /// yet exist. If the log exists, its header is validated.
    ///
    /// `new_hash` is the hash of a store created here. An existing store keeps
    /// its own: the log header's, or the head checkpoint's when the log is
    /// missing. [`hash`](Self::hash) reports which one the store uses.
    pub fn open(
        dir: impl AsRef<Path>,
        fsync: ChainFsyncMode,
        new_hash: ChainHashAlgorithm,
    ) -> ChainResult<Self> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)?;
        let log_path = dir.join("chain.log");
        let head_path = dir.join("head");

        let version = if log_path.exists() {
            // Validate the existing header eagerly.
            let mut f = File::open(&log_path)?;
            let mut header = [0u8; HEADER_LEN];
            f.read_exact(&mut header)
                .map_err(|_| ChainError::HeaderMismatch("chain log too short for header".into()))?;
            validate_header(&header)?;
            header_version(&header)
        } else {
            // A head checkpoint without a log names the chain's hash; keep it.
            let version = match std::fs::read(&head_path) {
                Ok(bytes) => format_version(head_header_hash(&bytes)?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => format_version(new_hash),
                Err(e) => return Err(e.into()),
            };
            let mut f = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&log_path)?;
            let mut header = Vec::with_capacity(HEADER_LEN);
            header.extend_from_slice(LOG_MAGIC);
            header.extend_from_slice(&version.to_be_bytes());
            f.write_all(&header)?;
            f.sync_all()?;
            // Later appends fsync only the file, so its directory entry must
            // be durable from the start.
            fsync_parent_dir(&log_path);
            version
        };
        let hash = hash_for_version(version).ok_or_else(|| unsupported_log_version(version))?;

        let file = OpenOptions::new().append(true).open(&log_path)?;
        Ok(ChainStore {
            log_path,
            head_path,
            fsync,
            hash,
            append: Mutex::new(Log { file, version }),
        })
    }

    /// The hash this chain uses.
    #[must_use]
    pub fn hash(&self) -> ChainHashAlgorithm {
        self.hash
    }

    /// Append one sealed transaction record, flushing per the configured mode.
    pub fn append(&self, record: &ChainTxRecord) -> ChainResult<()> {
        self.check_hash(record.digest.algorithm())?;
        let payload = record.encode();
        let len = u32::try_from(payload.len())
            .map_err(|_| ChainError::BadFraming("record too large to frame".into()))?;

        let mut framed = Vec::with_capacity(4 + payload.len());
        framed.extend_from_slice(&len.to_be_bytes());
        framed.extend_from_slice(&payload);

        let mut guard = self
            .append
            .lock()
            .map_err(|_| ChainError::Io("chain append lock poisoned".into()))?;
        self.upgrade_header(&mut guard)?;
        guard.file.write_all(&framed)?;
        match self.fsync {
            ChainFsyncMode::PerTransaction => guard.file.sync_all()?,
            ChainFsyncMode::Batched | ChainFsyncMode::Never => {}
        }
        Ok(())
    }

    /// Set the format version of an old log before the first new record goes
    /// into it. The hash does not change, so a crash leaves a valid header.
    fn upgrade_header(&self, log: &mut Log) -> ChainResult<()> {
        let version = format_version(self.hash);
        if log.version == version {
            return Ok(());
        }
        // The append handle writes only at the end.
        let mut file = OpenOptions::new().write(true).open(&self.log_path)?;
        file.seek(SeekFrom::Start(VERSION_OFFSET as u64))?;
        file.write_all(&version.to_be_bytes())?;
        file.sync_all()?;
        log.version = version;
        Ok(())
    }

    /// Atomically rewrite the entire log to `records` (header + framed records),
    /// replacing the append handle with one positioned at the new tail.
    ///
    /// Used by the sealer's rare out-of-order path (Issue #3351 finding 4): when
    /// a transaction arrives with a commit timestamp that sorts *before* an
    /// already-sealed record, the in-memory suffix is re-folded and the log is
    /// rewritten so the persisted order stays the canonical commit-timestamp
    /// order. The common in-order case still uses [`append`](Self::append).
    pub fn rewrite(&self, records: &[ChainTxRecord]) -> ChainResult<()> {
        let mut payload = Vec::new();
        payload.extend_from_slice(LOG_MAGIC);
        payload.extend_from_slice(&format_version(self.hash).to_be_bytes());
        for record in records {
            self.check_hash(record.digest.algorithm())?;
            let body = record.encode();
            let len = u32::try_from(body.len())
                .map_err(|_| ChainError::BadFraming("record too large to frame".into()))?;
            payload.extend_from_slice(&len.to_be_bytes());
            payload.extend_from_slice(&body);
        }

        let tmp_path = self.log_path.with_extension("log.tmp");
        {
            let mut f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&tmp_path)?;
            f.write_all(&payload)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp_path, &self.log_path)?;
        // Without this, a power loss can bring back the old log.
        fsync_parent_dir(&self.log_path);

        // Re-point the append handle at the rewritten log.
        let new_append = OpenOptions::new().append(true).open(&self.log_path)?;
        let mut guard = self
            .append
            .lock()
            .map_err(|_| ChainError::Io("chain append lock poisoned".into()))?;
        *guard = Log {
            file: new_append,
            version: format_version(self.hash),
        };
        if self.fsync == ChainFsyncMode::PerTransaction {
            guard.file.sync_all()?;
        }
        Ok(())
    }

    /// Force any buffered/os-cached writes to durable storage. Useful for
    /// [`ChainFsyncMode::Batched`] callers that batch appends and flush
    /// explicitly.
    pub fn flush(&self) -> ChainResult<()> {
        let guard = self
            .append
            .lock()
            .map_err(|_| ChainError::Io("chain append lock poisoned".into()))?;
        guard.file.sync_all()?;
        Ok(())
    }

    /// Load all valid records from the log, tolerating a torn trailing frame.
    pub fn load(&self) -> ChainResult<Vec<ChainTxRecord>> {
        let bytes = std::fs::read(&self.log_path)?;
        if bytes.len() < HEADER_LEN {
            return Err(ChainError::HeaderMismatch(
                "chain log too short for header".into(),
            ));
        }
        let hash = validate_header(&bytes[..HEADER_LEN])?;

        let mut records = Vec::new();
        let mut pos = HEADER_LEN;
        while pos < bytes.len() {
            // Need at least 4 bytes for the frame length.
            if pos + 4 > bytes.len() {
                // Torn length prefix at the tail — drop it.
                break;
            }
            let len =
                u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                    as usize;
            let body_start = pos + 4;
            let body_end = match body_start.checked_add(len) {
                Some(e) => e,
                None => break, // absurd length; stop
            };
            if body_end > bytes.len() {
                // Torn record body at the tail — drop it and keep the prefix.
                break;
            }
            // A corrupt (non-tail) record is a hard error, not a torn tail.
            let rec = ChainTxRecord::decode(&bytes[body_start..body_end], hash)?;
            records.push(rec);
            pos = body_end;
        }
        Ok(records)
    }

    /// Atomically write the head checkpoint (temp file + rename), fsyncing the
    /// temp file before the rename and the directory after it.
    pub fn write_head_checkpoint(&self, head: &ChainHead) -> ChainResult<()> {
        self.check_hash(head.hash_algorithm())?;
        self.check_hash(head.digest.algorithm())?;
        let version = self
            .append
            .lock()
            .map_err(|_| ChainError::Io("chain append lock poisoned".into()))?
            .version;
        let mut payload = Vec::new();
        payload.extend_from_slice(HEAD_MAGIC);
        payload.extend_from_slice(&version.to_be_bytes());
        payload.extend_from_slice(&head.encode());

        let tmp_path = self.head_path.with_extension("tmp");
        {
            let mut f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&tmp_path)?;
            f.write_all(&payload)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp_path, &self.head_path)?;
        // Without this, a power loss can bring back the old head, or none.
        fsync_parent_dir(&self.head_path);
        Ok(())
    }

    /// Read the head checkpoint, returning `None` if none has been written.
    pub fn read_head_checkpoint(&self) -> ChainResult<Option<ChainHead>> {
        let bytes = match std::fs::read(&self.head_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let hash = head_header_hash(&bytes)?;
        if hash != self.hash {
            return Err(ChainError::HeaderMismatch(format!(
                "the head checkpoint is a {hash} chain but the log is {}",
                self.hash
            )));
        }
        let head = ChainHead::decode(&bytes[HEADER_LEN..], hash)?;
        Ok(Some(head))
    }

    /// Refuse a digest of another hash than the chain's.
    fn check_hash(&self, hash: ChainHashAlgorithm) -> ChainResult<()> {
        if hash == self.hash {
            Ok(())
        } else {
            Err(ChainError::Corrupt(format!(
                "a {hash} digest can't be written to a {} chain",
                self.hash
            )))
        }
    }
}

/// Validate a head checkpoint's magic and version; return the hash it names.
fn head_header_hash(bytes: &[u8]) -> ChainResult<ChainHashAlgorithm> {
    if bytes.len() < HEADER_LEN {
        return Err(ChainError::Corrupt("head checkpoint too short".into()));
    }
    if &bytes[..8] != HEAD_MAGIC {
        return Err(ChainError::HeaderMismatch("bad head magic".into()));
    }
    let version = header_version(bytes);
    hash_for_version(version)
        .ok_or_else(|| ChainError::HeaderMismatch(format!("unsupported head version {version}")))
}

/// Validate a chain log header; return the hash it names.
fn validate_header(header: &[u8]) -> ChainResult<ChainHashAlgorithm> {
    if header.len() < HEADER_LEN {
        return Err(ChainError::HeaderMismatch("header too short".into()));
    }
    if &header[..8] != LOG_MAGIC {
        return Err(ChainError::HeaderMismatch("bad chain log magic".into()));
    }
    let version = header_version(header);
    hash_for_version(version).ok_or_else(|| unsupported_log_version(version))
}

/// The version in a header. The caller has checked its length.
fn header_version(header: &[u8]) -> u32 {
    let at = VERSION_OFFSET;
    u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
}

fn unsupported_log_version(version: u32) -> ChainError {
    ChainError::HeaderMismatch(format!("unsupported chain log version {version}"))
}

#[cfg(test)]
mod tests;
