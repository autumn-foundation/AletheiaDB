//! Key provider trait and implementations for sourcing the Master Encryption Key.
//!
//! Providers abstract over where the MEK lives -- a file on disk, an environment
//! variable, or (in the future) a remote KMS. All providers return a
//! `Zeroizing<[u8; 32]>` that is securely erased when dropped.

use std::path::{Path, PathBuf};

use rand::RngCore;
use zeroize::Zeroizing;

use crate::encryption::KeyProviderError;

/// The single logical key version a single-version provider exposes.
///
/// File/env/passphrase providers hold exactly one key; it answers to this
/// version (and the sentinel `0`). Multi-version backends (KMS/Vault envelope
/// models) use the same value for their current generation.
pub const CURRENT_KEY_VERSION: u32 = 1;

/// Sources the Master Encryption Key (MEK) for the database.
///
/// Implementations must be `Send + Sync` to allow concurrent access from
/// multiple storage components.
pub trait KeyProvider: Send + Sync {
    /// Retrieve the 32-byte master encryption key.
    fn get_mek(&self) -> Result<Zeroizing<[u8; 32]>, KeyProviderError>;

    /// Retrieve a specific key version (Issue #3587).
    ///
    /// The default implementation is for single-version providers (file, env,
    /// passphrase): they hold exactly one key, so the **current** version
    /// ([`CURRENT_KEY_VERSION`]) and the sentinel `0` resolve to that sole key
    /// via [`get_mek`](Self::get_mek); any **other** version is rejected with
    /// [`KeyProviderError::KeyNotFound`]. This mirrors the KMS/Vault envelope
    /// backends' contract (unknown version → `KeyNotFound`) instead of silently
    /// returning the current key for an arbitrary version. It never panics.
    fn get_key_version(&self, version: u32) -> Result<Zeroizing<[u8; 32]>, KeyProviderError> {
        if version == 0 || version == CURRENT_KEY_VERSION {
            self.get_mek()
        } else {
            Err(KeyProviderError::KeyNotFound)
        }
    }

    /// Human-readable provider name for logging/diagnostics.
    fn provider_name(&self) -> &str;

    /// Validate that the provider is functional and the key is accessible.
    fn health_check(&self) -> Result<(), KeyProviderError>;
}

/// Supported key file formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyFormat {
    /// 64-character hex-encoded key (ASCII).
    Hex,
    /// Raw 32-byte binary key.
    Binary,
}

/// Encode bytes as a lowercase hex string.
fn bytes_to_hex(bytes: &[u8]) -> String {
    crate::core::hex::encode(bytes)
}

/// Decode a hex string into bytes. Returns `None` if the string contains
/// non-hex characters or has odd length.
fn hex_to_bytes(hex: &str) -> Option<Vec<u8>> {
    crate::core::hex::decode(hex)
}

/// Reads the MEK from a file on disk.
///
/// Supports both hex-encoded (64 ASCII characters) and raw binary (32 bytes)
/// key formats. Whitespace and trailing newlines are trimmed before parsing.
pub struct FileKeyProvider {
    path: PathBuf,
}

impl FileKeyProvider {
    /// Create a new file-based key provider.
    ///
    /// # Why?
    /// Serves as the primary way for containerized deployments (using mounted secrets) to
    /// pass the master key to the database process.
    ///
    /// ## Examples
    /// ```
    /// use aletheiadb::encryption::key_provider::{FileKeyProvider, KeyProvider};
    ///
    /// let provider = FileKeyProvider::new("/etc/keys/master.key");
    /// assert_eq!(provider.provider_name(), "file");
    /// ```
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Generate a new random key file at the given path, overwriting any
    /// existing file.
    ///
    /// Creates parent directories if they don't exist. The key is written as
    /// 64 hex characters followed by a newline.
    ///
    /// # Security
    /// On Unix the file is created with mode `0600` (owner read/write only)
    /// *before* any key bytes are written, so the master key is **never**
    /// world- or group-readable at any instant -- there is no window between
    /// creation and a subsequent `chmod` during which the real key sits in a
    /// `0644` file. See [`generate_key_file_with_overwrite`] for the
    /// non-overwriting (atomic `O_EXCL`) variant.
    ///
    /// [`generate_key_file_with_overwrite`]: Self::generate_key_file_with_overwrite
    pub fn generate_key_file(path: &Path) -> Result<Zeroizing<[u8; 32]>, KeyProviderError> {
        Self::generate_key_file_with_overwrite(path, true)
    }

