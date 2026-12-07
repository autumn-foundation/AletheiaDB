//! Signing and verifying keys for audit exports (Issue #3358) and erasure
//! attestations, with post-quantum ML-DSA-87 (ADR-0073 Phase 2).
//!
//! An [`AuditSigningKey`] is one 32-byte seed. The seed is the Ed25519 key, as
//! before, and the ML-DSA-87 key comes from `SHA-512(domain || seed)`, so a key
//! file written before Phase 2 gains an ML-DSA-87 key without a new format.
//!
//! What a key signs depends on the [`SignatureScheme`]:
//!
//! - [`SignatureScheme::Ed25519MlDsa87`] (the `default` profile): both keys
//!   sign the same message, and both signatures must verify.
//! - [`SignatureScheme::MlDsa87`] (the `cnsa2` profile): ML-DSA-87 alone.
//! - [`SignatureScheme::Ed25519`]: verify only. Artifacts written before
//!   Phase 2 carry an Ed25519 signature over the bare 32-byte root.
//!
//! The ML-DSA-87 and composite schemes sign
//! `"aletheiadb-signature-v1" || 0x00 || scheme id || 0x00 || root`, so a
//! signature for one scheme never verifies as another. In particular, an
//! attacker who strips the ML-DSA-87 part of a composite signature is left
//! with an Ed25519 signature over the wrong message.
//!
//! Design (mirrors the #3350/#3421 key-handling conventions):
//! - The private seed is held in a [`Zeroizing`] buffer and never logged; the
//!   [`Debug`] impl prints no key material.
//! - Key files are written atomically and chmodded `0600` on unix.
//! - Verification is asymmetric: a third party checks an artifact with ONLY the
//!   public key, so the operator cannot be a trusted party in the proof.

use crate::audit::error::{AuditError, AuditResult};
use crate::core::hex;
use crate::crypto_profile::SignatureScheme;
use aws_lc_rs::signature::{
    KeyPair as _, ML_DSA_87, ML_DSA_87_SIGNING, PqdsaKeyPair, UnparsedPublicKey,
};
use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use rand::rngs::OsRng;
use rand::{RngCore, TryRngCore};
use sha2::{Digest, Sha512};
use std::path::Path;
use zeroize::Zeroizing;

#[cfg(test)]
mod tests;

/// Environment variable convention for supplying a signing key seed (hex).
pub const SIGNING_KEY_ENV: &str = "ALETHEIADB_AUDIT_SIGNING_KEY";

/// Ed25519 public key length in bytes.
pub const ED25519_PUBLIC_KEY_LEN: usize = 32;
/// Ed25519 signature length in bytes.
pub const ED25519_SIGNATURE_LEN: usize = 64;
/// ML-DSA-87 public key length in bytes (FIPS 204).
pub const ML_DSA_87_PUBLIC_KEY_LEN: usize = 2592;
/// ML-DSA-87 signature length in bytes (FIPS 204).
pub const ML_DSA_87_SIGNATURE_LEN: usize = 4627;

/// Domain tag for deriving the ML-DSA-87 seed from the audit seed.
const ML_DSA_SEED_DOMAIN: &[u8] = b"aletheiadb-audit-ml-dsa-87-seed-v1";
/// Domain tag that starts every ML-DSA-87 and composite signed message.
const SIGNED_MESSAGE_DOMAIN: &[u8] = b"aletheiadb-signature-v1";

/// The message a scheme signs for `root`.
///
/// Ed25519 alone signs the bare root (the format before Phase 2). The other
/// schemes sign the root behind a domain tag and the scheme id.
#[must_use]
pub fn signed_message(scheme: SignatureScheme, root: &[u8; 32]) -> Vec<u8> {
    if scheme == SignatureScheme::Ed25519 {
        return root.to_vec();
    }
    let id = scheme.id().as_bytes();
    let mut message = Vec::with_capacity(SIGNED_MESSAGE_DOMAIN.len() + id.len() + 2 + 32);
    message.extend_from_slice(SIGNED_MESSAGE_DOMAIN);
    message.push(0);
    message.extend_from_slice(id);
    message.push(0);
    message.extend_from_slice(root);
    message
}

