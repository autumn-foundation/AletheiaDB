//! Cipher factory and algorithm selection.
//!
//! Resolves the `Auto` algorithm choice based on hardware capabilities and
//! constructs the appropriate cipher implementation.

use zeroize::Zeroizing;

use crate::encryption::cipher::{
    AES_256_GCM_ID, Aes256GcmCipher, CHACHA20_POLY1305_ID, ChaCha20Poly1305Cipher, Cipher,
};

/// Supported encryption algorithms.
///
/// `Auto` selects the best algorithm based on hardware capabilities at runtime.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "kebab-case"))]
pub enum Algorithm {
    /// AES-256-GCM -- preferred when AES-NI hardware acceleration is available.
    Aes256Gcm,
    /// ChaCha20-Poly1305 -- preferred on platforms without AES-NI.
    ChaCha20Poly1305,
    /// Automatically select the best algorithm based on CPU features.
    #[default]
    Auto,
}

impl Algorithm {
    /// Resolve `Auto` to a concrete algorithm based on hardware capabilities.
    ///
    /// - On x86/x86_64 with AES-NI: resolves to `Aes256Gcm`
    /// - Otherwise: resolves to `ChaCha20Poly1305`
    ///
    /// Non-`Auto` variants pass through unchanged.
    #[must_use]
    pub fn resolve(self) -> Self {
        match self {
            Self::Auto => {
                if cpu_has_aes_ni() {
                    Self::Aes256Gcm
                } else {
                    Self::ChaCha20Poly1305
                }
            }
            concrete => concrete,
        }
    }
}

/// Check whether the CPU supports AES-NI hardware acceleration.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
fn cpu_has_aes_ni() -> bool {
    is_x86_feature_detected!("aes")
}

/// Non-x86 platforms do not have AES-NI.
#[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
fn cpu_has_aes_ni() -> bool {
    false
}

/// Create a boxed [`Cipher`] for the given algorithm and key.
///
/// If `algorithm` is [`Algorithm::Auto`], it is resolved first via
/// [`Algorithm::resolve`].
pub fn create_cipher(algorithm: Algorithm, key: &Zeroizing<[u8; 32]>) -> Box<dyn Cipher> {
    match algorithm.resolve() {
        Algorithm::Aes256Gcm => Box::new(Aes256GcmCipher::new(key)),
        Algorithm::ChaCha20Poly1305 => Box::new(ChaCha20Poly1305Cipher::new(key)),
        Algorithm::Auto => unreachable!("resolve() always returns a concrete algorithm"),
    }
}

/// Look up an [`Algorithm`] by its numeric wire-format identifier.
///
/// Returns `None` for unknown IDs (including 0 = plaintext).
pub fn algorithm_from_id(id: u8) -> Option<Algorithm> {
    match id {
        AES_256_GCM_ID => Some(Algorithm::Aes256Gcm),
        CHACHA20_POLY1305_ID => Some(Algorithm::ChaCha20Poly1305),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
