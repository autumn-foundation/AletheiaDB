//! Central encryption manager that wires together config, key provider, key
//! derivation, and cipher creation at database startup.
//!
//! [`EncryptionManager`] is the single entry-point that the rest of the database
//! uses to obtain per-component ciphers.

use std::sync::Arc;

use crate::encryption::audit::{AuditEvent, EncryptionAuditLogger};
use crate::encryption::cipher::Cipher;
use crate::encryption::config::EncryptionConfig;
use crate::encryption::error::KeyProviderError;
use crate::encryption::factory::{Algorithm, create_cipher};
use crate::encryption::key_derivation::{
    CHECKPOINT_DEK_CONTEXT, COLD_DEK_CONTEXT, INDEX_DEK_CONTEXT, KeyDerivation, WAL_DEK_CONTEXT,
};
use crate::encryption::key_provider::KeyProvider;

/// The key version tracked by the manager for the currently-loaded MEK.
///
/// A `KeyRotationManager` exists (see `rotation.rs`) but is only a version
/// counter today; rotation-event audit wiring is deferred to #488, so the
/// manager always reports version 1 for the freshly-loaded key.
const CURRENT_KEY_VERSION: u32 = 1;

/// Reduce a [`KeyProviderError`] to a stable, key-safe category token.
///
/// # Why?
/// The audit log must **never** leak secrets. A raw error `Display` could embed
/// a key file path (or, in principle, other sensitive context), so the audit
/// path records only this opaque category -- never the full error string.
fn error_category(err: &KeyProviderError) -> &'static str {
    match err {
        KeyProviderError::KeyNotFound => "key_not_found",
        KeyProviderError::AccessDenied(_) => "access_denied",
        KeyProviderError::Unavailable(_) => "provider_unavailable",
        KeyProviderError::InvalidKeyFormat(_) => "invalid_key_format",
        KeyProviderError::RotationNotSupported => "rotation_not_supported",
        KeyProviderError::Io(_) => "io_error",
        KeyProviderError::Provider(_) => "provider_error",
    }
}

/// Central manager that owns per-component ciphers for encryption at rest.
///
/// Created once at database startup via [`from_config`](Self::from_config) and
/// then shared (via `Arc`) with every persistence subsystem that needs to
/// encrypt/decrypt data.
pub struct EncryptionManager {
    wal_cipher: Arc<dyn Cipher>,
    index_cipher: Arc<dyn Cipher>,
    cold_cipher: Arc<dyn Cipher>,
    checkpoint_cipher: Arc<dyn Cipher>,
    provider_name: String,
    /// Structured encryption audit logger (Issue #489). Emits `key.loaded` at
    /// construction; available to the rotation engine (#488) for
    /// `key.rotation.*` events via [`audit_logger`](Self::audit_logger).
    audit: EncryptionAuditLogger,
}

impl std::fmt::Debug for EncryptionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncryptionManager")
            .field("wal_cipher", &self.wal_cipher.algorithm_name())
            .field("index_cipher", &self.index_cipher.algorithm_name())
            .field("cold_cipher", &self.cold_cipher.algorithm_name())
            .field(
                "checkpoint_cipher",
                &self.checkpoint_cipher.algorithm_name(),
            )
            .field("provider_name", &self.provider_name)
            .finish()
    }
}

impl EncryptionManager {
    /// Build an [`EncryptionManager`] from an [`EncryptionConfig`].
    ///
    /// This:
    /// 1. Creates the appropriate [`KeyProvider`] based on config.
    /// 2. Loads the Master Encryption Key (MEK).
    /// 3. Derives four per-component DEKs via HKDF-SHA256.
    /// 4. Creates four independent ciphers (one per storage component).
    ///
    /// # Errors
    ///
    /// Returns [`KeyProviderError`] if the MEK cannot be loaded (missing file,
    /// missing env var, invalid format, etc.).
    pub fn from_config(config: &EncryptionConfig) -> Result<Self, KeyProviderError> {
        let audit = EncryptionAuditLogger::from_audit_config(&config.audit);
        Self::from_config_with_logger(config, audit)
    }

    /// Build an [`EncryptionManager`] from config with an explicitly-provided
    /// audit logger.
    ///
    /// [`from_config`](Self::from_config) delegates here after constructing a
    /// logger from `config.audit`. This variant lets callers (and tests) inject
    /// a preconfigured logger.
    ///
    /// # Errors
    ///
    /// Returns [`KeyProviderError`] if the MEK cannot be loaded. On failure a
    /// `key.access.denied` audit event (carrying only a key-safe error
    /// category) is emitted before returning.
    pub fn from_config_with_logger(
        config: &EncryptionConfig,
        audit: EncryptionAuditLogger,
    ) -> Result<Self, KeyProviderError> {
        Self::build(config, audit, |_| config.algorithm)
    }