/// The length of a signature in `scheme`.
#[must_use]
pub const fn signature_len(scheme: SignatureScheme) -> usize {
    match scheme {
        SignatureScheme::Ed25519 => ED25519_SIGNATURE_LEN,
        SignatureScheme::MlDsa87 => ML_DSA_87_SIGNATURE_LEN,
        SignatureScheme::Ed25519MlDsa87 => ED25519_SIGNATURE_LEN + ML_DSA_87_SIGNATURE_LEN,
    }
}

/// The scheme whose signatures are `len` bytes long, if any.
#[must_use]
pub fn scheme_for_signature_len(len: usize) -> Option<SignatureScheme> {
    SignatureScheme::ALL
        .into_iter()
        .find(|scheme| signature_len(*scheme) == len)
}

/// A signing key for audit exports and erasure attestations: a 32-byte seed
/// that holds an Ed25519 key and an ML-DSA-87 key.
///
/// The seed is the operator's secret. It is never logged and is zeroized on drop
/// (via [`Zeroizing`]). Keep the corresponding [public key](AuditPublicKey) for
/// distribution to auditors.
pub struct AuditSigningKey {
    ed25519: SigningKey,
    /// `None` only if aws-lc-rs rejects a derived seed, which FIPS 204 key
    /// generation never does. Signing with ML-DSA-87 then fails with
    /// [`AuditError::InvalidKey`] rather than panicking.
    ml_dsa: Option<PqdsaKeyPair>,
}

impl std::fmt::Debug for AuditSigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Public-key fingerprint only — NEVER the secret seed.
        f.debug_struct("AuditSigningKey")
            .field("ed25519_public_key", &self.public_key().ed25519_hex())
            .field("ml_dsa_87", &self.ml_dsa.is_some())
            .finish()
    }
}

impl AuditSigningKey {
    /// Generate a fresh random signing key from the OS CSPRNG.
    #[must_use]
    pub fn generate() -> Self {
        let mut seed = Zeroizing::new([0u8; 32]);
        OsRng.unwrap_err().fill_bytes(seed.as_mut());
        Self::from_seed(&seed)
    }

    /// Construct a signing key from a raw 32-byte seed.
    #[must_use]
    pub fn from_seed_bytes(seed: [u8; 32]) -> Self {
        let seed = Zeroizing::new(seed);
        Self::from_seed(&seed)
    }

