//! Index manifest persistence.
//!
//! The [`IndexManifest`] acts as the "root of trust" for a database checkpoint. It catalogs
//! all other persisted components (vector indexes, string interner, etc.) and tracks metadata
//! like the Last Sequence Number (LSN) and creation timestamps.
//!
//! # Format
//!
//! The manifest is serialized using Bitcode and protected by a CRC32 checksum.
//!
//! ```text
//! [ Bitcode Encoded Manifest ] [ CRC32 (4 bytes) ]
//! ```
//!
//! # Atomic Persistence
//!
//! The manifest is saved using a "write-temp-then-rename" strategy. This ensures that the
//! `manifest.idx` file is updated atomically. If a crash occurs during writing, the original
//! manifest remains untouched, preventing database corruption.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::error::{IndexPersistenceError, Result};
use super::formats::IndexManifest;
use super::{MANIFEST_MAGIC, MANIFEST_VERSION};
use crate::encryption::cipher::Cipher;

impl IndexManifest {
    /// Create a new empty manifest.
    ///
    /// # Examples
    ///
    /// ```
    /// use aletheiadb::storage::index_persistence::formats::IndexManifest;
    ///
    /// let lsn = 12345;
    /// let manifest = IndexManifest::new(lsn);
    ///
    /// assert_eq!(manifest.lsn, lsn);
    /// assert!(manifest.vector_indexes.is_empty());
    /// ```
    pub fn new(lsn: u64) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_else(|_| Duration::from_secs(0))
            .as_secs() as i64;

        Self {
            magic: MANIFEST_MAGIC,
            version: MANIFEST_VERSION,
            created_at: now,
            last_modified: now,
            lsn,
            vector_indexes: Vec::new(),
            graph_index: None,
            temporal_index: None,
            temporal_adjacency_index: None,
            string_interner: None,
        }
    }

    /// Update the last_modified timestamp.
    pub fn touch(&mut self) {
        self.last_modified = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_else(|_| Duration::from_secs(0))
            .as_secs() as i64;
    }

    /// Update the LSN.
    pub fn set_lsn(&mut self, lsn: u64) {
        self.lsn = lsn;
        self.touch();
    }
}

/// Save manifest to disk with CRC32 checksum using atomic write.
///
/// Format: `[bitcode_data][crc32_checksum_4_bytes]`
///
/// Uses write-temp-then-rename to prevent corruption on crash.
///
/// # Examples
///
/// ```
/// use aletheiadb::storage::index_persistence::manifest::save_manifest;
/// use aletheiadb::storage::index_persistence::formats::IndexManifest;
/// use tempfile::tempdir;
///
/// let dir = tempdir().unwrap();
/// let path = dir.path().join("manifest.idx");
/// let manifest = IndexManifest::new(100);
///
/// save_manifest(&manifest, &path).unwrap();
/// assert!(path.exists());
/// ```
///
/// # Errors
///
/// Returns an error if:
/// - The file cannot be written (e.g., permission denied, disk full).
/// - The atomic rename operation fails.
pub fn save_manifest(manifest: &IndexManifest, path: &Path) -> Result<()> {
    save_manifest_with_cipher(manifest, path, None)
}

/// Save the manifest, optionally encrypting it at rest (Issue #481).
///
/// With `cipher == None` this is byte-for-byte identical to [`save_manifest`].
pub fn save_manifest_with_cipher(
    manifest: &IndexManifest,
    path: &Path,
    cipher: Option<&Arc<dyn Cipher>>,
) -> Result<()> {
    super::common::save_encoded_maybe_encrypted(manifest, path, cipher)
}

/// Save the manifest, encrypting with the current generation of an
/// [`IndexKeyring`](super::common::IndexKeyring) (Issue #488 key rotation).
pub(crate) fn save_manifest_with_keyring(
    manifest: &IndexManifest,
    path: &Path,
    keyring: Option<&super::common::IndexKeyring>,
) -> Result<()> {
    super::common::save_encoded_maybe_encrypted_with_keyring(manifest, path, keyring)
}

/// Load manifest from disk and validate CRC32 checksum.
///
/// # Examples
///
/// ```
/// use aletheiadb::storage::index_persistence::manifest::{save_manifest, load_manifest};
/// use aletheiadb::storage::index_persistence::formats::IndexManifest;
/// use tempfile::tempdir;
///
/// let dir = tempdir().unwrap();
/// let path = dir.path().join("manifest.idx");
/// let original = IndexManifest::new(100);
///
/// save_manifest(&original, &path).unwrap();
///
/// let loaded = load_manifest(&path).unwrap();
/// assert_eq!(loaded.lsn, 100);
/// ```
///
/// # Errors
///
/// Returns an error if:
/// - The file does not exist or cannot be read.
/// - The file size exceeds `MAX_MANIFEST_FILE_SIZE`.
/// - The CRC32 checksum verification fails (indicating corruption).
/// - The file has invalid magic bytes or an unsupported version.
pub fn load_manifest(path: &Path) -> Result<IndexManifest> {
    load_manifest_with_cipher(path, None)
}

/// Load the manifest, transparently decrypting it if it was written encrypted
/// (Issue #481). A legacy plaintext manifest is loaded even when a cipher is
/// supplied (header sniffing). With `cipher == None` and a plaintext file this
/// is identical to [`load_manifest`].
///
/// # Errors
///
/// Returns an error if:
/// - The file does not exist or cannot be read.
/// - The file size exceeds `MAX_MANIFEST_FILE_SIZE`.
/// - The file is encrypted but no cipher is supplied, or decryption fails.
/// - The CRC32 checksum verification fails (indicating corruption).
/// - The file has invalid magic bytes or an unsupported version.
pub fn load_manifest_with_cipher(
    path: &Path,
    cipher: Option<&Arc<dyn Cipher>>,
) -> Result<IndexManifest> {
    // Reads the file (decrypting if it carries the encrypted-index header),
    // verifies + strips the trailing CRC32, and returns the bitcode payload.
    let data = super::common::read_and_verify_crc_maybe_encrypted(
        path,
        super::MAX_MANIFEST_FILE_SIZE,
        "Manifest",
        cipher,
    )?;
    decode_and_validate_manifest(data, path)
}

/// Load the manifest, decrypting via an [`IndexKeyring`](super::common::IndexKeyring)
/// that dispatches on the header `key_version` (Issue #488 key rotation).
pub(crate) fn load_manifest_with_keyring(
    path: &Path,
    keyring: Option<&super::common::IndexKeyring>,
) -> Result<IndexManifest> {
    let data = super::common::read_and_verify_crc_maybe_encrypted_with_keyring(
        path,
        super::MAX_MANIFEST_FILE_SIZE,
        "Manifest",
        keyring,
    )?;
    decode_and_validate_manifest(data, path)
}

/// Decode + validate the bitcode manifest payload (magic + version check).
fn decode_and_validate_manifest(data: Vec<u8>, path: &Path) -> Result<IndexManifest> {
    // Decode and validate
    let manifest: IndexManifest = bitcode::decode(&data)?;

    // Validate magic bytes
    if manifest.magic != MANIFEST_MAGIC {
        return Err(IndexPersistenceError::InvalidMagic {
            path: path.to_path_buf(),
            expected: MANIFEST_MAGIC,
            got: manifest.magic,
        });
    }

    // Validate version
    if manifest.version > MANIFEST_VERSION {
        return Err(IndexPersistenceError::UnsupportedVersion {
            found: manifest.version,
            supported: MANIFEST_VERSION,
        });
    }

    Ok(manifest)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sentry_tests;
