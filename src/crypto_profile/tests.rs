use proptest::prelude::*;

use super::*;
use crate::config::{AletheiaDBConfig, ReplicationConfig};
use crate::encryption::config::EncryptionConfig;

const ALL_GROUPS: [KeyExchangeGroup; 6] = [
    KeyExchangeGroup::X25519,
    KeyExchangeGroup::Secp256r1,
    KeyExchangeGroup::Secp384r1,
    KeyExchangeGroup::X25519MlKem768,
    KeyExchangeGroup::Secp256r1MlKem768,
    KeyExchangeGroup::MlKem1024,
];

const PROFILES: [CryptoProfile; 2] = [CryptoProfile::Default, CryptoProfile::Cnsa2];

/// What rustls 0.23 with the aws-lc-rs provider supports.
const AWS_LC_RS: &[KeyExchangeGroup] = &ALL_GROUPS;

/// What rustls 0.23 with the ring provider supports: no ML-KEM.
const RING: &[KeyExchangeGroup] = &[
    KeyExchangeGroup::X25519,
    KeyExchangeGroup::Secp256r1,
    KeyExchangeGroup::Secp384r1,
];

fn encrypted(algorithm: Algorithm, key_provider: KeyProviderConfig) -> AletheiaDBConfig {
    AletheiaDBConfig::builder()
        .encryption(EncryptionConfig {
            enabled: true,
            algorithm,
            key_provider,
            ..EncryptionConfig::default()
        })
        .build()
}

fn env_key() -> KeyProviderConfig {
    KeyProviderConfig::Env {
        variable: "ALETHEIADB_TEST_MEK".to_owned(),
    }
}

fn vault_key() -> KeyProviderConfig {
    KeyProviderConfig::Vault {
        address: "https://vault.example:8200".to_owned(),
        token_env: "VAULT_TOKEN".to_owned(),
        mount: "secret".to_owned(),
        path: "aletheia/mek".to_owned(),
        key_field: "mek".to_owned(),
        namespace: None,
        ca_cert: None,
    }
}

fn kms_key() -> KeyProviderConfig {
    KeyProviderConfig::Kms {
        key_id: "alias/aletheia".to_owned(),
        encrypted_data_key: "AAAA".to_owned(),
        region: None,
        endpoint_url: None,
    }
}

fn components(report: &ComplianceReport) -> Vec<Component> {
    report.violations.iter().map(|v| v.component).collect()
}

// ---- policy ----

#[test]
fn default_is_the_default_profile() {
    assert_eq!(CryptoProfile::default(), CryptoProfile::Default);
    assert_eq!(
        AletheiaDBConfig::default().crypto_profile,
        CryptoProfile::Default
    );
}

#[test]
fn cnsa2_permits_exactly_the_cnsa_suite() {
    let p = CryptoProfile::Cnsa2;
    let kx: Vec<_> = ALL_GROUPS
        .into_iter()
        .filter(|g| p.permits_key_exchange(*g))
        .collect();
    assert_eq!(kx, [KeyExchangeGroup::MlKem1024]);

    assert!(p.permits_signature(SignatureScheme::MlDsa87));
    assert!(!p.permits_signature(SignatureScheme::Ed25519));
    assert!(!p.permits_signature(SignatureScheme::Ed25519MlDsa87));

    assert!(!p.permits_digest(DigestAlgorithm::Sha256));
    assert!(p.permits_digest(DigestAlgorithm::Sha384));
    assert!(p.permits_digest(DigestAlgorithm::Sha512));

    assert!(p.permits_aead(AeadAlgorithm::Aes256Gcm));
    assert!(!p.permits_aead(AeadAlgorithm::ChaCha20Poly1305));
    assert!(!p.permits_unencrypted_transport());
}

#[test]
fn default_permits_everything_in_use_today() {
    let p = CryptoProfile::Default;
    assert!(ALL_GROUPS.iter().all(|g| p.permits_key_exchange(*g)));
    assert!(p.permits_signature(SignatureScheme::Ed25519));
    assert!(p.permits_digest(DigestAlgorithm::Sha256));
    assert!(p.permits_aead(AeadAlgorithm::ChaCha20Poly1305));
    assert!(p.permits_unencrypted_transport());
}

#[test]
fn preferred_signature_scheme_is_post_quantum_and_permitted() {
    for p in PROFILES {
        let scheme = p.preferred_signature_scheme();
        assert!(p.permits_signature(scheme));
        assert_ne!(scheme, SignatureScheme::Ed25519);
    }
}