    fn from_seed(seed: &Zeroizing<[u8; 32]>) -> Self {
        let mut digest = Sha512::new();
        digest.update(ML_DSA_SEED_DOMAIN);
        digest.update(seed.as_ref());
        let mut derived = Zeroizing::new([0u8; 64]);
        derived.copy_from_slice(&digest.finalize());
        let ml_dsa = PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &derived[..32]).ok();
        Self {
            ed25519: SigningKey::from_bytes(seed),
            ml_dsa,
        }
    }

    /// Construct a signing key from a 64-char lowercase-hex seed.
    ///
    /// # Errors
    /// Returns [`AuditError::InvalidKey`] if the string is not 32 bytes of hex.
    pub fn from_seed_hex(s: &str) -> AuditResult<Self> {
        let bytes = Zeroizing::new(
            hex::decode(s.trim())
                .ok_or_else(|| AuditError::InvalidKey("seed is not valid hex".to_string()))?,
        );
        if bytes.len() != 32 {
            return Err(AuditError::InvalidKey(format!(
                "seed must be 32 bytes, got {}",
                bytes.len()
            )));
        }
        let mut seed = Zeroizing::new([0u8; 32]);
        seed.copy_from_slice(&bytes);
        Ok(Self::from_seed(&seed))
    }

    /// Load a signing key from a file containing a hex seed (whitespace trimmed).
    ///
    /// # Errors
    /// Returns [`AuditError::Io`] on read failure, or [`AuditError::InvalidKey`]
    /// if the contents are not a valid 32-byte hex seed.
    pub fn from_file(path: impl AsRef<Path>) -> AuditResult<Self> {
        let contents = Zeroizing::new(
            std::fs::read_to_string(path.as_ref())
                .map_err(|e| AuditError::Io(format!("reading signing key: {e}")))?,
        );
        Self::from_seed_hex(contents.as_str())
    }

    /// Load a signing key from an environment variable (hex seed).
    ///
    /// # Errors
    /// Returns [`AuditError::InvalidKey`] if the variable is unset or malformed.
    pub fn from_env(var: &str) -> AuditResult<Self> {
        let value = Zeroizing::new(std::env::var(var).map_err(|_| {
            AuditError::InvalidKey(format!("environment variable {var} is not set"))
        })?);
        Self::from_seed_hex(value.as_str())
    }

    /// Write the hex seed to a file with `0600` permissions on unix.
    ///
    /// The file is created with restrictive permissions from the start so the
    /// secret is never briefly world-readable.
    ///
    /// # Security (Issue #3351)
    /// The file is created with `create_new(true)` (`O_CREAT | O_EXCL`), so the
    /// call **fails if the path already exists** — an attacker cannot pre-plant a
    /// symlink or a sensitive file for us to follow and truncate. On unix we also
    /// add `O_NOFOLLOW` as defense-in-depth so the final path component is never a
    /// followed symlink. The previous `create(true).truncate(true)` behavior
    /// silently followed symlinks and truncated whatever it found.
    ///
    /// # Errors
    /// Returns [`AuditError::Io`] on write failure, including when the target path
    /// already exists (write over refused) or is a symlink.
    pub fn write_to_file(&self, path: impl AsRef<Path>) -> AuditResult<()> {
        let path = path.as_ref();
        let seed = Zeroizing::new(self.ed25519.to_bytes());
        let hex_seed = Zeroizing::new(hex::encode(seed.as_ref()));

        use std::io::Write as _;
        let mut options = std::fs::OpenOptions::new();
        // create_new => O_CREAT | O_EXCL: refuse to open a pre-existing path
        // (regular file OR symlink), so we never follow/truncate attacker-planted
        // content. No truncate flag: we only ever create fresh.
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
            // Belt-and-suspenders: also refuse to follow a symlink at the final
            // component. libc supplies the correct per-platform O_NOFOLLOW value.
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options.open(path).map_err(|e| {
            AuditError::Io(format!(
                "creating signing key file (refused: path must not already exist and must not be a symlink): {e}"
            ))
        })?;
        file.write_all(hex_seed.as_bytes())
            .map_err(|e| AuditError::Io(format!("writing signing key file: {e}")))?;
        file.write_all(b"\n")
            .map_err(|e| AuditError::Io(format!("writing signing key file: {e}")))?;
        Ok(())
    }

    /// The full public key: the Ed25519 part and the ML-DSA-87 part.
    ///
    /// An artifact embeds only the parts its scheme uses
    /// ([`AuditPublicKey::for_scheme`]).
    #[must_use]
    pub fn public_key(&self) -> AuditPublicKey {
        AuditPublicKey {
            ed25519: Some(self.ed25519.verifying_key()),
            ml_dsa: self
                .ml_dsa
                .as_ref()
                .map(|pair| pair.public_key().as_ref().to_vec()),
        }
    }

    /// Sign a 32-byte root under `scheme`.
    ///
    /// The result is the Ed25519 signature, then the ML-DSA-87 signature, for
    /// the parts the scheme has.
    ///
    /// # Errors
    /// [`AuditError::InvalidKey`] for [`SignatureScheme::Ed25519`] alone, which
    /// is verify-only, or if ML-DSA-87 signing fails.
    pub(crate) fn sign_root(
        &self,
        scheme: SignatureScheme,
        root: &[u8; 32],
    ) -> AuditResult<Vec<u8>> {
        if scheme == SignatureScheme::Ed25519 {
            return Err(AuditError::InvalidKey(
                "ed25519 alone is verify-only; sign with ml-dsa-87 or ed25519+ml-dsa-87"
                    .to_string(),
            ));
        }
        let message = signed_message(scheme, root);
        let mut signature = Vec::with_capacity(signature_len(scheme));
        if scheme.has_ed25519() {
            use ed25519_dalek::Signer as _;
            signature.extend_from_slice(&self.ed25519.sign(&message).to_bytes());
        }
        if scheme.has_ml_dsa() {
            let pair = self.ml_dsa.as_ref().ok_or_else(|| {
                AuditError::InvalidKey("the ML-DSA-87 key could not be derived".to_string())
            })?;
            let start = signature.len();
            signature.resize(start + ML_DSA_87_SIGNATURE_LEN, 0);
            let written = pair
                .sign(&message, &mut signature[start..])
                .map_err(|_| AuditError::InvalidKey("ML-DSA-87 signing failed".to_string()))?;
            signature.truncate(start + written);
        }
        Ok(signature)
    }
}

