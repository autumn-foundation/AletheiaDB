//! Key derivation via HKDF-SHA256 or HKDF-SHA384.
//!
//! Derives per-component Data Encryption Keys (DEKs) from the Master Encryption
//! Key (MEK) using HKDF. Each storage component (WAL, indexes, cold storage,
//! checkpoints) gets a unique DEK to limit blast radius if any single key is
//! compromised.
//!
//! A database derives every key with one [`KeyDerivationAlgorithm`]. Every
//! database before ADR-0073 Phase 3 uses HKDF-SHA256. A database created
//! encrypted under the `cnsa2` crypto profile uses HKDF-SHA384 and records it
//! in `key_derivation.state` (see `crate::db::key_derivation_state`).

use hkdf::Hkdf;
use sha2::{Sha256, Sha384};
use zeroize::Zeroizing;

use crate::crypto_profile::{CryptoProfile, DigestAlgorithm};

use crate::encryption::KeyDerivationError;

/// HKDF info-string context for WAL encryption keys.
pub const WAL_DEK_CONTEXT: &str = "wal";

/// HKDF info-string context for index encryption keys.
pub const INDEX_DEK_CONTEXT: &str = "index";

/// HKDF info-string context for cold storage encryption keys.
pub const COLD_DEK_CONTEXT: &str = "cold";

/// HKDF info-string context for checkpoint encryption keys.
pub const CHECKPOINT_DEK_CONTEXT: &str = "checkpoint";

/// The KDF that derives a database's DEKs from its MEK (ADR-0073 Phase 3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum KeyDerivationAlgorithm {
    /// HKDF-SHA256. Every database before ADR-0073 Phase 3, and new databases
    /// under the `default` profile.
    #[default]
    HkdfSha256,
    /// HKDF-SHA384. New encrypted databases under the `cnsa2` profile.
    HkdfSha384,
}

impl KeyDerivationAlgorithm {
    /// The stable identifier: `hkdf-sha256` or `hkdf-sha384`.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::HkdfSha256 => "hkdf-sha256",
            Self::HkdfSha384 => "hkdf-sha384",
        }
    }

    /// Parse an identifier written by [`id`](Self::id).
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        [Self::HkdfSha256, Self::HkdfSha384]
            .into_iter()
            .find(|kdf| kdf.id() == id)
    }

    /// The digest HKDF runs on.
    #[must_use]
    pub const fn digest(self) -> DigestAlgorithm {
        match self {
            Self::HkdfSha256 => DigestAlgorithm::Sha256,
            Self::HkdfSha384 => DigestAlgorithm::Sha384,
        }
    }

    /// The KDF a new database takes under `profile`: HKDF over the profile's
    /// preferred digest. A profile that preferred SHA-512 would get
    /// HKDF-SHA384, the other CNSA 2.0 choice.
    #[must_use]
    pub const fn for_profile(profile: CryptoProfile) -> Self {
        match profile.preferred_digest() {
            DigestAlgorithm::Sha256 => Self::HkdfSha256,
            DigestAlgorithm::Sha384 | DigestAlgorithm::Sha512 => Self::HkdfSha384,
        }
    }
}

impl std::fmt::Display for KeyDerivationAlgorithm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id())
    }
}

/// Derives per-component DEKs from a master encryption key using HKDF.
///
/// The info string format is `aletheiadb-{component}-dek-v1` which binds each
/// derived key to a specific component and allows future key-schedule versioning.
/// The hash is the database's [`KeyDerivationAlgorithm`], so the same MEK
/// gives different DEKs under HKDF-SHA256 and HKDF-SHA384.
pub struct KeyDerivation {
    mek: Zeroizing<[u8; 32]>,
    algorithm: KeyDerivationAlgorithm,
}

impl KeyDerivation {
    /// Create a key derivation context from a master encryption key and the
    /// database's KDF.
    pub fn new(mek: Zeroizing<[u8; 32]>, algorithm: KeyDerivationAlgorithm) -> Self {
        Self { mek, algorithm }
    }

    /// The KDF this context derives with.
    #[must_use]
    pub fn algorithm(&self) -> KeyDerivationAlgorithm {
        self.algorithm
    }

    /// Derive a 32-byte DEK for the given component name.
    ///
    /// The component name is embedded in the HKDF info string as
    /// `aletheiadb-{component}-dek-v1`.
    pub fn derive_dek(&self, component: &str) -> Result<Zeroizing<[u8; 32]>, KeyDerivationError> {
        let info = format!("aletheiadb-{component}-dek-v1");
        let mut okm = Zeroizing::new([0u8; 32]);
        let expanded =
            match self.algorithm {
                KeyDerivationAlgorithm::HkdfSha256 => Hkdf::<Sha256>::new(None, self.mek.as_ref())
                    .expand(info.as_bytes(), okm.as_mut()),
                KeyDerivationAlgorithm::HkdfSha384 => Hkdf::<Sha384>::new(None, self.mek.as_ref())
                    .expand(info.as_bytes(), okm.as_mut()),
            };
        expanded.map_err(|e| KeyDerivationError::DerivationFailed(e.to_string()))?;
        Ok(okm)
    }

    /// Derive the DEK for WAL encryption.
    pub fn derive_wal_dek(&self) -> Result<Zeroizing<[u8; 32]>, KeyDerivationError> {
        self.derive_dek(WAL_DEK_CONTEXT)
    }

    /// Derive the DEK for index encryption.
    pub fn derive_index_dek(&self) -> Result<Zeroizing<[u8; 32]>, KeyDerivationError> {
        self.derive_dek(INDEX_DEK_CONTEXT)
    }

    /// Derive the DEK for cold storage encryption.
    pub fn derive_cold_dek(&self) -> Result<Zeroizing<[u8; 32]>, KeyDerivationError> {
        self.derive_dek(COLD_DEK_CONTEXT)
    }

    /// Derive the DEK for checkpoint encryption.
    pub fn derive_checkpoint_dek(&self) -> Result<Zeroizing<[u8; 32]>, KeyDerivationError> {
        self.derive_dek(CHECKPOINT_DEK_CONTEXT)
    }
}

#[cfg(test)]
mod tests;
