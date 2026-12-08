//! Signed erasure attestation (Issue #3359, slice PR-1a).
//!
//! An [`ErasureAttestation`] is the auditor-facing proof that a subject was
//! erased. It carries **only** the subject id, affected entity count, and a
//! timestamp — **never any property content** — canonicalized deterministically,
//! hashed, and signed with the audit key
//! ([`crate::audit::AuditSigningKey`]). The signer's public key is embedded so a
//! third party can verify the signature independently.
//!
//! The scheme is the database profile's preferred one (ADR-0073 Phase 2):
//! `ed25519+ml-dsa-87` under `default`, `ml-dsa-87` under `cnsa2`. An
//! attestation recorded before Phase 2 is Ed25519 over the bare root and still
//! verifies. The durable record tells the schemes apart by signature length,
//! so the keyring format did not change.
//!
//! The root is SHA-256 for the Ed25519 and composite schemes, and SHA-384 for
//! `ml-dsa-87` alone (ADR-0073 Phase 3), so a `cnsa2` attestation uses only
//! CNSA 2.0 algorithms. The scheme names the digest, so the record needs no
//! digest field.

use bitcode::{Decode, Encode};

use crate::audit::{AuditPublicKey, AuditSigningKey};
use crate::crypto_profile::{DigestAlgorithm, SignatureScheme};

use super::error::CryptoShredError;

#[cfg(test)]
mod tests;

/// Domain-separation tag for the attestation canonical root.
const ATTESTATION_DOMAIN: &[u8] = b"aletheiadb-erasure-attestation-v1";

/// The digest of the attestation root for `scheme`: SHA-384 for `ml-dsa-87`
/// alone (the `cnsa2` scheme), SHA-256 otherwise.
#[must_use]
pub const fn root_digest(scheme: SignatureScheme) -> DigestAlgorithm {
    match scheme {
        SignatureScheme::MlDsa87 => DigestAlgorithm::Sha384,
        SignatureScheme::Ed25519 | SignatureScheme::Ed25519MlDsa87 => DigestAlgorithm::Sha256,
    }
}

/// Deterministically canonicalize the attestation fields and hash them into
/// the signing root, with [`root_digest`] of `scheme`.
///
/// The variable-length `subject_id` is length-prefixed (injective encoding) so
/// distinct field tuples never collide.
fn canonical_root(
    scheme: SignatureScheme,
    subject_id: &str,
    entity_count: u32,
    timestamp_micros: i64,
) -> Vec<u8> {
    let subj = subject_id.as_bytes();
    root_digest(scheme).digest(&[
        ATTESTATION_DOMAIN,
        &(subj.len() as u64).to_le_bytes(),
        subj,
        &entity_count.to_le_bytes(),
        &timestamp_micros.to_le_bytes(),
    ])
}

/// A signed proof that a subject's key was destroyed.
#[derive(Debug, Clone)]
pub struct ErasureAttestation {
    /// The erased subject's identifier.
    pub subject_id: String,
    /// Number of designation targets (entities) covered by the subject.
    pub entity_count: u32,
    /// Erasure timestamp, microseconds since epoch.
    pub timestamp_micros: i64,
    /// The signature scheme.
    pub scheme: SignatureScheme,
    /// The signature over the canonical root: the Ed25519 signature, then the
    /// ML-DSA-87 signature, for the parts the scheme has.
    pub signature: Vec<u8>,
    /// The signer's public key, with the parts the scheme uses (for
    /// independent verification).
    pub signer_public_key: AuditPublicKey,
}

impl ErasureAttestation {
    /// Build and sign a fresh attestation under `scheme`.
    ///
    /// # Errors
    /// [`CryptoShredError::Crypto`] if the key can't sign under `scheme`
    /// (Ed25519 alone is verify-only).
    pub(crate) fn sign(
        signing_key: &AuditSigningKey,
        scheme: SignatureScheme,
        subject_id: &str,
        entity_count: u32,
        timestamp_micros: i64,
    ) -> Result<Self, CryptoShredError> {
        let root = canonical_root(scheme, subject_id, entity_count, timestamp_micros);
        let attestation_error = |e: crate::audit::AuditError| {
            CryptoShredError::Crypto(format!("signing the erasure attestation: {e}"))
        };
        let signature = signing_key
            .sign_root(scheme, &root)
            .map_err(attestation_error)?;
        let signer_public_key = signing_key
            .public_key()
            .for_scheme(scheme)
            .map_err(attestation_error)?;
        Ok(Self {
            subject_id: subject_id.to_string(),
            entity_count,
            timestamp_micros,
            scheme,
            signature,
            signer_public_key,
        })
    }

    /// Verify the embedded signature against the embedded public key.
    ///
    /// Returns `true` iff the embedded key has exactly the scheme's parts and
    /// every part of the signature is valid for this attestation's canonical
    /// root. (An auditor additionally checks `signer_public_key` against a
    /// known-good key out of band, with [`AuditPublicKey::anchors`].)
    #[must_use]
    pub fn verify(&self) -> bool {
        let root = canonical_root(
            self.scheme,
            &self.subject_id,
            self.entity_count,
            self.timestamp_micros,
        );
        self.signer_public_key.scheme() == self.scheme
            && self
                .signer_public_key
                .verify_root(self.scheme, &root, &self.signature)
                .is_ok()
    }

    /// Convert to the durable (bitcode) record form.
    #[must_use]
    pub fn to_record(&self) -> AttestationRecord {
        AttestationRecord {
            subject_id: self.subject_id.clone(),
            entity_count: self.entity_count,
            timestamp_micros: self.timestamp_micros,
            signature: self.signature.clone(),
            signer_public_key_hex: self.signer_public_key.to_hex(),
        }
    }

    /// Reconstruct from a durable record.
    ///
    /// # Errors
    /// [`CryptoShredError::KeyringCorrupt`] if the stored signature or public key
    /// is malformed (a corrupt keyring file).
    pub fn from_record(record: &AttestationRecord) -> Result<Self, CryptoShredError> {
        let scheme =
            crate::audit::scheme_for_signature_len(record.signature.len()).ok_or_else(|| {
                CryptoShredError::KeyringCorrupt(format!(
                    "attestation signature has an unknown length ({} bytes)",
                    record.signature.len()
                ))
            })?;
        let signer_public_key =
            AuditPublicKey::from_hex(&record.signer_public_key_hex).map_err(|_| {
                CryptoShredError::KeyringCorrupt(
                    "attestation signer public key is malformed".to_string(),
                )
            })?;
        Ok(Self {
            subject_id: record.subject_id.clone(),
            entity_count: record.entity_count,
            timestamp_micros: record.timestamp_micros,
            scheme,
            signature: record.signature.clone(),
            signer_public_key,
        })
    }
}

/// Durable (bitcode) form of an [`ErasureAttestation`], stored in the keyring so
/// a re-erase returns the original attestation across restarts.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct AttestationRecord {
    /// The erased subject's identifier.
    pub subject_id: String,
    /// Number of designation targets covered.
    pub entity_count: u32,
    /// Erasure timestamp, microseconds since epoch.
    pub timestamp_micros: i64,
    /// The signature. Its length gives the scheme: 64 bytes is Ed25519 (before
    /// ADR-0073 Phase 2), 4627 is ML-DSA-87, 4691 is Ed25519 + ML-DSA-87.
    pub signature: Vec<u8>,
    /// Lowercase hex of the signer's public key (the parts the scheme uses).
    pub signer_public_key_hex: String,
}