/// A public key an auditor uses to check an artifact: an Ed25519 part, an
/// ML-DSA-87 part, or both.
///
/// The hex form is the Ed25519 key (32 bytes), then the ML-DSA-87 key (2592
/// bytes), for the parts present. The length tells the parts apart.
#[derive(Clone, PartialEq, Eq)]
pub struct AuditPublicKey {
    ed25519: Option<VerifyingKey>,
    ml_dsa: Option<Vec<u8>>,
}

impl std::fmt::Debug for AuditPublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditPublicKey")
            .field("ed25519", &self.ed25519_hex())
            .field("ml_dsa_87", &self.ml_dsa.is_some())
            .finish()
    }
}

impl AuditPublicKey {
    /// Lowercase hex of every part: Ed25519, then ML-DSA-87.
    #[must_use]
    pub fn to_hex(&self) -> String {
        let mut bytes = Vec::with_capacity(ED25519_PUBLIC_KEY_LEN + ML_DSA_87_PUBLIC_KEY_LEN);
        if let Some(key) = &self.ed25519 {
            bytes.extend_from_slice(key.as_bytes());
        }
        if let Some(key) = &self.ml_dsa {
            bytes.extend_from_slice(key);
        }
        hex::encode(&bytes)
    }

    /// Lowercase hex of the Ed25519 part, if any.
    #[must_use]
    pub fn ed25519_hex(&self) -> Option<String> {
        self.ed25519.as_ref().map(|key| hex::encode(key.as_bytes()))
    }

    /// Whether the key has an ML-DSA-87 part.
    #[must_use]
    pub fn has_ml_dsa(&self) -> bool {
        self.ml_dsa.is_some()
    }

    /// The scheme this key's parts make up.
    #[must_use]
    pub fn scheme(&self) -> SignatureScheme {
        match (self.ed25519.is_some(), self.ml_dsa.is_some()) {
            (true, true) => SignatureScheme::Ed25519MlDsa87,
            (false, true) => SignatureScheme::MlDsa87,
            _ => SignatureScheme::Ed25519,
        }
    }

    /// The parts of this key that `scheme` uses.
    ///
    /// # Errors
    /// [`AuditError::InvalidPublicKey`] if the key lacks a part the scheme
    /// needs.
    pub fn for_scheme(&self, scheme: SignatureScheme) -> AuditResult<Self> {
        let missing = |part: &str| {
            AuditError::InvalidPublicKey(format!("the key has no {part} part for {scheme}"))
        };
        Ok(Self {
            ed25519: if scheme.has_ed25519() {
                Some(self.ed25519.ok_or_else(|| missing("Ed25519"))?)
            } else {
                None
            },
            ml_dsa: if scheme.has_ml_dsa() {
                Some(self.ml_dsa.clone().ok_or_else(|| missing("ML-DSA-87"))?)
            } else {
                None
            },
        })
    }

    /// Whether this (trusted) key vouches for an artifact that embeds
    /// `embedded`.
    ///
    /// - A trusted ML-DSA-87 part must be in `embedded`, with the same value.
    /// - A trusted Ed25519 part must be in `embedded`, with the same value,
    ///   unless the trusted key also has an ML-DSA-87 part and `embedded` has
    ///   no Ed25519 part. So the full key that `aletheia audit-keygen` prints
    ///   anchors a `cnsa2` (ML-DSA-87 only) artifact.
    ///
    /// Stripping the post-quantum part is therefore caught: a trusted key with
    /// an ML-DSA-87 part never anchors an artifact without one. A trusted
    /// Ed25519-only key (from before Phase 2) still anchors a composite
    /// artifact with the same Ed25519 key.
    #[must_use]
    pub fn anchors(&self, embedded: &Self) -> bool {
        let ml_dsa_ok = self
            .ml_dsa
            .as_ref()
            .is_none_or(|key| embedded.ml_dsa.as_ref() == Some(key));
        let ed25519_ok = match (&self.ed25519, &embedded.ed25519) {
            (None, _) => true,
            (Some(trusted), Some(found)) => trusted == found,
            (Some(_), None) => self.ml_dsa.is_some(),
        };
        ml_dsa_ok && ed25519_ok
    }