    /// [`from_config`](Self::from_config) for an algorithm that depends on what
    /// the key can read. `choose` gets a function that makes the WAL cipher for
    /// an algorithm. The key provider is asked for the key once.
    pub(crate) fn from_config_choosing(
        config: &EncryptionConfig,
        choose: impl FnOnce(&dyn Fn(Algorithm) -> Arc<dyn Cipher>) -> Algorithm,
    ) -> Result<Self, KeyProviderError> {
        let audit = EncryptionAuditLogger::from_audit_config(&config.audit);
        Self::build(config, audit, choose)
    }

    fn build(
        config: &EncryptionConfig,
        audit: EncryptionAuditLogger,
        choose: impl FnOnce(&dyn Fn(Algorithm) -> Arc<dyn Cipher>) -> Algorithm,
    ) -> Result<Self, KeyProviderError> {
        // 1. Create the key provider via central dispatch (Issue #3587). A
        //    provider that fails to construct (e.g. a missing passphrase/token
        //    env var, or a feature-gated backend not compiled in) is audited
        //    with a key-safe category before returning.
        let provider: Box<dyn KeyProvider> = match config.key_provider.build_provider() {
            Ok(p) => p,
            Err(e) => {
                let (kind, _) = config.key_provider.describe();
                audit.log(&AuditEvent::KeyAccessDenied {
                    provider: kind.to_string(),
                    error: error_category(&e).to_string(),
                });
                return Err(e);
            }
        };

        let name = provider.provider_name().to_string();

        // 2. Load the MEK, auditing success (`key.loaded`) and failure
        //    (`key.access.denied` with a key-safe category, never a path or key
        //    material).
        let mek = match provider.get_mek() {
            Ok(mek) => {
                audit.log(&AuditEvent::KeyLoaded {
                    provider: name.clone(),
                    key_version: CURRENT_KEY_VERSION,
                });
                mek
            }
            Err(e) => {
                audit.log(&AuditEvent::KeyAccessDenied {
                    provider: name,
                    error: error_category(&e).to_string(),
                });
                return Err(e);
            }
        };

        // NOTE: rotation audit events (`key.rotation.started` /
        // `key.rotation.completed` / `key.rotation.failed`) are not emitted
        // here. A `KeyRotationManager` exists in `rotation.rs` but is only a
        // version counter today; rotation-event audit wiring is deferred to
        // #488 (via `EncryptionManager::audit_logger()`), so we deliberately do
        // not wire the counter-only rotation now.

        // 3. Derive per-component DEKs.
        let kd = KeyDerivation::new(mek, config.key_derivation);
        let wal_dek = kd
            .derive_dek(WAL_DEK_CONTEXT)
            .map_err(|e| KeyProviderError::Provider(Box::new(e)))?;
        let index_dek = kd
            .derive_dek(INDEX_DEK_CONTEXT)
            .map_err(|e| KeyProviderError::Provider(Box::new(e)))?;
        let cold_dek = kd
            .derive_dek(COLD_DEK_CONTEXT)
            .map_err(|e| KeyProviderError::Provider(Box::new(e)))?;
        let checkpoint_dek = kd
            .derive_dek(CHECKPOINT_DEK_CONTEXT)
            .map_err(|e| KeyProviderError::Provider(Box::new(e)))?;

        // 4. Create ciphers.
        let algorithm = choose(&|algorithm| Arc::from(create_cipher(algorithm, &wal_dek)));
        Ok(Self {
            wal_cipher: Arc::from(create_cipher(algorithm, &wal_dek)),
            index_cipher: Arc::from(create_cipher(algorithm, &index_dek)),
            cold_cipher: Arc::from(create_cipher(algorithm, &cold_dek)),
            checkpoint_cipher: Arc::from(create_cipher(algorithm, &checkpoint_dek)),
            provider_name: name,
            audit,
        })
    }

    /// The encryption audit logger owned by this manager.
    ///
    /// # Why?
    /// The key-rotation engine (#488) will use this to emit `key.rotation.*`
    /// audit events, keeping all encryption audit emission on one logger with a
    /// single configured destination and instance id.
    #[must_use]
    pub fn audit_logger(&self) -> &EncryptionAuditLogger {
        &self.audit
    }

    /// Cipher for WAL encryption/decryption.
    ///
    /// # Why?
    /// Each component gets its own derived key (DEK) to limit the blast radius if a single
    /// component's key is compromised. The WAL cipher is specifically for the write-ahead log.
    ///
    /// ## Examples
    /// ```
    /// use aletheiadb::encryption::manager::EncryptionManager;
    /// use aletheiadb::encryption::config::EncryptionConfig;
    /// use aletheiadb::encryption::key_provider::FileKeyProvider;
    /// use aletheiadb::encryption::cipher::Cipher;
    ///
    /// let dir = tempfile::tempdir().unwrap();
    /// let key_path = dir.path().join("test.key");
    /// FileKeyProvider::generate_key_file(&key_path).unwrap();
    ///
    /// let config = EncryptionConfig::file_based(&key_path);
    /// let manager = EncryptionManager::from_config(&config).unwrap();
    ///
    /// let encrypted = manager.wal_cipher().encrypt(b"data", b"aad").unwrap();
    /// ```
    #[must_use]
    pub fn wal_cipher(&self) -> &Arc<dyn Cipher> {
        &self.wal_cipher
    }

