//! AWS KMS key provider (Issue #3587), gated behind `encryption-aws-kms`.
//!
//! # Envelope model
//!
//! The Master Encryption Key (MEK) is never stored in plaintext. Instead the
//! configuration carries:
//! - a KMS key id / ARN, and
//! - a **base64-encoded KMS-encrypted data-key ciphertext blob** (the wrapped
//!   MEK).
//!
//! At startup [`get_mek`](KmsKeyProvider::get_mek) calls KMS `Decrypt` on the
//! blob and returns the recovered 32-byte plaintext as a
//! [`Zeroizing<[u8; 32]>`]. Nothing sensitive is logged or exposed via `Debug`.
//!
//! # Async bridge
//!
//! `aws-sdk-kms` is async but the [`KeyProvider`] trait is synchronous, so this
//! provider owns an internal current-thread Tokio runtime and blocks on the
//! `Decrypt` future. If a call happens to occur *inside* an ambient Tokio
//! runtime (which would make a nested `block_on` panic), the future is run on a
//! dedicated OS thread instead, detected via
//! [`Handle::try_current`](tokio::runtime::Handle::try_current).
//!
//! # Credentials
//!
//! Credentials are read from the standard `AWS_ACCESS_KEY_ID` /
//! `AWS_SECRET_ACCESS_KEY` / `AWS_SESSION_TOKEN` environment variables. A full
//! default credential provider chain (instance metadata, SSO, config files) via
//! `aws-config` is a deliberate follow-up; the envelope-decrypt flow is
//! identical either way.

use std::fmt;

use aws_sdk_kms::Client;
use aws_sdk_kms::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_kms::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_kms::operation::decrypt::DecryptError;
use aws_sdk_kms::primitives::Blob;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use tokio::runtime::{Handle, Runtime};
use zeroize::Zeroizing;

use crate::encryption::KeyProviderError;
use crate::encryption::key_provider::KeyProvider;

/// The single logical key version this envelope model exposes.
const CURRENT_VERSION: u32 = 1;

/// Configuration for the AWS KMS key provider.
#[derive(Clone)]
pub struct KmsConfig {
    /// KMS key id or ARN used to decrypt the data key.
    pub key_id: String,
    /// Base64-encoded KMS-encrypted data-key ciphertext blob (the wrapped MEK).
    pub encrypted_data_key: String,
    /// AWS region (defaults to `us-east-1` if unset).
    pub region: Option<String>,
    /// Optional custom endpoint URL (e.g. LocalStack or a VPC endpoint).
    pub endpoint_url: Option<String>,
}

impl fmt::Debug for KmsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Redact the wrapped-key blob; key_id/region/endpoint are not secret but
        // the ciphertext blob is treated as sensitive material.
        f.debug_struct("KmsConfig")
            .field("key_id", &self.key_id)
            .field("encrypted_data_key", &"<redacted>")
            .field("region", &self.region)
            .field("endpoint_url", &self.endpoint_url)
            .finish()
    }
}

/// Decrypts a KMS-wrapped data key into the MEK on demand.
pub struct KmsKeyProvider {
    client: Client,
    key_id: String,
    /// Raw (base64-decoded) ciphertext blob.
    blob: Vec<u8>,
    runtime: Runtime,
}

impl fmt::Debug for KmsKeyProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // NEVER expose the wrapped-key blob.
        f.debug_struct("KmsKeyProvider")
            .field("key_id", &self.key_id)
            .field("blob", &"<redacted>")
            .finish()
    }
}

impl KmsKeyProvider {
    /// Build a KMS key provider from config.
    ///
    /// # Errors
    ///
    /// Returns [`KeyProviderError::InvalidKeyFormat`] if the ciphertext blob is
    /// not valid base64, or [`KeyProviderError::Unavailable`] if the internal
    /// runtime cannot be constructed.
    pub fn new(config: &KmsConfig) -> Result<Self, KeyProviderError> {
        let blob = BASE64
            .decode(config.encrypted_data_key.as_bytes())
            .map_err(|_| {
                KeyProviderError::InvalidKeyFormat(
                    "encrypted_data_key is not valid base64".to_string(),
                )
            })?;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| {
                KeyProviderError::Unavailable(format!("failed to build KMS runtime: {e}"))
            })?;

        // Credentials from the standard AWS_* environment variables. Missing
        // credentials simply yield an auth failure at Decrypt time (typed
        // AccessDenied), never a panic.
        let access = std::env::var("AWS_ACCESS_KEY_ID").unwrap_or_default();
        let secret = std::env::var("AWS_SECRET_ACCESS_KEY").unwrap_or_default();
        let session = std::env::var("AWS_SESSION_TOKEN").ok();
        let creds = Credentials::new(access, secret, session, None, "aletheia-env");

        let region = config
            .region
            .clone()
            .or_else(|| std::env::var("AWS_REGION").ok())
            .unwrap_or_else(|| "us-east-1".to_string());