#[test]
fn default_preference_matches_autumn_tls_provider_order() {
    // autumn-web tls_provider::KX_GROUPS (autumn ADR 0056).
    assert_eq!(
        CryptoProfile::Default.key_exchange_preference(),
        [
            KeyExchangeGroup::X25519MlKem768,
            KeyExchangeGroup::MlKem1024,
            KeyExchangeGroup::Secp256r1MlKem768,
            KeyExchangeGroup::X25519,
            KeyExchangeGroup::Secp256r1,
            KeyExchangeGroup::Secp384r1,
        ]
    );
}

#[test]
fn every_preference_is_permitted_and_starts_post_quantum() {
    for p in PROFILES {
        let pref = p.key_exchange_preference();
        assert!(pref.iter().all(|g| p.permits_key_exchange(*g)));
        assert!(pref[0].is_post_quantum());
    }
}

#[test]
fn aws_lc_rs_provider_satisfies_both_profiles() {
    assert_eq!(
        CryptoProfile::Default.select_key_exchange(AWS_LC_RS),
        Ok(CryptoProfile::Default.key_exchange_preference().to_vec())
    );
    assert_eq!(
        CryptoProfile::Cnsa2.select_key_exchange(AWS_LC_RS),
        Ok(vec![KeyExchangeGroup::MlKem1024])
    );
}

#[test]
fn ring_provider_is_refused_by_both_profiles() {
    for p in PROFILES {
        assert_eq!(
            p.select_key_exchange(RING),
            Err(CryptoProfileError::NoPostQuantumKeyExchange { profile: p })
        );
    }
}

#[test]
fn hybrid_only_provider_is_refused_by_cnsa2() {
    let supported = [KeyExchangeGroup::X25519MlKem768, KeyExchangeGroup::X25519];
    assert!(
        CryptoProfile::Default
            .select_key_exchange(&supported)
            .is_ok()
    );
    assert!(
        CryptoProfile::Cnsa2
            .select_key_exchange(&supported)
            .is_err()
    );
}

#[test]
fn empty_provider_is_refused() {
    for p in PROFILES {
        assert!(p.select_key_exchange(&[]).is_err());
    }
}

proptest! {
    /// For any provider: the offer is permitted, supported, in preference
    /// order, and it succeeds exactly when it holds a post-quantum group.
    #[test]
    fn select_key_exchange_invariants(mask in 0u8..64, cnsa in any::<bool>()) {
        let profile = if cnsa { CryptoProfile::Cnsa2 } else { CryptoProfile::Default };
        let supported: Vec<_> = ALL_GROUPS
            .into_iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, g)| g)
            .collect();
        let expected: Vec<_> = profile
            .key_exchange_preference()
            .iter()
            .copied()
            .filter(|g| supported.contains(g))
            .collect();
        match profile.select_key_exchange(&supported) {
            Ok(offer) => {
                prop_assert_eq!(&offer, &expected);
                prop_assert!(offer.iter().all(|g| profile.permits_key_exchange(*g)));
                prop_assert!(offer.iter().any(|g| g.is_post_quantum()));
            }
            Err(_) => prop_assert!(!expected.iter().any(|g| g.is_post_quantum())),
        }
    }
}

// ---- config checks ----

#[test]
fn a_config_with_no_cryptography_complies_with_cnsa2() {
    let report = CryptoProfile::Cnsa2.check_config(&AletheiaDBConfig::default());
    assert!(report.is_compliant(), "{report}");
    assert!(report.into_result().is_ok());
}

#[test]
fn default_profile_accepts_every_component_in_use_today() {
    for key in [env_key(), vault_key(), kms_key()] {
        let mut config = encrypted(Algorithm::ChaCha20Poly1305, key);
        config.chain.enabled = true;
        config.replication = ReplicationConfig {
            listen_addr: Some("127.0.0.1:0".to_owned()),
            ..ReplicationConfig::default()
        };
        let report = CryptoProfile::Default.check_config(&config);
        assert!(report.is_compliant(), "{report}");
    }
}

