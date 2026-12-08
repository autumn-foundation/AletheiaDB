//! Cryptographic profile: the algorithms AletheiaDB may use (ADR-0073).
//!
//! A [`CryptoProfile`] names a policy, not an implementation. Code that picks a
//! TLS key-exchange group, a signature scheme, a digest, or an AEAD asks the
//! profile whether that algorithm is permitted.
//!
//! - [`CryptoProfile::Default`] permits everything AletheiaDB uses today, and
//!   prefers hybrid post-quantum algorithms where they exist. TLS clients
//!   offer `X25519MLKEM768` first, in the same order as autumn-web's
//!   `tls_provider::KX_GROUPS` (autumn ADR 0056).
//! - [`CryptoProfile::Cnsa2`] permits only the NSA CNSA 2.0 suite:
//!   ML-KEM-1024, ML-DSA-87, AES-256-GCM, SHA-384 and SHA-512.
//!
//! [`CryptoProfile::check_config`] reports every configured component that the
//! profile does not permit. [`AletheiaDB::with_unified_config`] refuses to
//! open when the report is not empty, so a `cnsa2` database never runs a
//! classical-only or SHA-256 component by accident.
//!
//! [`AletheiaDB::with_unified_config`]: crate::db::AletheiaDB::with_unified_config

use std::fmt;

use crate::config::AletheiaDBConfig;
use crate::encryption::config::KeyProviderConfig;
use crate::encryption::factory::Algorithm;

#[cfg(test)]
mod tests;
#[cfg(feature = "pq-tls")]
pub mod tls;

/// The cryptographic policy for a database (`crypto_profile` in TOML).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum CryptoProfile {
    /// Everything in use today, with hybrid post-quantum algorithms preferred.
    #[default]
    Default,
    /// NSA CNSA 2.0 only: ML-KEM-1024, ML-DSA-87, AES-256-GCM, SHA-384/512.
    Cnsa2,
}

/// A TLS 1.3 key-exchange group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyExchangeGroup {
    /// X25519 ECDH. Classical.
    X25519,
    /// NIST P-256 ECDH. Classical.
    Secp256r1,
    /// NIST P-384 ECDH. Classical.
    Secp384r1,
    /// X25519 + ML-KEM-768 hybrid (RFC 10024, codepoint 0x11EC).
    X25519MlKem768,
    /// P-256 + ML-KEM-768 hybrid (RFC 10024, codepoint 0x11EB).
    Secp256r1MlKem768,
    /// Pure ML-KEM-1024 (FIPS 203, NIST category 5). The CNSA 2.0 KEM.
    MlKem1024,
}

impl KeyExchangeGroup {
    /// Whether the group resists a quantum attacker: it has an ML-KEM part.
    #[must_use]
    pub const fn is_post_quantum(self) -> bool {
        matches!(
            self,
            Self::X25519MlKem768 | Self::Secp256r1MlKem768 | Self::MlKem1024
        )
    }
}

/// A digital-signature scheme for signed artifacts (audit exports, erasure
/// attestations).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignatureScheme {
    /// Ed25519 (RFC 8032). Classical; what AletheiaDB signs with today.
    Ed25519,
    /// ML-DSA-87 (FIPS 204, NIST category 5). The CNSA 2.0 signature.
    MlDsa87,
    /// Ed25519 and ML-DSA-87 over the same message. Both must verify.
    Ed25519MlDsa87,
}

impl SignatureScheme {
    /// Every scheme, in the order a verifier lists them.
    pub const ALL: [Self; 3] = [Self::Ed25519, Self::MlDsa87, Self::Ed25519MlDsa87];