        let mut builder = aws_sdk_kms::config::Builder::default()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(region))
            .credentials_provider(creds)
            // Fail fast rather than retrying against an unreachable endpoint.
            .retry_config(aws_sdk_kms::config::retry::RetryConfig::disabled())
            .timeout_config(
                aws_sdk_kms::config::timeout::TimeoutConfig::builder()
                    .operation_timeout(std::time::Duration::from_secs(10))
                    .operation_attempt_timeout(std::time::Duration::from_secs(5))
                    .build(),
            );
        if let Some(ep) = &config.endpoint_url {
            builder = builder.endpoint_url(ep.clone());
        }
        let client = Client::from_conf(builder.build());

        Ok(Self {
            client,
            key_id: config.key_id.clone(),
            blob,
            runtime,
        })
    }

    /// Test-only constructor injecting an already-built KMS `Client` (e.g. one
    /// backed by a mocked transport) plus the raw ciphertext blob, bypassing the
    /// real AWS credential/endpoint config. Not part of the public API; lets the
    /// Decrypt success path be exercised without a live KMS.
    #[cfg(test)]
    fn with_client_for_test(client: Client, blob: Vec<u8>) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        Self {
            client,
            key_id: "alias/test".to_string(),
            blob,
            runtime,
        }
    }

    /// Run the (owned, `'static`) decrypt future to completion, bridging the
    /// async client into the synchronous trait without panicking inside an
    /// ambient runtime.
    fn block_on_decrypt(&self) -> Result<Zeroizing<[u8; 32]>, KeyProviderError> {
        let fut = decrypt(self.client.clone(), self.key_id.clone(), self.blob.clone());

        if Handle::try_current().is_ok() {
            // We are inside another Tokio runtime; a nested block_on would
            // panic. Run on a dedicated OS thread with our runtime's handle.
            let handle = self.runtime.handle().clone();
            let jh = std::thread::spawn(move || handle.block_on(fut));
            jh.join().unwrap_or_else(|_| {
                Err(KeyProviderError::Unavailable(
                    "KMS decrypt worker thread panicked".to_string(),
                ))
            })
        } else {
            self.runtime.block_on(fut)
        }
    }
}

/// The owned, `'static` decrypt future body.
async fn decrypt(
    client: Client,
    key_id: String,
    blob: Vec<u8>,
) -> Result<Zeroizing<[u8; 32]>, KeyProviderError> {
    let out = client
        .decrypt()
        .key_id(key_id)
        .ciphertext_blob(Blob::new(blob))
        .send()
        .await
        .map_err(map_decrypt_err)?;

    let plaintext = out.plaintext().ok_or_else(|| {
        KeyProviderError::InvalidKeyFormat("KMS returned no plaintext".to_string())
    })?;
    plaintext_to_key(plaintext.as_ref())
}

/// Convert a decrypted plaintext byte slice into a 32-byte MEK.
fn plaintext_to_key(bytes: &[u8]) -> Result<Zeroizing<[u8; 32]>, KeyProviderError> {
    if bytes.len() != 32 {
        return Err(KeyProviderError::InvalidKeyFormat(format!(
            "KMS plaintext data key is {} bytes, expected 32",
            bytes.len()
        )));
    }
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(bytes);
    Ok(key)
}

/// Map a KMS `Decrypt` SDK error into a typed [`KeyProviderError`] without
/// leaking any request/response body.
fn map_decrypt_err<R>(e: SdkError<DecryptError, R>) -> KeyProviderError {
    match &e {
        SdkError::TimeoutError(_) => {
            KeyProviderError::Unavailable("KMS request timed out".to_string())
        }
        SdkError::DispatchFailure(_) => {
            KeyProviderError::Unavailable("KMS transport/dispatch failure".to_string())
        }
        SdkError::ResponseError(_) => {
            KeyProviderError::Unavailable("KMS returned an unparseable response".to_string())
        }
        SdkError::ServiceError(se) => {
            let code = se.err().code().unwrap_or("Unknown");
            if code.contains("AccessDenied")
                || code.contains("NotAuthorized")
                || code.contains("Unauthorized")
                || code.contains("Disabled")
                || code.contains("InvalidState")
            {
                KeyProviderError::AccessDenied(format!("KMS denied decrypt ({code})"))
            } else if code.contains("Throttling")
                || code.contains("Internal")
                || code.contains("Unavailable")
                || code.contains("DependencyTimeout")
            {
                KeyProviderError::Unavailable(format!("KMS transient error ({code})"))
            } else {
                KeyProviderError::Provider(Box::new(std::io::Error::other(format!(
                    "KMS decrypt error ({code})"
                ))))
            }
        }
        _ => KeyProviderError::Provider(Box::new(std::io::Error::other(
            "KMS decrypt failed".to_string(),
        ))),
    }
}

impl KeyProvider for KmsKeyProvider {
    fn get_mek(&self) -> Result<Zeroizing<[u8; 32]>, KeyProviderError> {
        self.block_on_decrypt()
    }

    fn get_key_version(&self, version: u32) -> Result<Zeroizing<[u8; 32]>, KeyProviderError> {
        // The envelope model wraps a single data key. Only the current version
        // is retrievable; any other version is a typed KeyNotFound (never a
        // panic). Native KMS key-rotation history is a follow-up.
        if version == CURRENT_VERSION || version == 0 {
            self.get_mek()
        } else {
            Err(KeyProviderError::KeyNotFound)
        }
    }

    fn provider_name(&self) -> &'static str {
        "kms"
    }

    fn health_check(&self) -> Result<(), KeyProviderError> {
        self.get_mek().map(|_| ())
    }
}

#[cfg(test)]
mod tests;