#[test]
fn cnsa2_flags_chacha_auto_and_hkdf_sha256() {
    // A config built in code keeps HKDF-SHA256 until open resolves the
    // database's KDF, so the check flags it.
    let chacha =
        CryptoProfile::Cnsa2.check_config(&encrypted(Algorithm::ChaCha20Poly1305, env_key()));
    assert_eq!(
        components(&chacha),
        [Component::EncryptionAtRest, Component::EncryptionAtRest]
    );
    assert!(chacha.violations[0].detail.contains("chacha20_poly1305"));
    assert!(chacha.violations[1].detail.contains("HKDF-SHA256"));

    // `auto` runs as AES-256-GCM under cnsa2, so only the KDF is flagged.
    let auto = CryptoProfile::Cnsa2.check_config(&encrypted(Algorithm::Auto, env_key()));
    assert_eq!(components(&auto), [Component::EncryptionAtRest]);
    assert!(auto.violations[0].detail.contains("HKDF-SHA256"));

    // AES-256-GCM is permitted; only the SHA-256 key derivation is left.
    let aes = CryptoProfile::Cnsa2.check_config(&encrypted(Algorithm::Aes256Gcm, env_key()));
    assert_eq!(components(&aes), [Component::EncryptionAtRest]);
    assert!(aes.violations[0].detail.contains("HKDF-SHA256"));
    assert!(aes.violations[0].detail.contains("disable encryption"));

    // With HKDF-SHA384 and AES-256-GCM, cnsa2 encryption is compliant.
    let mut config = encrypted(Algorithm::Aes256Gcm, env_key());
    config.encryption.key_derivation = crate::encryption::KeyDerivationAlgorithm::HkdfSha384;
    assert!(CryptoProfile::Cnsa2.check_config(&config).is_compliant());
    assert!(CryptoProfile::Default.check_config(&config).is_compliant());
}

#[test]
fn cnsa2_flags_remote_key_providers() {
    for (key, needle) in [
        (vault_key(), "X25519MLKEM768"),
        (kms_key(), "X25519MLKEM768"),
    ] {
        let report = CryptoProfile::Cnsa2.check_config(&encrypted(Algorithm::Aes256Gcm, key));
        let provider: Vec<_> = report
            .violations
            .iter()
            .filter(|v| v.component == Component::KeyProvider)
            .collect();
        assert_eq!(provider.len(), 1, "{report}");
        assert!(provider[0].detail.contains(needle), "{report}");
    }
}

#[test]
fn cnsa2_flags_replication_but_not_a_new_chain() {
    // A new chain hashes with SHA-384 under cnsa2 (ADR-0073 Phase 3), so the
    // config check passes it; open checks an existing chain's hash.
    let mut config = AletheiaDBConfig::default();
    config.chain.enabled = true;
    config.replication = ReplicationConfig {
        primary_addr: Some("10.0.0.1:7000".to_owned()),
        ..ReplicationConfig::default()
    };
    let report = CryptoProfile::Cnsa2.check_config(&config);
    assert_eq!(components(&report), [Component::Replication]);
}

#[test]
fn disabled_encryption_is_never_a_violation() {
    let mut config = encrypted(Algorithm::ChaCha20Poly1305, vault_key());
    config.encryption.enabled = false;
    assert!(CryptoProfile::Cnsa2.check_config(&config).is_compliant());
}

#[test]
fn report_message_names_profile_and_each_violation() {
    let config = AletheiaDBConfig {
        replication: ReplicationConfig {
            listen_addr: Some("127.0.0.1:0".to_owned()),
            ..ReplicationConfig::default()
        },
        ..AletheiaDBConfig::default()
    };
    let err = CryptoProfile::Cnsa2
        .check_config(&config)
        .into_result()
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("crypto_profile = \"cnsa2\""), "{msg}");
    assert!(msg.contains("[replication]"), "{msg}");
    assert!(matches!(
        crate::core::error::Error::from(err),
        crate::core::error::Error::FailedPrecondition(_)
    ));
}

#[test]
fn a_single_violation_report() {
    let report = ComplianceReport::single(
        CryptoProfile::Cnsa2,
        Component::ProvenanceChain,
        "the chain uses SHA-256".to_owned(),
    );
    assert!(!report.is_compliant());
    assert!(
        report
            .to_string()
            .contains("[chain] the chain uses SHA-256")
    );
}

// ---- opening a database ----

