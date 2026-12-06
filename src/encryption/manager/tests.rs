use super::*;
use crate::encryption::key_provider::FileKeyProvider;

#[test]
fn from_config_with_file_provider() {
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("test.key");
    FileKeyProvider::generate_key_file(&key_path).unwrap();

    let config = EncryptionConfig::file_based(&key_path);
    let mgr = EncryptionManager::from_config(&config).unwrap();

    assert_eq!(mgr.provider_name(), "file");

    // All four ciphers should round-trip independently.
    let plaintext = b"manager test payload";
    let aad = b"test-aad";

    for (label, cipher) in [
        ("wal", mgr.wal_cipher()),
        ("index", mgr.index_cipher()),
        ("cold", mgr.cold_cipher()),
        ("checkpoint", mgr.checkpoint_cipher()),
    ] {
        let encrypted = cipher.encrypt(plaintext, aad).unwrap();
        let decrypted = cipher.decrypt(&encrypted, aad).unwrap();
        assert_eq!(
            decrypted.as_slice(),
            plaintext,
            "{label} cipher roundtrip failed"
        );
    }
}

#[test]
fn from_config_different_ciphers_per_component() {
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("test.key");
    FileKeyProvider::generate_key_file(&key_path).unwrap();

    let config = EncryptionConfig::file_based(&key_path);
    let mgr = EncryptionManager::from_config(&config).unwrap();

    let plaintext = b"cross-cipher test";
    let aad = b"test-aad";

    // Encrypt with WAL cipher, attempt decrypt with index cipher -- must fail.
    let wal_encrypted = mgr.wal_cipher().encrypt(plaintext, aad).unwrap();
    let result = mgr.index_cipher().decrypt(&wal_encrypted, aad);
    assert!(
        result.is_err(),
        "Decrypting WAL ciphertext with index cipher should fail (different DEKs)"
    );
}

#[test]
fn from_config_missing_key_file() {
    let config = EncryptionConfig::file_based("/nonexistent/path/missing.key");
    let err = EncryptionManager::from_config(&config).unwrap_err();
    assert!(
        matches!(err, KeyProviderError::KeyNotFound),
        "expected KeyNotFound, got: {err}"
    );
}

#[test]
fn from_config_emits_key_loaded_audit_event() {
    use crate::encryption::audit::AuditLevel;

    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("test.key");
    FileKeyProvider::generate_key_file(&key_path).unwrap();

    let config = EncryptionConfig::file_based(&key_path);
    let (logger, buf) = EncryptionAuditLogger::with_capture(AuditLevel::KeyEvents, "node-1");

    let mgr = EncryptionManager::from_config_with_logger(&config, logger).unwrap();
    assert_eq!(mgr.provider_name(), "file");

    let lines = buf.lock().unwrap();
    assert_eq!(lines.len(), 1, "exactly one key.loaded event");
    let v: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(v["event"], "key.loaded");
    assert_eq!(v["data"]["provider_type"], "file");
    assert_eq!(v["data"]["key_version"], 1);
}

#[test]
fn from_config_emits_key_access_denied_on_failure() {
    use crate::encryption::audit::AuditLevel;

    // A file provider pointed at a missing key => load failure.
    let config = EncryptionConfig::file_based("/nonexistent/path/missing.key");
    let (logger, buf) = EncryptionAuditLogger::with_capture(AuditLevel::KeyEvents, "node-1");

    let err = EncryptionManager::from_config_with_logger(&config, logger).unwrap_err();
    assert!(matches!(err, KeyProviderError::KeyNotFound));

    let lines = buf.lock().unwrap();
    assert_eq!(lines.len(), 1, "exactly one key.access.denied event");
    let line = &lines[0];
    // No path leakage: the raw key file path must not appear in the audit line.
    assert!(
        !line.contains("missing.key") && !line.contains("/nonexistent"),
        "audit line leaked the key file path: {line}"
    );
    let v: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(v["event"], "key.access.denied");
    assert_eq!(v["level"], "error");
    assert_eq!(v["data"]["provider"], "file");
    assert_eq!(v["data"]["error"], "key_not_found");
}

#[test]
fn error_category_never_includes_details() {
    // Categories are fixed tokens -- they can never carry a path or key bytes.
    assert_eq!(
        error_category(&KeyProviderError::KeyNotFound),
        "key_not_found"
    );
    assert_eq!(
        error_category(&KeyProviderError::InvalidKeyFormat(
            "/secret/path leaked".into()
        )),
        "invalid_key_format"
    );
    assert_eq!(
        error_category(&KeyProviderError::AccessDenied("secret".into())),
        "access_denied"
    );
}

#[test]
fn from_config_default_audit_disabled_is_silent() {
    // Default config (no audit block) => disabled logger, zero output.
    let dir = tempfile::tempdir().unwrap();
    let key_path = dir.path().join("test.key");
    FileKeyProvider::generate_key_file(&key_path).unwrap();

    let config = EncryptionConfig::file_based(&key_path);
    assert!(!config.audit.enabled);
    // Must construct successfully with auditing disabled (no panic, no output).
    let mgr = EncryptionManager::from_config(&config).unwrap();
    assert_eq!(
        mgr.audit_logger().level(),
        crate::encryption::audit::AuditLevel::None
    );
}
