//! Post-quantum TLS configs for every connection AletheiaDB makes or serves
//! (ADR-0073, `pq-tls` feature).
//!
//! Every config uses the rustls `aws-lc-rs` provider, which has ML-KEM. The
//! key-exchange groups are the ones the [`CryptoProfile`] permits, in its
//! order of preference:
//!
//! - [`CryptoProfile::Default`]: `X25519MLKEM768`, `MLKEM1024`,
//!   `SECP256R1MLKEM768`, then the classical groups for peers that have no
//!   post-quantum group yet. TLS 1.3 and 1.2.
//! - [`CryptoProfile::Cnsa2`]: `MLKEM1024` only, TLS 1.3 only, and only the
//!   `TLS13_AES_256_GCM_SHA384` cipher suite. A peer with no ML-KEM-1024
//!   can't complete a handshake.
//!
//! TLS 1.3 signs the handshake transcript, so an attacker in the path can't
//! force a classical group on two peers that both offer a post-quantum one.
//! Certificates stay classical (RSA or ECDSA): a forged certificate is not a
//! record-now-decrypt-later risk.
//!
//! The `ring` provider has no ML-KEM, so AletheiaDB never uses it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::crypto::aws_lc_rs::{self, cipher_suite, kx_group};
use rustls::crypto::{CryptoProvider, SupportedKxGroup};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ClientConfig, NamedGroup, RootCertStore, ServerConfig, SupportedProtocolVersion};

use super::{CryptoProfile, CryptoProfileError, KeyExchangeGroup};

#[cfg(test)]
mod tests;

/// The key-exchange groups of the rustls `aws-lc-rs` provider.
pub const SUPPORTED_GROUPS: [KeyExchangeGroup; 6] = [
    KeyExchangeGroup::X25519MlKem768,
    KeyExchangeGroup::MlKem1024,
    KeyExchangeGroup::Secp256r1MlKem768,
    KeyExchangeGroup::X25519,
    KeyExchangeGroup::Secp256r1,
    KeyExchangeGroup::Secp384r1,
];

const ALL_VERSIONS: &[&SupportedProtocolVersion] =
    &[&rustls::version::TLS13, &rustls::version::TLS12];
const TLS13_ONLY: &[&SupportedProtocolVersion] = &[&rustls::version::TLS13];

/// Errors from building a TLS config.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    /// The profile permits no group the provider supports.
    #[error(transparent)]
    Profile(#[from] CryptoProfileError),
    /// A certificate or key file could not be read or parsed.
    #[error("TLS file {path}: {reason}")]
    File {
        /// The file.
        path: PathBuf,
        /// What went wrong.
        reason: String,
    },
    /// rustls refused the config (for example a key that does not match the
    /// certificate).
    #[error("TLS config: {0}")]
    Rustls(#[from] rustls::Error),
}

impl From<TlsError> for crate::core::error::Error {
    fn from(error: TlsError) -> Self {
        match error {
            TlsError::Profile(profile) => profile.into(),
            other => Self::Other(other.to_string()),
        }
    }
}

impl KeyExchangeGroup {
    /// The rustls `aws-lc-rs` implementation of the group.
    #[must_use]
    pub fn rustls_group(self) -> &'static dyn SupportedKxGroup {
        match self {
            Self::X25519 => kx_group::X25519,
            Self::Secp256r1 => kx_group::SECP256R1,
            Self::Secp384r1 => kx_group::SECP384R1,
            Self::X25519MlKem768 => kx_group::X25519MLKEM768,
            Self::Secp256r1MlKem768 => kx_group::SECP256R1MLKEM768,
            Self::MlKem1024 => kx_group::MLKEM1024,
        }
    }

    /// The group with this TLS codepoint, if AletheiaDB knows it.
    #[must_use]
    pub fn from_named_group(group: NamedGroup) -> Option<Self> {
        SUPPORTED_GROUPS
            .into_iter()
            .find(|candidate| candidate.rustls_group().name() == group)
    }
}

/// The rustls crypto provider for `profile`: `aws-lc-rs` with the profile's
/// key-exchange groups and cipher suites.
///
/// # Errors
///
/// [`TlsError::Profile`] if the profile permits no supported post-quantum
/// group. That can't happen with the current profiles.
pub fn crypto_provider(profile: CryptoProfile) -> Result<Arc<CryptoProvider>, TlsError> {
    let groups = profile.select_key_exchange(&SUPPORTED_GROUPS)?;
    let cipher_suites = match profile {
        CryptoProfile::Default => aws_lc_rs::DEFAULT_CIPHER_SUITES.to_vec(),
        CryptoProfile::Cnsa2 => vec![cipher_suite::TLS13_AES_256_GCM_SHA384],
    };
    Ok(Arc::new(CryptoProvider {
        cipher_suites,
        kx_groups: groups
            .into_iter()
            .map(KeyExchangeGroup::rustls_group)
            .collect(),
        ..aws_lc_rs::default_provider()
    }))
}