    /// Generate a new random key file, refusing to overwrite an existing file
    /// when `overwrite` is `false`.
    ///
    /// When `overwrite` is `false`, the file is created atomically with
    /// `O_EXCL` (`create_new`): if a file already exists at `path` the call
    /// fails (fail-closed) rather than clobbering it, closing the
    /// check-then-write TOCTOU. When `overwrite` is `true`, any existing file
    /// is first removed so the key file is always (re-)created fresh with the
    /// correct mode (a momentary absence exposes no key material).
    ///
    /// # Security
    /// On Unix the file is created with mode `0600` (owner read/write only)
    /// *before* any key bytes are written, so the master key is **never**
    /// world- or group-readable at any instant.
    pub fn generate_key_file_with_overwrite(
        path: &Path,
        overwrite: bool,
    ) -> Result<Zeroizing<[u8; 32]>, KeyProviderError> {
        use std::io::Write;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let mut key = Zeroizing::new([0u8; 32]);
        rand::rng().fill_bytes(key.as_mut());

        // Keep the hex representation in a zeroizing buffer so the key never
        // lingers in a plain heap `String`.
        let key_hex = Zeroizing::new(format!("{}\n", bytes_to_hex(key.as_ref())));

        if overwrite {
            // Opening an existing file with `truncate` does NOT reset its mode,
            // which could leave a stale (possibly world-readable) file's
            // permissions in place. Remove it first, then re-create fresh with
            // `0600`. A brief absence exposes no key material.
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }

        // Create with `O_EXCL` in both paths (the overwrite path just removed
        // any prior file). This makes creation atomic and guarantees the mode
        // is applied at creation time on Unix -- the key bytes are only ever
        // written into a `0600` file.
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(path)?;
        f.write_all(key_hex.as_bytes())?;
        f.flush()?;

        Ok(key)
    }

    /// Parse raw file content into a 32-byte key, auto-detecting format.
    ///
    /// - If the trimmed content is exactly 64 hex characters, decode as hex.
    /// - If the raw content is exactly 32 bytes, treat as binary.
    /// - Otherwise, return an error.
    fn parse_key(content: &[u8]) -> Result<Zeroizing<[u8; 32]>, KeyProviderError> {
        // Try hex first: trim whitespace from the UTF-8 representation
        if let Ok(text) = std::str::from_utf8(content) {
            let trimmed = text.trim();
            if trimmed.len() == 64 {
                let decoded = hex_to_bytes(trimmed).ok_or_else(|| {
                    KeyProviderError::InvalidKeyFormat("64 chars but not valid hex".to_string())
                })?;
                let mut key = Zeroizing::new([0u8; 32]);
                key.copy_from_slice(&decoded);
                return Ok(key);
            }
        }

        // Try raw binary: exactly 32 bytes
        if content.len() == 32 {
            let mut key = Zeroizing::new([0u8; 32]);
            key.copy_from_slice(content);
            return Ok(key);
        }

        Err(KeyProviderError::InvalidKeyFormat(format!(
            "expected 64 hex chars or 32 raw bytes, got {} bytes",
            content.len()
        )))
    }
}

impl KeyProvider for FileKeyProvider {
    fn get_mek(&self) -> Result<Zeroizing<[u8; 32]>, KeyProviderError> {
        let content = std::fs::read(&self.path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                KeyProviderError::KeyNotFound
            } else {
                KeyProviderError::Io(e)
            }
        })?;
        Self::parse_key(&content)
    }

    fn provider_name(&self) -> &'static str {
        "file"
    }

    fn health_check(&self) -> Result<(), KeyProviderError> {
        self.get_mek().map(|_| ())
    }
}

/// Reads the MEK from an environment variable.
///
/// The variable must contain a 64-character hex-encoded key.
pub struct EnvKeyProvider {
    var_name: String,
}

impl EnvKeyProvider {
    /// Create a new environment-variable key provider.
    ///
    /// # Why?
    /// Supports 12-factor application deployments where secrets are injected directly
    /// into the environment space, avoiding the need for ephemeral disk mounts.
    ///
    /// ## Examples
    /// ```
    /// use aletheiadb::encryption::key_provider::{EnvKeyProvider, KeyProvider};
    ///
    /// let provider = EnvKeyProvider::new("MY_MASTER_KEY");
    /// assert_eq!(provider.provider_name(), "env");
    /// ```
    pub fn new(var_name: impl Into<String>) -> Self {
        Self {
            var_name: var_name.into(),
        }
    }
}

impl KeyProvider for EnvKeyProvider {
    fn get_mek(&self) -> Result<Zeroizing<[u8; 32]>, KeyProviderError> {
        let value = std::env::var(&self.var_name).map_err(|_| KeyProviderError::KeyNotFound)?;
        FileKeyProvider::parse_key(value.as_bytes())
    }

    fn provider_name(&self) -> &'static str {
        "env"
    }

    fn health_check(&self) -> Result<(), KeyProviderError> {
        self.get_mek().map(|_| ())
    }
}

#[cfg(test)]
mod tests;
