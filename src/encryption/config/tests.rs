use super::*;

#[test]
fn default_is_disabled() {
    let config = EncryptionConfig::default();
    assert!(!config.enabled);
    assert_eq!(config.algorithm, Algorithm::Auto);
    assert_eq!(
        config.key_provider,
        KeyProviderConfig::Env {
            variable: "ALETHEIADB_MEK".to_string()
        }
    );
}

#[test]
fn disabled_matches_default() {
    assert_eq!(EncryptionConfig::disabled(), EncryptionConfig::default());
}

#[test]
fn file_based_is_enabled() {
    let config = EncryptionConfig::file_based("/tmp/my.key");
    assert!(config.enabled);
    assert_eq!(config.algorithm, Algorithm::Auto);
    assert_eq!(
        config.key_provider,
        KeyProviderConfig::File {
            path: PathBuf::from("/tmp/my.key")
        }
    );
}

#[test]
fn env_based_is_enabled() {
    let config = EncryptionConfig::env_based("MY_CUSTOM_KEY");
    assert!(config.enabled);
    assert_eq!(config.algorithm, Algorithm::Auto);
    assert_eq!(
        config.key_provider,
        KeyProviderConfig::Env {
            variable: "MY_CUSTOM_KEY".to_string()
        }
    );
}

#[test]
fn audit_disabled_by_default() {
    let config = EncryptionConfig::default();
    assert!(!config.audit.enabled);
    assert_eq!(config.audit.level, AuditLevel::KeyEvents);
    assert_eq!(config.audit.destination, AuditDestination::Stdout);
    assert!(config.audit.file_path.is_none());
    assert!(config.audit.rotation.is_none());
    assert!(config.audit.retention_days.is_none());
}

#[cfg(feature = "config-toml")]
#[test]
fn audit_config_round_trips_via_toml() {
    let toml_str = r#"
enabled = true

[audit]
enabled = true
level = "all_operations"
destination = "file"
file_path = "logs/encryption-audit.log"
rotation = "daily"
retention_days = 90
"#;

    let parsed: EncryptionConfig = toml::from_str(toml_str).expect("parse encryption config");
    assert!(parsed.enabled);
    assert!(parsed.audit.enabled);
    assert_eq!(parsed.audit.level, AuditLevel::AllOperations);
    assert_eq!(parsed.audit.destination, AuditDestination::File);
    assert_eq!(
        parsed.audit.file_path,
        Some(PathBuf::from("logs/encryption-audit.log"))
    );
    assert_eq!(parsed.audit.rotation.as_deref(), Some("daily"));
    assert_eq!(parsed.audit.retention_days, Some(90));

    // Round-trip: re-serialize and re-parse yields an equal config.
    let serialized = toml::to_string(&parsed).expect("serialize");
    let reparsed: EncryptionConfig = toml::from_str(&serialized).expect("reparse");
    assert_eq!(parsed, reparsed);
}

#[cfg(feature = "config-toml")]
#[test]
fn audit_level_serde_snake_case() {
    assert_eq!(
        toml::from_str::<EncryptionConfig>("[audit]\nlevel = \"key_events\"\n")
            .unwrap()
            .audit
            .level,
        AuditLevel::KeyEvents
    );
    assert_eq!(
        toml::from_str::<EncryptionConfig>("[audit]\nlevel = \"none\"\n")
            .unwrap()
            .audit
            .level,
        AuditLevel::None
    );
}

#[test]
fn key_provider_config_debug_does_not_leak_blob() {
    // The KMS wrapped-key ciphertext blob must never appear in Debug output,
    // for the enum itself or the enclosing EncryptionConfig.
    let blob = "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVowMTIzNDU2Nzg5"; // arbitrary base64
    let cfg = KeyProviderConfig::Kms {
        key_id: "alias/prod".to_string(),
        encrypted_data_key: blob.to_string(),
        region: Some("us-east-1".to_string()),
        endpoint_url: None,
    };

    let dbg = format!("{cfg:?}");
    assert!(
        !dbg.contains(blob),
        "KeyProviderConfig Debug leaked the wrapped-key blob: {dbg}"
    );
    assert!(dbg.contains("redacted"), "expected redaction marker: {dbg}");
    // Non-secret fields stay visible for diagnostics.
    assert!(dbg.contains("alias/prod"));
    assert!(dbg.contains("us-east-1"));

    // The blob must also not leak through the enclosing EncryptionConfig's
    // (derived) Debug, which delegates to the manual impl above.
    let enclosing = EncryptionConfig {
        key_derivation: crate::encryption::KeyDerivationAlgorithm::HkdfSha256,
        enabled: true,
        algorithm: Algorithm::default(),
        key_provider: cfg,
        audit: AuditConfig::default(),
    };
    let enc_dbg = format!("{enclosing:?}");
    assert!(
        !enc_dbg.contains(blob),
        "EncryptionConfig Debug leaked the wrapped-key blob: {enc_dbg}"
    );
    assert!(enc_dbg.contains("redacted"));
}

#[cfg(feature = "config-toml")]
#[test]
fn encryption_config_without_audit_block_defaults_disabled() {
    // A config with no [audit] block must leave auditing disabled -- zero
    // behavior change for existing configs.
    let parsed: EncryptionConfig =
        toml::from_str("enabled = false\n").expect("parse without audit block");
    assert!(!parsed.audit.enabled);
}