    /// The identifier written into signed artifacts: `ed25519`, `ml-dsa-87`
    /// or `ed25519+ml-dsa-87`.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Ed25519 => "ed25519",
            Self::MlDsa87 => "ml-dsa-87",
            Self::Ed25519MlDsa87 => "ed25519+ml-dsa-87",
        }
    }

    /// The scheme with this [`id`](Self::id).
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|scheme| scheme.id() == id)
    }

    /// Whether the scheme has an Ed25519 part.
    #[must_use]
    pub const fn has_ed25519(self) -> bool {
        matches!(self, Self::Ed25519 | Self::Ed25519MlDsa87)
    }

    /// Whether the scheme has an ML-DSA-87 part, so a quantum attacker can't
    /// forge it.
    #[must_use]
    pub const fn has_ml_dsa(self) -> bool {
        matches!(self, Self::MlDsa87 | Self::Ed25519MlDsa87)
    }
}

impl fmt::Display for SignatureScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

impl crate::db::AletheiaDB {
    /// The crypto profile the database was opened with
    /// ([`AletheiaDBConfig::crypto_profile`]). Signed artifacts use its
    /// [preferred scheme](CryptoProfile::preferred_signature_scheme).
    #[must_use]
    pub fn crypto_profile(&self) -> CryptoProfile {
        self.crypto_profile
    }
}

/// A message digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DigestAlgorithm {
    /// SHA-256.
    Sha256,
    /// SHA-384.
    Sha384,
    /// SHA-512.
    Sha512,
}

impl DigestAlgorithm {
    /// The stable identifier: `sha256`, `sha384` or `sha512`.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Sha384 => "sha384",
            Self::Sha512 => "sha512",
        }
    }

    /// Parse an identifier written by [`id`](Self::id).
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        [Self::Sha256, Self::Sha384, Self::Sha512]
            .into_iter()
            .find(|digest| digest.id() == id)
    }

    /// The digest length in bytes: 32, 48 or 64.
    #[must_use]
    pub const fn output_len(self) -> usize {
        match self {
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }

    /// Hash the concatenation of `parts`.
    #[must_use]
    pub fn digest(self, parts: &[&[u8]]) -> Vec<u8> {
        fn run<D: sha2::Digest>(parts: &[&[u8]]) -> Vec<u8> {
            let mut hasher = D::new();
            for part in parts {
                hasher.update(part);
            }
            hasher.finalize().to_vec()
        }
        match self {
            Self::Sha256 => run::<sha2::Sha256>(parts),
            Self::Sha384 => run::<sha2::Sha384>(parts),
            Self::Sha512 => run::<sha2::Sha512>(parts),
        }
    }
}

impl fmt::Display for DigestAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// An authenticated cipher for data at rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AeadAlgorithm {
    /// AES-256-GCM.
    Aes256Gcm,
    /// ChaCha20-Poly1305.
    ChaCha20Poly1305,
}

/// The `Default` TLS key-exchange order. Same order as autumn-web's
/// `tls_provider::KX_GROUPS`, so the server and the database offer the same
/// groups.
const DEFAULT_KX_PREFERENCE: &[KeyExchangeGroup] = &[
    KeyExchangeGroup::X25519MlKem768,
    KeyExchangeGroup::MlKem1024,
    KeyExchangeGroup::Secp256r1MlKem768,
    KeyExchangeGroup::X25519,
    KeyExchangeGroup::Secp256r1,
    KeyExchangeGroup::Secp384r1,
];

/// The `Cnsa2` TLS key-exchange order.
const CNSA2_KX_PREFERENCE: &[KeyExchangeGroup] = &[KeyExchangeGroup::MlKem1024];

impl CryptoProfile {
    /// Whether the profile permits a TLS key-exchange group.
    #[must_use]
    pub const fn permits_key_exchange(self, group: KeyExchangeGroup) -> bool {
        match self {
            Self::Default => true,
            Self::Cnsa2 => matches!(group, KeyExchangeGroup::MlKem1024),
        }
    }

    /// Whether the profile permits a signature scheme.
    #[must_use]
    pub const fn permits_signature(self, scheme: SignatureScheme) -> bool {
        match self {
            Self::Default => true,
            Self::Cnsa2 => matches!(scheme, SignatureScheme::MlDsa87),
        }
    }