#[test]
fn open_refuses_a_non_compliant_cnsa2_config() {
    // A private WAL dir: the default one is shared with parallel tests.
    let dir = tempfile::tempdir().unwrap();
    let mut config = AletheiaDBConfig::builder()
        .crypto_profile(CryptoProfile::Cnsa2)
        .build();
    config.wal.wal_dir = dir.path().join("wal");
    config.replication = ReplicationConfig {
        primary_addr: Some("10.0.0.1:7000".to_owned()),
        ..ReplicationConfig::default()
    };
    match crate::AletheiaDB::with_unified_config(config) {
        Err(crate::core::error::Error::FailedPrecondition(msg)) => {
            assert!(msg.contains("replication feed has no TLS"), "{msg}");
        }
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("a cnsa2 database opened with plaintext replication"),
    }
}

#[test]
fn open_refuses_cnsa2_encryption_before_reading_any_key() {
    // The key variable is unset: the profile check must fail first.
    // A private WAL dir: the default one is shared with parallel tests.
    let dir = tempfile::tempdir().unwrap();
    let mut config = encrypted(Algorithm::Aes256Gcm, env_key());
    config.wal.wal_dir = dir.path().join("wal");
    config.crypto_profile = CryptoProfile::Cnsa2;
    match crate::AletheiaDB::with_unified_config(config) {
        Err(crate::core::error::Error::FailedPrecondition(msg)) => {
            assert!(msg.contains("HKDF-SHA256"), "{msg}");
        }
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("a cnsa2 database opened with HKDF-SHA256"),
    }
}

#[test]
fn open_accepts_a_compliant_cnsa2_config() {
    // A private WAL dir: the default one is shared with parallel tests.
    let dir = tempfile::tempdir().unwrap();
    let config = AletheiaDBConfig::builder()
        .wal(
            crate::config::WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .build(),
        )
        .crypto_profile(CryptoProfile::Cnsa2)
        .build();
    if let Err(e) = crate::AletheiaDB::with_unified_config(config) {
        panic!("a compliant cnsa2 config failed to open: {e}");
    }
}

#[cfg(feature = "config-toml")]
#[test]
fn toml_selects_the_profile() {
    let config = AletheiaDBConfig::from_toml_str("crypto_profile = \"cnsa2\"\n").unwrap();
    assert_eq!(config.crypto_profile, CryptoProfile::Cnsa2);
    let config = AletheiaDBConfig::from_toml_str("").unwrap();
    assert_eq!(config.crypto_profile, CryptoProfile::Default);
    assert!(AletheiaDBConfig::from_toml_str("crypto_profile = \"fips\"\n").is_err());
}

#[test]
fn replication_with_tls_complies_with_cnsa2() {
    let mut config = AletheiaDBConfig::default();
    config.replication = ReplicationConfig::builder()
        .primary_addr("10.0.0.1:7000")
        .tls(crate::config::ReplicationTlsConfig::client("/ca.pem"))
        .build();
    assert!(CryptoProfile::Cnsa2.check_config(&config).is_compliant());
}

#[test]
fn component_checks_match_check_config() {
    let config = encrypted(Algorithm::ChaCha20Poly1305, vault_key());
    let whole = CryptoProfile::Cnsa2.check_config(&config);
    let encryption = CryptoProfile::Cnsa2.check_encryption(&config.encryption);
    assert_eq!(whole.violations, encryption.violations);
    let provider = CryptoProfile::Cnsa2.check_key_provider(&vault_key());
    assert_eq!(components(&provider), [Component::KeyProvider]);
    assert!(
        CryptoProfile::Cnsa2
            .check_key_provider(&env_key())
            .is_compliant()
    );
    assert!(
        CryptoProfile::Default
            .check_key_provider(&vault_key())
            .is_compliant()
    );
}

#[test]
fn enable_encryption_is_checked_against_the_profile() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = AletheiaDBConfig::builder()
        .wal(
            crate::config::WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .build(),
        )
        .crypto_profile(CryptoProfile::Cnsa2)
        .build();
    config.encryption.algorithm = Algorithm::ChaCha20Poly1305;
    let mut db = crate::AletheiaDB::with_unified_config(config).unwrap();
    match db.enable_encryption(env_key()) {
        Err(crate::core::error::Error::FailedPrecondition(msg)) => {
            assert!(
                msg.contains("cnsa2") && msg.contains("chacha20_poly1305"),
                "{msg}"
            );
            // The KDF the enable would use is HKDF-SHA384, which cnsa2 permits.
            assert!(!msg.contains("HKDF"), "{msg}");
        }
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("a cnsa2 database enabled ChaCha20-Poly1305 encryption"),
    }
}

