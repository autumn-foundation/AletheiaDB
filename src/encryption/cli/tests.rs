use super::*;
use crate::encryption::config::KeyProviderConfig;
use std::path::PathBuf;

#[test]
fn generate_key_creates_file() {
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("test.key");

    let result = generate_key(&key_path).unwrap();

    assert!(key_path.exists(), "key file should exist after generation");
    assert_eq!(result.path, key_path.display().to_string());
}

#[test]
fn generate_key_result_correct() {
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("result_test.key");

    let result = generate_key(&key_path).unwrap();

    assert_eq!(result.key_length, 32);
    assert!(result.algorithm.contains("AES-256-GCM"));
    assert!(result.algorithm.contains("ChaCha20-Poly1305"));
}

#[test]
fn get_status_disabled() {
    let config = EncryptionConfig::disabled();
    let status = get_encryption_status(&config);

    assert!(!status.enabled);
    assert!(status.algorithm.is_none());
    assert!(status.provider_type.is_none());
    assert!(status.provider_detail.is_none());
}

#[test]
fn get_status_enabled_file() {
    let config = EncryptionConfig::file_based("/tmp/my.key");
    let status = get_encryption_status(&config);

    assert!(status.enabled);
    assert!(status.algorithm.is_some());
    assert_eq!(status.provider_type.as_deref(), Some("file"));
    assert!(status.provider_detail.as_ref().unwrap().contains("my.key"));
}

#[test]
fn get_status_enabled_env() {
    let config = EncryptionConfig::env_based("MY_SECRET_KEY");
    let status = get_encryption_status(&config);

    assert!(status.enabled);
    assert!(status.algorithm.is_some());
    assert_eq!(status.provider_type.as_deref(), Some("env"));
    assert_eq!(status.provider_detail.as_deref(), Some("MY_SECRET_KEY"));
}

#[test]
fn get_status_algorithm_variants() {
    // Auto
    let config = EncryptionConfig {
        key_derivation: crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        enabled: true,
        algorithm: Algorithm::Auto,
        key_provider: KeyProviderConfig::Env {
            variable: "X".into(),
        },
        audit: crate::encryption::config::AuditConfig::default(),
    };
    let status = get_encryption_status(&config);
    assert!(status.algorithm.as_ref().unwrap().contains("Auto"));

    // AES
    let config = EncryptionConfig {
        key_derivation: crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        enabled: true,
        algorithm: Algorithm::Aes256Gcm,
        key_provider: KeyProviderConfig::Env {
            variable: "X".into(),
        },
        audit: crate::encryption::config::AuditConfig::default(),
    };
    let status = get_encryption_status(&config);
    assert_eq!(status.algorithm.as_deref(), Some("AES-256-GCM"));

    // ChaCha
    let config = EncryptionConfig {
        key_derivation: crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        enabled: true,
        algorithm: Algorithm::ChaCha20Poly1305,
        key_provider: KeyProviderConfig::Env {
            variable: "X".into(),
        },
        audit: crate::encryption::config::AuditConfig::default(),
    };
    let status = get_encryption_status(&config);
    assert_eq!(status.algorithm.as_deref(), Some("ChaCha20-Poly1305"));
}

#[test]
fn format_status_disabled() {
    let status = EncryptionStatus {
        enabled: false,
        algorithm: None,
        provider_type: None,
        provider_detail: None,
    };
    let formatted = format_encryption_status(&status);

    assert!(formatted.contains("DISABLED"));
    assert!(formatted.contains("Encryption Status"));
}

#[test]
fn format_status_enabled() {
    let status = EncryptionStatus {
        enabled: true,
        algorithm: Some("AES-256-GCM".into()),
        provider_type: Some("file".into()),
        provider_detail: Some("/etc/keys/master.key".into()),
    };
    let formatted = format_encryption_status(&status);

    assert!(formatted.contains("ENABLED"));
    assert!(formatted.contains("AES-256-GCM"));
    assert!(formatted.contains("file"));
    assert!(formatted.contains("/etc/keys/master.key"));
}

#[test]
fn validate_key_file_valid() {
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("valid.key");

    // Generate a valid key file first
    FileKeyProvider::generate_key_file(&key_path).unwrap();

    assert!(validate_key_file(&key_path).is_ok());
}

#[test]
fn validate_key_file_missing() {
    let result = validate_key_file(&PathBuf::from("/nonexistent/path/missing.key"));

    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        matches!(err, KeyProviderError::KeyNotFound),
        "expected KeyNotFound, got: {err}"
    );
}