    /// Whether the profile permits a digest.
    #[must_use]
    pub const fn permits_digest(self, digest: DigestAlgorithm) -> bool {
        match self {
            Self::Default => true,
            Self::Cnsa2 => matches!(digest, DigestAlgorithm::Sha384 | DigestAlgorithm::Sha512),
        }
    }

    /// Whether the profile permits an AEAD for data at rest.
    #[must_use]
    pub const fn permits_aead(self, aead: AeadAlgorithm) -> bool {
        match self {
            Self::Default => true,
            Self::Cnsa2 => matches!(aead, AeadAlgorithm::Aes256Gcm),
        }
    }

    /// Whether the profile permits a network transport with no encryption,
    /// such as the replication feed today.
    #[must_use]
    pub const fn permits_unencrypted_transport(self) -> bool {
        matches!(self, Self::Default)
    }

    /// The TLS key-exchange groups to offer, most preferred first.
    ///
    /// Every group in the list is permitted by the profile, and the list holds
    /// at least one post-quantum group.
    #[must_use]
    pub const fn key_exchange_preference(self) -> &'static [KeyExchangeGroup] {
        match self {
            Self::Default => DEFAULT_KX_PREFERENCE,
            Self::Cnsa2 => CNSA2_KX_PREFERENCE,
        }
    }

    /// The groups a TLS endpoint should offer, given the groups its crypto
    /// provider `supported`.
    ///
    /// Returns [`key_exchange_preference`](Self::key_exchange_preference)
    /// filtered to `supported`, in preference order.
    ///
    /// # Errors
    ///
    /// [`CryptoProfileError::NoPostQuantumKeyExchange`] when no post-quantum
    /// group is left: the provider (for example rustls with `ring`) cannot
    /// protect the session against record-now-decrypt-later.
    pub fn select_key_exchange(
        self,
        supported: &[KeyExchangeGroup],
    ) -> Result<Vec<KeyExchangeGroup>, CryptoProfileError> {
        let selected: Vec<KeyExchangeGroup> = self
            .key_exchange_preference()
            .iter()
            .copied()
            .filter(|group| supported.contains(group))
            .collect();
        if selected.iter().any(|group| group.is_post_quantum()) {
            Ok(selected)
        } else {
            Err(CryptoProfileError::NoPostQuantumKeyExchange { profile: self })
        }
    }

    /// The digest for new hash chains, signing roots and derived keys.
    ///
    /// `Default` keeps SHA-256, so what it writes stays readable by earlier
    /// releases. `Cnsa2` is SHA-384. A chain, an audit export or an encrypted
    /// database records the digest it was made with, so a reader never
    /// depends on the profile to read it.
    #[must_use]
    pub const fn preferred_digest(self) -> DigestAlgorithm {
        match self {
            Self::Default => DigestAlgorithm::Sha256,
            Self::Cnsa2 => DigestAlgorithm::Sha384,
        }
    }

    /// The encryption algorithm this profile runs `algorithm` as.
    ///
    /// Under a profile that does not permit ChaCha20-Poly1305, `auto` means
    /// AES-256-GCM on every host, so CPU detection can't pick a cipher the
    /// profile forbids (ADR-0073 Phase 3). Open applies this before any key is
    /// used. Every other value is returned unchanged.
    #[must_use]
    pub fn resolve_encryption_algorithm(self, algorithm: Algorithm) -> Algorithm {
        if algorithm == Algorithm::Auto && !self.permits_aead(AeadAlgorithm::ChaCha20Poly1305) {
            Algorithm::Aes256Gcm
        } else {
            algorithm
        }
    }

    /// The signature scheme new signed artifacts should use.
    ///
    /// `Default` is the Ed25519 + ML-DSA-87 composite, so an artifact stays
    /// verifiable by today's Ed25519 verifiers and is not forgeable by a
    /// quantum attacker. `Cnsa2` is ML-DSA-87 alone.
    #[must_use]
    pub const fn preferred_signature_scheme(self) -> SignatureScheme {
        match self {
            Self::Default => SignatureScheme::Ed25519MlDsa87,
            Self::Cnsa2 => SignatureScheme::MlDsa87,
        }
    }

    /// Report every component of `config` that this profile does not permit.
    ///
    /// The report looks at the configured components only. A component that
    /// is off uses no cryptography and is never a violation.
    #[must_use]
    pub fn check_config(self, config: &AletheiaDBConfig) -> ComplianceReport {
        let mut violations = Vec::new();
        violations.extend(self.check_encryption(&config.encryption).violations);
        // The provenance chain is not checked here: a new chain hashes with
        // the profile's digest, and open refuses an existing chain whose hash
        // the profile does not permit (ADR-0073 Phase 3).
        let replication = &config.replication;
        if (replication.listen_addr.is_some() || replication.primary_addr.is_some())
            && !replication.tls.enabled
            && !self.permits_unencrypted_transport()
        {
            violations.push(Violation {
                component: Component::Replication,
                detail: "the replication feed has no TLS; set replication.tls".to_owned(),
            });
        }
        ComplianceReport {
            profile: self,
            violations,
        }
    }

    /// Report what an encryption-at-rest config uses that this profile does
    /// not permit. A disabled config is never a violation.
    ///
    /// [`AletheiaDB::enable_encryption`](crate::db::AletheiaDB::enable_encryption)
    /// runs this too, so a database can't turn on a non-compliant cipher
    /// after it opened.
    #[must_use]
    pub fn check_encryption(
        self,
        encryption: &crate::encryption::config::EncryptionConfig,
    ) -> ComplianceReport {
        let mut violations = Vec::new();
        if encryption.enabled {
            self.check_enabled_encryption(encryption, &mut violations);
        }
        ComplianceReport {
            profile: self,
            violations,
        }
    }

    /// Report what a key provider uses that this profile does not permit.
    /// Key rotation runs this on the new key source.
    #[must_use]
    pub fn check_key_provider(self, key_provider: &KeyProviderConfig) -> ComplianceReport {
        let mut violations = Vec::new();
        self.check_provider(key_provider, &mut violations);
        ComplianceReport {
            profile: self,
            violations,
        }
    }

    fn check_enabled_encryption(
        self,
        encryption: &crate::encryption::config::EncryptionConfig,
        violations: &mut Vec<Violation>,
    ) {
        match encryption.algorithm {
            Algorithm::Aes256Gcm => {}
            Algorithm::ChaCha20Poly1305 => {
                if !self.permits_aead(AeadAlgorithm::ChaCha20Poly1305) {
                    violations.push(Violation {
                        component: Component::EncryptionAtRest,
                        detail: "encryption.algorithm is chacha20_poly1305; set aes256_gcm"
                            .to_owned(),
                    });
                }
            }
            // `resolve_encryption_algorithm` runs `auto` as AES-256-GCM
            // under a profile that forbids ChaCha20-Poly1305.
            Algorithm::Auto => {}
        }
        // Open sets `key_derivation` from the database's record before this
        // check runs (ADR-0073 Phase 3).
        if !self.permits_digest(encryption.key_derivation.digest()) {
            violations.push(Violation {
                component: Component::EncryptionAtRest,
                detail: format!(
                    "this database derives its data keys with {}, because it was encrypted \
                     before HKDF-SHA384 or without index persistence; to move it, open it \
                     under the default profile, disable encryption, and enable it again \
                     under {self}",
                    encryption.key_derivation.id().to_uppercase()
                ),
            });
        }
        self.check_provider(&encryption.key_provider, violations);
    }

    fn check_provider(self, key_provider: &KeyProviderConfig, violations: &mut Vec<Violation>) {
        // (what the provider uses, whether this profile permits it)
        let provider = match key_provider {
            KeyProviderConfig::Env { .. } | KeyProviderConfig::File { .. } => None,
            KeyProviderConfig::PassphraseFile { .. } => Some((
                "the passphrase key file is wrapped with Argon2id or PBKDF2-SHA256",
                self.permits_digest(DigestAlgorithm::Sha256),
            )),
            KeyProviderConfig::Kms { .. } => Some((
                "the AWS KMS client offers X25519MLKEM768, not ML-KEM-1024 only",
                self.permits_key_exchange(KeyExchangeGroup::X25519MlKem768),
            )),
            KeyProviderConfig::Vault { .. } => Some((
                "the Vault client offers X25519MLKEM768 and classical groups, not ML-KEM-1024 only",
                self.permits_key_exchange(KeyExchangeGroup::X25519),
            )),
        };
        if let Some((detail, false)) = provider {
            violations.push(Violation {
                component: Component::KeyProvider,
                detail: detail.to_owned(),
            });
        }
    }
}