    /// Parse a public key from its hex form: 32 bytes (Ed25519), 2592 bytes
    /// (ML-DSA-87), or 2624 bytes (Ed25519 then ML-DSA-87).
    ///
    /// # Errors
    /// Returns [`AuditError::InvalidPublicKey`] if not hex, a length that
    /// matches no form, or an invalid Ed25519 point.
    pub fn from_hex(s: &str) -> AuditResult<Self> {
        let bytes = hex::decode(s.trim())
            .ok_or_else(|| AuditError::InvalidPublicKey("not valid hex".to_string()))?;
        let (ed25519, ml_dsa) = match bytes.len() {
            ED25519_PUBLIC_KEY_LEN => (Some(bytes.as_slice()), None),
            ML_DSA_87_PUBLIC_KEY_LEN => (None, Some(bytes.as_slice())),
            n if n == ED25519_PUBLIC_KEY_LEN + ML_DSA_87_PUBLIC_KEY_LEN => {
                let (ed, ml) = bytes.split_at(ED25519_PUBLIC_KEY_LEN);
                (Some(ed), Some(ml))
            }
            n => {
                return Err(AuditError::InvalidPublicKey(format!(
                    "public key must be {ED25519_PUBLIC_KEY_LEN} (Ed25519), \
                     {ML_DSA_87_PUBLIC_KEY_LEN} (ML-DSA-87) or {} (both) bytes, got {n}",
                    ED25519_PUBLIC_KEY_LEN + ML_DSA_87_PUBLIC_KEY_LEN
                )));
            }
        };
        let ed25519 = match ed25519 {
            Some(raw) => {
                let mut arr = [0u8; ED25519_PUBLIC_KEY_LEN];
                arr.copy_from_slice(raw);
                Some(
                    VerifyingKey::from_bytes(&arr)
                        .map_err(|e| AuditError::InvalidPublicKey(e.to_string()))?,
                )
            }
            None => None,
        };
        Ok(Self {
            ed25519,
            ml_dsa: ml_dsa.map(<[u8]>::to_vec),
        })
    }

    /// Verify a signature over a 32-byte root under `scheme`. Every part of
    /// the scheme must verify.
    ///
    /// # Errors
    /// [`AuditError::SignatureInvalid`] if the signature has the wrong length
    /// for the scheme, the key lacks a part the scheme needs, or any part does
    /// not verify.
    pub(crate) fn verify_root(
        &self,
        scheme: SignatureScheme,
        root: &[u8; 32],
        signature: &[u8],
    ) -> AuditResult<()> {
        if signature.len() != signature_len(scheme) {
            return Err(AuditError::SignatureInvalid(format!(
                "a {scheme} signature is {} bytes, got {}",
                signature_len(scheme),
                signature.len()
            )));
        }
        let message = signed_message(scheme, root);
        let (ed_part, ml_part) = if scheme.has_ed25519() {
            signature.split_at(ED25519_SIGNATURE_LEN)
        } else {
            signature.split_at(0)
        };
        if scheme.has_ed25519() {
            use ed25519_dalek::Verifier as _;
            let key = self.ed25519.as_ref().ok_or_else(|| {
                AuditError::SignatureInvalid(format!("the key has no Ed25519 part for {scheme}"))
            })?;
            let mut raw = [0u8; ED25519_SIGNATURE_LEN];
            raw.copy_from_slice(ed_part);
            key.verify(&message, &Signature::from_bytes(&raw))
                .map_err(|e| AuditError::SignatureInvalid(format!("Ed25519: {e}")))?;
        }
        if scheme.has_ml_dsa() {
            let key = self.ml_dsa.as_ref().ok_or_else(|| {
                AuditError::SignatureInvalid(format!("the key has no ML-DSA-87 part for {scheme}"))
            })?;
            UnparsedPublicKey::new(&ML_DSA_87, key)
                .verify(&message, ml_part)
                .map_err(|_| {
                    AuditError::SignatureInvalid("ML-DSA-87 signature does not verify".to_string())
                })?;
        }
        Ok(())
    }
}