/// A durable config under `profile`, encrypted with AES-256-GCM under the
/// key file in `dir`.
fn encrypted_durable(dir: &std::path::Path, profile: CryptoProfile) -> AletheiaDBConfig {
    let key = dir.join("mek.key");
    if !key.exists() {
        crate::encryption::key_provider::FileKeyProvider::generate_key_file(&key).unwrap();
    }
    let mut config = crate::config::durable_config_for_data_dir(dir);
    config.crypto_profile = profile;
    config.encryption = EncryptionConfig {
        enabled: true,
        algorithm: Algorithm::Aes256Gcm,
        key_provider: KeyProviderConfig::File { path: key },
        ..EncryptionConfig::default()
    };
    config
}

fn recorded_kdf(dir: &std::path::Path) -> Option<crate::encryption::KeyDerivationAlgorithm> {
    crate::db::key_derivation_state::read_key_derivation(&dir.join("indexes")).unwrap()
}

#[test]
fn a_new_encrypted_cnsa2_database_derives_with_hkdf_sha384() {
    use crate::encryption::KeyDerivationAlgorithm;
    let dir = tempfile::tempdir().unwrap();
    {
        let db = crate::AletheiaDB::with_unified_config(encrypted_durable(
            dir.path(),
            CryptoProfile::Cnsa2,
        ))
        .unwrap();
        assert_eq!(db.key_derivation, KeyDerivationAlgorithm::HkdfSha384);
        db.create_node("N", crate::PropertyMapBuilder::new().build())
            .unwrap();
        db.persist_indexes().unwrap();
    }
    assert_eq!(
        recorded_kdf(dir.path()),
        Some(KeyDerivationAlgorithm::HkdfSha384)
    );
    // The record wins over the profile: the default profile reads it too.
    for profile in [CryptoProfile::Cnsa2, CryptoProfile::Default] {
        let db =
            crate::AletheiaDB::with_unified_config(encrypted_durable(dir.path(), profile)).unwrap();
        assert_eq!(db.key_derivation, KeyDerivationAlgorithm::HkdfSha384);
        assert_eq!(db.node_count(), 1, "{profile}");
    }
}

#[test]
fn a_new_encrypted_default_database_keeps_hkdf_sha256_and_writes_no_record() {
    let dir = tempfile::tempdir().unwrap();
    let db = crate::AletheiaDB::with_unified_config(encrypted_durable(
        dir.path(),
        CryptoProfile::Default,
    ))
    .unwrap();
    assert_eq!(
        db.key_derivation,
        crate::encryption::KeyDerivationAlgorithm::HkdfSha256
    );
    drop(db);
    assert_eq!(recorded_kdf(dir.path()), None);
}

#[test]
fn cnsa2_refuses_an_existing_hkdf_sha256_database() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = crate::AletheiaDB::with_unified_config(encrypted_durable(
            dir.path(),
            CryptoProfile::Default,
        ))
        .unwrap();
        db.create_node("N", crate::PropertyMapBuilder::new().build())
            .unwrap();
        db.persist_indexes().unwrap();
    }
    match crate::AletheiaDB::with_unified_config(encrypted_durable(
        dir.path(),
        CryptoProfile::Cnsa2,
    )) {
        Err(crate::core::error::Error::FailedPrecondition(msg)) => {
            assert!(msg.contains("HKDF-SHA256"), "{msg}");
            assert!(msg.contains("enable it again"), "{msg}");
        }
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("cnsa2 opened an HKDF-SHA256 database"),
    }
    // The refusal changed nothing: the default profile still opens it.
    let db = crate::AletheiaDB::with_unified_config(encrypted_durable(
        dir.path(),
        CryptoProfile::Default,
    ))
    .unwrap();
    assert_eq!(db.node_count(), 1);
    assert_eq!(recorded_kdf(dir.path()), None);
}