const fn protocol_versions(profile: CryptoProfile) -> &'static [&'static SupportedProtocolVersion] {
    match profile {
        CryptoProfile::Default => ALL_VERSIONS,
        CryptoProfile::Cnsa2 => TLS13_ONLY,
    }
}

/// A client config for `profile` that trusts `roots`.
///
/// # Errors
///
/// [`TlsError`] if the provider can't be built for the profile.
pub fn client_config(
    profile: CryptoProfile,
    roots: RootCertStore,
) -> Result<ClientConfig, TlsError> {
    Ok(
        ClientConfig::builder_with_provider(crypto_provider(profile)?)
            .with_protocol_versions(protocol_versions(profile))?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

/// A server config for `profile` that presents `cert_chain`.
///
/// # Errors
///
/// [`TlsError::Rustls`] if `key` does not fit the certificate.
pub fn server_config(
    profile: CryptoProfile,
    cert_chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<ServerConfig, TlsError> {
    Ok(
        ServerConfig::builder_with_provider(crypto_provider(profile)?)
            .with_protocol_versions(protocol_versions(profile))?
            .with_no_client_auth()
            .with_single_cert(cert_chain, key)?,
    )
}

/// The Mozilla root certificates (the `webpki-roots` crate).
#[must_use]
pub fn mozilla_roots() -> RootCertStore {
    RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    }
}

/// Every certificate in the PEM file at `path`.
///
/// # Errors
///
/// [`TlsError::File`] if the file can't be read, isn't PEM, or holds no
/// certificate.
pub fn load_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let certs = CertificateDer::pem_file_iter(path)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|e| file_error(path, e))?;
    if certs.is_empty() {
        return Err(file_error(path, "no CERTIFICATE block"));
    }
    Ok(certs)
}

/// The first private key in the PEM file at `path` (PKCS#8, PKCS#1 or SEC1).
///
/// # Errors
///
/// [`TlsError::File`] if the file can't be read or holds no private key.
pub fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>, TlsError> {
    PrivateKeyDer::from_pem_file(path).map_err(|e| file_error(path, e))
}

/// `base` plus every certificate in the PEM file at `path`.
///
/// # Errors
///
/// [`TlsError::File`] if the file holds no certificate rustls accepts as a
/// trust anchor.
pub fn add_roots_from_file(
    mut base: RootCertStore,
    path: &Path,
) -> Result<RootCertStore, TlsError> {
    let (added, _ignored) = base.add_parsable_certificates(load_certificates(path)?);
    if added == 0 {
        return Err(file_error(path, "no usable CA certificate"));
    }
    Ok(base)
}

/// The group a finished handshake used.
#[must_use]
pub fn negotiated_group(connection: &rustls::CommonState) -> Option<KeyExchangeGroup> {
    connection
        .negotiated_key_exchange_group()
        .and_then(|group| KeyExchangeGroup::from_named_group(group.name()))
}

fn file_error(path: &Path, reason: impl std::fmt::Display) -> TlsError {
    TlsError::File {
        path: path.to_path_buf(),
        reason: reason.to_string(),
    }
}

/// A self-signed certificate for `localhost` and `127.0.0.1`, written as PEM
/// files into `dir`, for tests.
#[cfg(test)]
pub(crate) struct TestIdentity {
    /// The certificate chain (one self-signed certificate).
    pub chain: Vec<CertificateDer<'static>>,
    /// The PEM certificate file. It is also the CA file that trusts it.
    pub cert_path: PathBuf,
    /// The PEM private key file.
    pub key_path: PathBuf,
}

#[cfg(test)]
impl TestIdentity {
    pub(crate) fn new(dir: &Path) -> Self {
        let generated = rcgen::generate_simple_self_signed(vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
        ])
        .expect("generate a test certificate");
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        std::fs::write(&cert_path, generated.cert.pem()).expect("write cert");
        std::fs::write(&key_path, generated.signing_key.serialize_pem()).expect("write key");
        Self {
            chain: vec![generated.cert.der().clone()],
            cert_path,
            key_path,
        }
    }

    /// The private key.
    pub(crate) fn key(&self) -> PrivateKeyDer<'static> {
        load_private_key(&self.key_path).expect("load test key")
    }

    /// A root store that trusts only this certificate.
    pub(crate) fn roots(&self) -> RootCertStore {
        add_roots_from_file(RootCertStore::empty(), &self.cert_path).expect("load test root")
    }
}