impl std::str::FromStr for CryptoProfile {
    type Err = String;

    /// Parse `default` or `cnsa2`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "default" => Ok(Self::Default),
            "cnsa2" => Ok(Self::Cnsa2),
            other => Err(format!(
                "unknown crypto profile '{other}' (expected default or cnsa2)"
            )),
        }
    }
}

impl fmt::Display for CryptoProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Default => "default",
            Self::Cnsa2 => "cnsa2",
        })
    }
}

/// A part of the database that uses cryptography.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Component {
    /// Encryption at rest (WAL, index persistence, cold tier).
    EncryptionAtRest,
    /// The master-key provider and its transport.
    KeyProvider,
    /// The provenance hash chain.
    ProvenanceChain,
    /// The replication feed.
    Replication,
}

impl fmt::Display for Component {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::EncryptionAtRest => "encryption",
            Self::KeyProvider => "encryption.key_provider",
            Self::ProvenanceChain => "chain",
            Self::Replication => "replication",
        })
    }
}

/// One component that a profile does not permit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// The component.
    pub component: Component,
    /// What it uses that the profile does not permit.
    pub detail: String,
}

/// The result of [`CryptoProfile::check_config`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComplianceReport {
    /// The profile checked against.
    pub profile: CryptoProfile,
    /// Every violation found, in a fixed order.
    pub violations: Vec<Violation>,
}