#[test]
fn moving_a_database_to_hkdf_sha384_by_disabling_and_enabling() {
    use crate::encryption::KeyDerivationAlgorithm;
    let dir = tempfile::tempdir().unwrap();
    let key = {
        let config = encrypted_durable(dir.path(), CryptoProfile::Default);
        let key = config.encryption.key_provider.clone();
        let mut db = crate::AletheiaDB::with_unified_config(config).unwrap();
        db.create_node("N", crate::PropertyMapBuilder::new().build())
            .unwrap();
        db.disable_encryption().unwrap();
        key
    };
    {
        // The authority now records encryption off, so this opens plaintext.
        let mut db = crate::AletheiaDB::with_unified_config(encrypted_durable(
            dir.path(),
            CryptoProfile::Cnsa2,
        ))
        .unwrap();
        assert!(!db.wal.is_encrypted());
        db.enable_encryption(key).unwrap();
        assert_eq!(db.key_derivation, KeyDerivationAlgorithm::HkdfSha384);
    }
    assert_eq!(
        recorded_kdf(dir.path()),
        Some(KeyDerivationAlgorithm::HkdfSha384)
    );
    let db =
        crate::AletheiaDB::with_unified_config(encrypted_durable(dir.path(), CryptoProfile::Cnsa2))
            .unwrap();
    assert!(db.wal.is_encrypted());
    assert_eq!(db.node_count(), 1);
}

#[test]
fn key_rotation_is_checked_against_the_profile() {
    let dir = tempfile::tempdir().unwrap();
    let config = AletheiaDBConfig::builder()
        .wal(
            crate::config::WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .build(),
        )
        .crypto_profile(CryptoProfile::Cnsa2)
        .build();
    let db = crate::AletheiaDB::with_unified_config(config).unwrap();
    match db.rotate_index_keys(vault_key()) {
        Err(crate::core::error::Error::FailedPrecondition(msg)) => {
            assert!(msg.contains("encryption.key_provider"), "{msg}");
        }
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("a cnsa2 database rotated to a Vault key"),
    }
}

#[test]
fn digest_ids_and_lengths() {
    for (digest, id, len) in [
        (DigestAlgorithm::Sha256, "sha256", 32),
        (DigestAlgorithm::Sha384, "sha384", 48),
        (DigestAlgorithm::Sha512, "sha512", 64),
    ] {
        assert_eq!(digest.id(), id);
        assert_eq!(digest.to_string(), id);
        assert_eq!(DigestAlgorithm::from_id(id), Some(digest));
        assert_eq!(digest.output_len(), len);
        assert_eq!(digest.digest(&[b"abc"]).len(), len);
    }
    assert_eq!(DigestAlgorithm::from_id("md5"), None);
}

#[test]
fn digest_hashes_the_concatenation() {
    // FIPS 180-2 test vector for "abc".
    assert_eq!(
        crate::core::hex::encode(&DigestAlgorithm::Sha384.digest(&[b"a", b"", b"bc"])),
        "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed\
         8086072ba1e7cc2358baeca134c825a7"
    );
}

#[test]
fn preferred_digest_is_permitted() {
    assert_eq!(
        CryptoProfile::Default.preferred_digest(),
        DigestAlgorithm::Sha256
    );
    assert_eq!(
        CryptoProfile::Cnsa2.preferred_digest(),
        DigestAlgorithm::Sha384
    );
    for profile in [CryptoProfile::Default, CryptoProfile::Cnsa2] {
        assert!(profile.permits_digest(profile.preferred_digest()));
    }
}

#[test]
fn cnsa2_runs_auto_as_aes_256_gcm() {
    for algorithm in [
        Algorithm::Auto,
        Algorithm::Aes256Gcm,
        Algorithm::ChaCha20Poly1305,
    ] {
        assert_eq!(
            CryptoProfile::Default.resolve_encryption_algorithm(algorithm),
            algorithm
        );
    }
    assert_eq!(
        CryptoProfile::Cnsa2.resolve_encryption_algorithm(Algorithm::Auto),
        Algorithm::Aes256Gcm
    );
    // An explicit ChaCha20-Poly1305 is not rewritten: the check refuses it.
    assert_eq!(
        CryptoProfile::Cnsa2.resolve_encryption_algorithm(Algorithm::ChaCha20Poly1305),
        Algorithm::ChaCha20Poly1305
    );
}

#[test]
fn a_cnsa2_database_configured_auto_encrypts_with_aes_256_gcm() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = encrypted_durable(dir.path(), CryptoProfile::Cnsa2);
    config.encryption.algorithm = Algorithm::Auto;
    let db = crate::AletheiaDB::with_unified_config(config).unwrap();
    assert_eq!(db.configured_encryption_algorithm, Algorithm::Aes256Gcm);
    assert_eq!(
        db.encryption_config.as_ref().map(|c| c.algorithm),
        Some(Algorithm::Aes256Gcm)
    );
}