    /// Cipher for index persistence encryption/decryption.
    ///
    /// # Why?
    /// The index cipher uses a separate derived key from the WAL and cold storage to ensure
    /// cryptographic isolation between the vector search indexes and core database data.
    ///
    /// ## Examples
    /// ```
    /// use aletheiadb::encryption::manager::EncryptionManager;
    /// use aletheiadb::encryption::config::EncryptionConfig;
    /// use aletheiadb::encryption::key_provider::FileKeyProvider;
    /// use aletheiadb::encryption::cipher::Cipher;
    ///
    /// let dir = tempfile::tempdir().unwrap();
    /// let key_path = dir.path().join("test.key");
    /// FileKeyProvider::generate_key_file(&key_path).unwrap();
    ///
    /// let config = EncryptionConfig::file_based(&key_path);
    /// let manager = EncryptionManager::from_config(&config).unwrap();
    ///
    /// let encrypted = manager.index_cipher().encrypt(b"data", b"aad").unwrap();
    /// ```
    #[must_use]
    pub fn index_cipher(&self) -> &Arc<dyn Cipher> {
        &self.index_cipher
    }

    /// Cipher for cold storage encryption/decryption.
    ///
    /// # Why?
    /// Cold storage files might be archived to untrusted cloud storage (like S3). Using a
    /// dedicated key ensures that even if an attacker obtains an archive, they cannot decrypt
    /// it without this specific DEK.
    ///
    /// ## Examples
    /// ```
    /// use aletheiadb::encryption::manager::EncryptionManager;
    /// use aletheiadb::encryption::config::EncryptionConfig;
    /// use aletheiadb::encryption::key_provider::FileKeyProvider;
    /// use aletheiadb::encryption::cipher::Cipher;
    ///
    /// let dir = tempfile::tempdir().unwrap();
    /// let key_path = dir.path().join("test.key");
    /// FileKeyProvider::generate_key_file(&key_path).unwrap();
    ///
    /// let config = EncryptionConfig::file_based(&key_path);
    /// let manager = EncryptionManager::from_config(&config).unwrap();
    ///
    /// let encrypted = manager.cold_cipher().encrypt(b"data", b"aad").unwrap();
    /// ```
    #[must_use]
    pub fn cold_cipher(&self) -> &Arc<dyn Cipher> {
        &self.cold_cipher
    }

    /// Cipher for checkpoint encryption/decryption.
    ///
    /// # Why?
    /// Checkpoint files contain complete database snapshots. Isolating their encryption
    /// from active WAL segments prevents attackers from exploiting potential nonce-reuse
    /// vulnerabilities across different snapshot versions.
    ///
    /// ## Examples
    /// ```
    /// use aletheiadb::encryption::manager::EncryptionManager;
    /// use aletheiadb::encryption::config::EncryptionConfig;
    /// use aletheiadb::encryption::key_provider::FileKeyProvider;
    /// use aletheiadb::encryption::cipher::Cipher;
    ///
    /// let dir = tempfile::tempdir().unwrap();
    /// let key_path = dir.path().join("test.key");
    /// FileKeyProvider::generate_key_file(&key_path).unwrap();
    ///
    /// let config = EncryptionConfig::file_based(&key_path);
    /// let manager = EncryptionManager::from_config(&config).unwrap();
    ///
    /// let encrypted = manager.checkpoint_cipher().encrypt(b"data", b"aad").unwrap();
    /// ```
    #[must_use]
    pub fn checkpoint_cipher(&self) -> &Arc<dyn Cipher> {
        &self.checkpoint_cipher
    }

    /// Human-readable name of the key provider backend (e.g., `"file"`, `"env"`).
    ///
    /// # Why?
    /// This is used exclusively for diagnostic logging and telemetry, allowing operators
    /// to see where the master key was sourced without exposing the key itself.
    ///
    /// ## Examples
    /// ```
    /// use aletheiadb::encryption::manager::EncryptionManager;
    /// use aletheiadb::encryption::config::EncryptionConfig;
    /// use aletheiadb::encryption::key_provider::FileKeyProvider;
    ///
    /// let dir = tempfile::tempdir().unwrap();
    /// let key_path = dir.path().join("test.key");
    /// FileKeyProvider::generate_key_file(&key_path).unwrap();
    ///
    /// let config = EncryptionConfig::file_based(&key_path);
    /// let manager = EncryptionManager::from_config(&config).unwrap();
    ///
    /// assert_eq!(manager.provider_name(), "file");
    /// ```
    #[must_use]
    pub fn provider_name(&self) -> &str {
        &self.provider_name
    }
}

#[cfg(test)]
mod tests;