impl ComplianceReport {
    /// A report with one violation, for a check that runs on what is on disk
    /// rather than on the configuration.
    #[must_use]
    pub fn single(profile: CryptoProfile, component: Component, detail: String) -> Self {
        Self {
            profile,
            violations: vec![Violation { component, detail }],
        }
    }

    /// Whether the configuration has no violations.
    #[must_use]
    pub fn is_compliant(&self) -> bool {
        self.violations.is_empty()
    }

    /// `Ok` when compliant.
    ///
    /// # Errors
    ///
    /// [`CryptoProfileError::NonCompliant`] that lists every violation.
    pub fn into_result(self) -> Result<(), CryptoProfileError> {
        if self.is_compliant() {
            Ok(())
        } else {
            Err(CryptoProfileError::NonCompliant(self))
        }
    }
}

impl fmt::Display for ComplianceReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "crypto_profile = \"{}\" does not permit {} configured component(s):",
            self.profile,
            self.violations.len()
        )?;
        for violation in &self.violations {
            write!(f, " [{}] {};", violation.component, violation.detail)?;
        }
        Ok(())
    }
}

/// Errors from a [`CryptoProfile`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CryptoProfileError {
    /// The configuration uses components the profile does not permit.
    #[error("{0}")]
    NonCompliant(ComplianceReport),
    /// A TLS provider supports no post-quantum group that the profile permits.
    #[error(
        "crypto_profile = \"{profile}\": the TLS provider supports no permitted post-quantum key-exchange group"
    )]
    NoPostQuantumKeyExchange {
        /// The profile.
        profile: CryptoProfile,
    },
}

impl From<CryptoProfileError> for crate::core::error::Error {
    fn from(error: CryptoProfileError) -> Self {
        Self::FailedPrecondition(error.to_string())
    }
}
