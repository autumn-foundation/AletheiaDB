//! Unit tests for audit-export internals (Issue #3358).

use super::*;
use crate::AletheiaDB;
use crate::core::NodeId;
use crate::core::property::{PropertyMapBuilder, PropertyValue};

fn key() -> AuditSigningKey {
    AuditSigningKey::from_seed_bytes([11u8; 32])
}

#[test]
fn signing_key_hex_roundtrip() {
    let k = AuditSigningKey::from_seed_hex(&crate::core::hex::encode(&[4u8; 32])).unwrap();
    // Ed25519 (32 bytes) then ML-DSA-87 (2592 bytes), hex.
    assert_eq!(k.public_key().to_hex().len(), 2 * (32 + 2592));
    assert_eq!(k.public_key().ed25519_hex().unwrap().len(), 64);
}

#[test]
fn signing_key_rejects_short_hex() {
    assert!(AuditSigningKey::from_seed_hex("abcd").is_err());
    assert!(AuditSigningKey::from_seed_hex("nothex!!").is_err());
}

#[test]
fn public_key_rejects_bad_hex() {
    assert!(AuditPublicKey::from_hex("00").is_err());
    assert!(AuditPublicKey::from_hex("zz").is_err());
}

#[test]
fn signing_key_debug_hides_secret() {
    let k = AuditSigningKey::from_seed_bytes([0xAB; 32]);
    let dbg = format!("{k:?}");
    assert!(!dbg.contains("abab"), "debug must not leak the seed");
    assert!(dbg.contains("public_key"));
}

#[test]
fn write_to_file_refuses_existing_path() {
    // Issue #3351: create_new(true) refuses to write over a pre-existing file,
    // so an attacker-planted file is never followed/truncated.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key.hex");
    let k = key();
    k.write_to_file(&path).unwrap();
    let err = k.write_to_file(&path).unwrap_err();
    assert!(
        matches!(err, AuditError::Io(_)),
        "second write over an existing path must be refused"
    );
}

#[cfg(unix)]
#[test]
fn write_to_file_refuses_symlink_target() {
    // A symlink planted at the target must not be followed/truncated.
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.txt");
    std::fs::write(&real, b"planted-secret").unwrap();
    let link = dir.path().join("link.hex");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let err = key().write_to_file(&link).unwrap_err();
    assert!(
        matches!(err, AuditError::Io(_)),
        "writing through a symlink must be refused"
    );
    // The pre-existing real file must be untouched.
    assert_eq!(std::fs::read(&real).unwrap(), b"planted-secret");
}

#[test]
fn export_is_deterministic_for_same_content_ordering() {
    // Two exports of the same entity produce identical chains (only the export
    // timestamp/anchor differ, which live in metadata) — the per-version leaves
    // must be identical.
    let db = AletheiaDB::new().unwrap();
    let id = db
        .create_node("Person", PropertyMapBuilder::new().insert("n", "A").build())
        .unwrap();
    let k = key();
    let e1 = db
        .audit_export(AuditScope::node(id), &k, &ExportOptions::new("db"))
        .unwrap();
    let e2 = db
        .audit_export(AuditScope::node(id), &k, &ExportOptions::new("db"))
        .unwrap();
    assert_eq!(e1.chain.leaves, e2.chain.leaves);
}

#[test]
fn nonexistent_single_entity_errors_no_history() {
    let db = AletheiaDB::new().unwrap();
    let missing = NodeId::new(999_999).unwrap();
    let err = db
        .audit_export(AuditScope::node(missing), &key(), &ExportOptions::new("db"))
        .unwrap_err();
    assert!(matches!(err, AuditError::NoHistory(_)));
}

#[test]
fn entity_set_records_missing_as_not_included() {
    let db = AletheiaDB::new().unwrap();
    let present = db
        .create_node("Person", PropertyMapBuilder::new().insert("n", "A").build())
        .unwrap();
    let missing = NodeId::new(888_888).unwrap();
    let export = db
        .audit_export(
            AuditScope::EntitySet(vec![EntityRef::Node(present), EntityRef::Node(missing)]),
            &key(),
            &ExportOptions::new("db"),
        )
        .unwrap();
    assert_eq!(export.entity_count(), 1);
    assert_eq!(export.metadata().scope.not_included.len(), 1);
    assert_eq!(export.metadata().scope.not_included[0].reason, "no_history");
    // Still verifies.
    assert!(export.verify(Some(&key().public_key())).is_ok());
}

#[test]
fn wrong_format_version_is_rejected() {
    let db = AletheiaDB::new().unwrap();
    let id = db
        .create_node("Person", PropertyMapBuilder::new().insert("n", "A").build())
        .unwrap();
    let mut export = db
        .audit_export(AuditScope::node(id), &key(), &ExportOptions::new("db"))
        .unwrap();
    export.format_version = 999;
    let err = export.verify(Some(&key().public_key())).unwrap_err();
    assert!(matches!(err, AuditError::UnsupportedFormat { .. }));
}

#[test]
fn edge_history_is_exportable_with_endpoints() {
    let db = AletheiaDB::new().unwrap();
    let a = db
        .create_node("Person", PropertyMapBuilder::new().insert("n", "A").build())
        .unwrap();
    let b = db
        .create_node("Person", PropertyMapBuilder::new().insert("n", "B").build())
        .unwrap();
    let edge = db
        .create_edge(
            a,
            b,
            "KNOWS",
            PropertyMapBuilder::new().insert("w", 1i64).build(),
        )
        .unwrap();
    let export = db
        .audit_export(AuditScope::edge(edge), &key(), &ExportOptions::new("db"))
        .unwrap();
    assert_eq!(export.entities[0].kind, "edge");
    assert_eq!(export.entities[0].source, Some(a.as_u64()));
    assert_eq!(export.entities[0].target, Some(b.as_u64()));
    assert!(export.verify(Some(&key().public_key())).is_ok());
}

#[test]
fn float_and_vector_values_survive_roundtrip_and_verify() {
    let db = AletheiaDB::new().unwrap();
    let id = db
        .create_node(
            "M",
            PropertyMapBuilder::new()
                .insert("score", 0.3333333333333333f64)
                .insert(
                    "embedding",
                    crate::core::PropertyValue::vector(vec![0.1f32, 0.2, 0.3]),
                )
                .build(),
        )
        .unwrap();
    let export = db
        .audit_export(AuditScope::node(id), &key(), &ExportOptions::new("db"))
        .unwrap();
    let bytes = export.to_json_bytes().unwrap();
    let report = verify_json_bytes(&bytes, Some(&key().public_key())).unwrap();
    assert!(report.passed);
}

#[test]
fn float_token_roundtrip_nan_and_inf() {
    for v in [0.0f64, -0.0, 1.5, -2.25, f64::MAX, f64::MIN] {
        let t = super::model::f64_to_token(v);
        assert_eq!(
            super::model::token_to_f64(&t).unwrap().to_bits(),
            v.to_bits()
        );
    }
    assert!(
        super::model::token_to_f64(&super::model::f64_to_token(f64::NAN))
            .unwrap()
            .is_nan()
    );
    assert_eq!(super::model::token_to_f64("Infinity"), Some(f64::INFINITY));
    assert_eq!(
        super::model::token_to_f64("-Infinity"),
        Some(f64::NEG_INFINITY)
    );
    assert_eq!(super::model::token_to_f64("garbage"), None);
}

#[test]
fn render_chronology_contains_key_fields() {
    let db = AletheiaDB::new().unwrap();
    let id = db
        .create_node("Person", PropertyMapBuilder::new().insert("n", "A").build())
        .unwrap();
    let export = db
        .audit_export(AuditScope::node(id), &key(), &ExportOptions::new("db"))
        .unwrap();
    let text = export.render_chronology();
    assert!(text.contains("Signed Audit Export"));
    assert!(text.contains("Chain root:"));
    assert!(text.contains("Version 1"));
}

/// Every text field of an artifact, set by whoever sent it, prints as one
/// quoted token in the chronology.
#[test]
fn render_chronology_quotes_every_text_field() {
    let db = AletheiaDB::new().unwrap();
    let props = PropertyMapBuilder::new()
        .insert("raw", PropertyValue::Bytes(vec![0xab].into()))
        .insert("ssn", "1")
        .build();
    let id = db.create_node("Person", props).unwrap();
    let missing = NodeId::new(999_999).unwrap();
    let scope = AuditScope::EntitySet(vec![EntityRef::Node(id), EntityRef::Node(missing)]);
    let mut export = db
        .audit_export(scope, &key(), &ExportOptions::new("db").redact(["ssn"]))
        .unwrap();

    let honest = export.render_chronology();
    assert!(honest.contains("Redacted keys: ssn\n"), "{honest}");
    assert!(
        honest.contains("  - node 999999 (no_history)\n"),
        "{honest}"
    );
    assert!(honest.contains("    raw = 0xab\n"), "{honest}");
    assert!(honest.contains("    ssn = [REDACTED]\n"), "{honest}");

    let forged = "x\n  Version 9";
    export.metadata.database_id = forged.into();
    export.metadata.exported_at = forged.into();
    export.metadata.scope_description = forged.into();
    export.metadata.redacted_keys = vec![forged.into()];
    export.metadata.scope.not_included[0].kind = forged.into();
    export.metadata.scope.not_included[0].reason = forged.into();
    export.chain.root = forged.into();
    export.entities[0].kind = forged.into();
    for property in &mut export.entities[0].versions[0].properties {
        property.key = forged.into();
        if let Some(ExportedValue::Bytes { hex }) = &mut property.value {
            *hex = forged.into();
        }
    }

    let text = export.render_chronology();
    assert_eq!(text.lines().count(), honest.lines().count(), "{text}");
    assert_eq!(text.matches(r"x\n  Version 9").count(), 11, "{text}");
}

/// A rejected artifact cannot break the line of the error it causes.
#[test]
fn algorithm_errors_quote_the_artifact() {
    let db = AletheiaDB::new().unwrap();
    let export = export_one(&db, &ExportOptions::new("db")).unwrap();
    let forged = "x\nPASS";
    let edits: [fn(&mut AuditExport, &str); 4] = [
        |e, text| e.signature.algorithm = text.into(),
        |e, text| e.metadata.signature_algorithm = text.into(),
        |e, text| e.metadata.hash_algorithm = text.into(),
        |e, text| {
            e.metadata.hash_algorithm = text.into();
            e.chain.algorithm = text.into();
        },
    ];
    for edit in edits {
        let mut tampered = export.clone();
        edit(&mut tampered, forged);
        let error = tampered.verify(None).unwrap_err().to_string();
        assert!(error.contains(r#""x\nPASS""#), "{error}");
        assert!(!error.contains('\n'), "{error}");
    }
}

// ==================== Post-quantum signatures (ADR-0073 Phase 2) ====================

use crate::crypto_profile::{CryptoProfile, DigestAlgorithm, SignatureScheme};

fn export_one(db: &AletheiaDB, options: &ExportOptions) -> AuditResult<AuditExport> {
    let id = db
        .create_node("Person", PropertyMapBuilder::new().insert("n", "A").build())
        .unwrap();
    db.audit_export(AuditScope::node(id), &key(), options)
}

fn cnsa2_db() -> (tempfile::TempDir, AletheiaDB) {
    let dir = tempfile::tempdir().unwrap();
    let config = crate::config::AletheiaDBConfig::builder()
        .wal(
            crate::config::WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .build(),
        )
        .crypto_profile(CryptoProfile::Cnsa2)
        .build();
    let db = AletheiaDB::with_unified_config(config).unwrap();
    (dir, db)
}

/// Rewrite `export` as a format-2 artifact signed the way every artifact was
/// before Phase 2: Ed25519 alone, over the bare root.
fn as_legacy_ed25519(mut export: AuditExport, seed: [u8; 32]) -> AuditExport {
    use ed25519_dalek::Signer as _;
    export.format_version = LEGACY_ED25519_FORMAT_VERSION;
    export.metadata.signature_algorithm = "ed25519".to_string();
    let (_, root) = canonical::compute_chain(
        crate::crypto_profile::DigestAlgorithm::Sha256,
        &export.metadata,
        &export.entities,
    );
    export.chain.root = canonical::to_hex(&root);
    let signer = ed25519_dalek::SigningKey::from_bytes(&seed);
    export.signature = SignatureBlock {
        algorithm: "ed25519".to_string(),
        public_key: crate::core::hex::encode(signer.verifying_key().as_bytes()),
        signature: crate::core::hex::encode(&signer.sign(&root).to_bytes()),
        signed: signed_description(SignatureScheme::Ed25519),
    };
    export
}

#[test]
fn default_profile_exports_a_composite_signature() {
    let db = AletheiaDB::new().unwrap();
    let export = export_one(&db, &ExportOptions::new("db")).unwrap();
    assert_eq!(export.format_version, AUDIT_FORMAT_VERSION);
    assert_eq!(export.signature.algorithm, "ed25519+ml-dsa-87");
    assert_eq!(export.metadata().signature_algorithm, "ed25519+ml-dsa-87");
    assert_eq!(export.signature.public_key, key().public_key().to_hex());
    let report = export.verify(Some(&key().public_key())).unwrap();
    assert!(report.trusted_key);
    assert_eq!(report.signature_scheme, SignatureScheme::Ed25519MlDsa87);
    assert!(report.summary().contains("scheme=ed25519+ml-dsa-87"));
    // The JSON round trip verifies too.
    let bytes = export.to_json_bytes().unwrap();
    verify_json_bytes(&bytes, Some(&key().public_key())).unwrap();
}

#[test]
fn cnsa2_profile_exports_ml_dsa_only() {
    let (_dir, db) = cnsa2_db();
    let export = export_one(&db, &ExportOptions::new("db")).unwrap();
    assert_eq!(export.signature.algorithm, "ml-dsa-87");
    let embedded = export.embedded_public_key().unwrap();
    assert_eq!(embedded.scheme(), SignatureScheme::MlDsa87);
    assert!(embedded.ed25519_hex().is_none());
    let report = export
        .verify_for_profile(Some(&key().public_key()), CryptoProfile::Cnsa2)
        .unwrap();
    assert_eq!(report.signature_scheme, SignatureScheme::MlDsa87);
    assert_eq!(report.hash_digest, DigestAlgorithm::Sha384);
    assert_eq!(export.chain.algorithm, HASH_ALGORITHM_SHA384);
    assert_eq!(export.metadata().hash_algorithm, HASH_ALGORITHM_SHA384);
    assert_eq!(export.chain.root.len(), 96);
    assert!(export.chain.leaves.iter().all(|leaf| leaf.len() == 96));
    assert!(
        report.summary().contains("hash=sha384"),
        "{}",
        report.summary()
    );
}

#[test]
fn cnsa2_refuses_a_composite_scheme_at_export() {
    let (_dir, db) = cnsa2_db();
    let options = ExportOptions::new("db").signature_scheme(SignatureScheme::Ed25519MlDsa87);
    let err = export_one(&db, &options).unwrap_err();
    assert!(
        matches!(
            err,
            AuditError::SchemeNotPermitted {
                scheme: SignatureScheme::Ed25519MlDsa87,
                profile: CryptoProfile::Cnsa2
            }
        ),
        "{err}"
    );
}

#[test]
fn ed25519_alone_is_refused_at_export() {
    let db = AletheiaDB::new().unwrap();
    let options = ExportOptions::new("db").signature_scheme(SignatureScheme::Ed25519);
    let err = export_one(&db, &options).unwrap_err();
    assert!(matches!(err, AuditError::InvalidKey(_)), "{err}");
}

#[test]
fn an_explicit_ml_dsa_scheme_is_honoured_under_default() {
    let db = AletheiaDB::new().unwrap();
    let options = ExportOptions::new("db").signature_scheme(SignatureScheme::MlDsa87);
    let export = export_one(&db, &options).unwrap();
    assert_eq!(export.signature.algorithm, "ml-dsa-87");
    export.verify(Some(&key().public_key())).unwrap();
}

#[test]
fn a_cnsa2_verifier_refuses_composite_and_legacy_artifacts() {
    let db = AletheiaDB::new().unwrap();
    let composite = export_one(&db, &ExportOptions::new("db")).unwrap();
    let err = composite
        .verify_for_profile(None, CryptoProfile::Cnsa2)
        .unwrap_err();
    assert!(
        matches!(err, AuditError::SchemeNotPermitted { .. }),
        "{err}"
    );
    let legacy = as_legacy_ed25519(composite.clone(), [11u8; 32]);
    let err = legacy
        .verify_for_profile(None, CryptoProfile::Cnsa2)
        .unwrap_err();
    assert!(
        matches!(err, AuditError::SchemeNotPermitted { .. }),
        "{err}"
    );
    // The default verifier takes both.
    composite
        .verify_for_profile(None, CryptoProfile::Default)
        .unwrap();
    legacy
        .verify_for_profile(None, CryptoProfile::Default)
        .unwrap();
}

#[test]
fn a_format_2_ed25519_artifact_still_verifies() {
    let db = AletheiaDB::new().unwrap();
    let legacy = as_legacy_ed25519(
        export_one(&db, &ExportOptions::new("db")).unwrap(),
        [11u8; 32],
    );
    let old_key = key()
        .public_key()
        .for_scheme(SignatureScheme::Ed25519)
        .unwrap();
    let report = legacy.verify(Some(&old_key)).unwrap();
    assert_eq!(report.signature_scheme, SignatureScheme::Ed25519);
    assert!(report.trusted_key);
}

#[test]
fn a_trusted_composite_key_refuses_a_stripped_artifact() {
    // An attacker with a quantum computer forges Ed25519 and rewrites a
    // composite artifact as a format-2 Ed25519 one. An auditor who pins the
    // composite key must refuse it.
    let db = AletheiaDB::new().unwrap();
    let stripped = as_legacy_ed25519(
        export_one(&db, &ExportOptions::new("db")).unwrap(),
        [11u8; 32],
    );
    let err = stripped.verify(Some(&key().public_key())).unwrap_err();
    assert!(matches!(err, AuditError::KeyMismatch), "{err}");
}

#[test]
fn a_pre_phase_2_trusted_key_anchors_a_composite_artifact() {
    let db = AletheiaDB::new().unwrap();
    let export = export_one(&db, &ExportOptions::new("db")).unwrap();
    let old_key = key()
        .public_key()
        .for_scheme(SignatureScheme::Ed25519)
        .unwrap();
    assert!(export.verify(Some(&old_key)).unwrap().trusted_key);
}

#[test]
fn an_ed25519_signature_in_a_format_3_artifact_is_refused() {
    let db = AletheiaDB::new().unwrap();
    let mut legacy = as_legacy_ed25519(
        export_one(&db, &ExportOptions::new("db")).unwrap(),
        [11u8; 32],
    );
    legacy.format_version = AUDIT_FORMAT_VERSION;
    let err = legacy.verify(None).unwrap_err();
    assert!(matches!(err, AuditError::ContentTampered(_)), "{err}");
}

#[test]
fn relabelling_the_scheme_breaks_verification() {
    let db = AletheiaDB::new().unwrap();
    let export = export_one(&db, &ExportOptions::new("db")).unwrap();

    // Signature block relabelled, metadata left alone.
    let mut relabelled = export.clone();
    relabelled.signature.algorithm = "ml-dsa-87".to_string();
    assert!(relabelled.verify(None).is_err());

    // Both relabelled, ML-DSA-87 part kept: the metadata is in the root.
    let mut downgraded = export.clone();
    downgraded.signature.algorithm = "ml-dsa-87".to_string();
    downgraded.metadata.signature_algorithm = "ml-dsa-87".to_string();
    downgraded.signature.signed = signed_description(SignatureScheme::MlDsa87);
    let sig = crate::core::hex::decode(&export.signature.signature).unwrap();
    downgraded.signature.signature = crate::core::hex::encode(&sig[ED25519_SIGNATURE_LEN..]);
    downgraded.signature.public_key = key()
        .public_key()
        .for_scheme(SignatureScheme::MlDsa87)
        .unwrap()
        .to_hex();
    let err = downgraded.verify(None).unwrap_err();
    assert!(matches!(err, AuditError::ChainRootMismatch), "{err}");
}

#[test]
fn an_embedded_key_that_does_not_match_the_scheme_is_refused() {
    let db = AletheiaDB::new().unwrap();
    let mut export = export_one(&db, &ExportOptions::new("db")).unwrap();
    export.signature.public_key = key()
        .public_key()
        .for_scheme(SignatureScheme::MlDsa87)
        .unwrap()
        .to_hex();
    let err = export.verify(None).unwrap_err();
    assert!(matches!(err, AuditError::ContentTampered(_)), "{err}");
}

#[test]
fn a_tampered_ml_dsa_signature_is_refused() {
    let db = AletheiaDB::new().unwrap();
    let mut export = export_one(&db, &ExportOptions::new("db")).unwrap();
    let mut sig = crate::core::hex::decode(&export.signature.signature).unwrap();
    let last = sig.len() - 1;
    sig[last] ^= 1;
    export.signature.signature = crate::core::hex::encode(&sig);
    let err = export.verify(None).unwrap_err();
    assert!(matches!(err, AuditError::SignatureInvalid(_)), "{err}");
}

#[test]
fn a_different_signers_key_is_a_mismatch() {
    let db = AletheiaDB::new().unwrap();
    let export = export_one(&db, &ExportOptions::new("db")).unwrap();
    let other = AuditSigningKey::from_seed_bytes([99u8; 32]).public_key();
    let err = export.verify(Some(&other)).unwrap_err();
    assert!(matches!(err, AuditError::KeyMismatch), "{err}");
}

#[test]
fn verify_json_bytes_for_profile_applies_the_profile() {
    let db = AletheiaDB::new().unwrap();
    let bytes = export_one(&db, &ExportOptions::new("db"))
        .unwrap()
        .to_json_bytes()
        .unwrap();
    assert!(verify_json_bytes_for_profile(&bytes, None, CryptoProfile::Default).is_ok());
    assert!(verify_json_bytes_for_profile(&bytes, None, CryptoProfile::Cnsa2).is_err());
}

#[test]
fn default_profile_keeps_a_sha256_chain() {
    let db = AletheiaDB::new().unwrap();
    let export = export_one(&db, &ExportOptions::new("db")).unwrap();
    assert_eq!(export.chain.algorithm, HASH_ALGORITHM);
    assert_eq!(export.chain.root.len(), 64);
    let report = export.verify(None).unwrap();
    assert_eq!(report.hash_digest, DigestAlgorithm::Sha256);
}

#[test]
fn a_cnsa2_verifier_refuses_a_sha256_chain() {
    // ML-DSA-87 alone, but over a SHA-256 chain: the scheme passes, the
    // digest does not.
    let db = AletheiaDB::new().unwrap();
    let options = ExportOptions::new("db").signature_scheme(SignatureScheme::MlDsa87);
    let export = export_one(&db, &options).unwrap();
    export.verify(None).unwrap();
    let err = export
        .verify_for_profile(None, CryptoProfile::Cnsa2)
        .unwrap_err();
    assert!(
        matches!(
            err,
            AuditError::DigestNotPermitted {
                digest: DigestAlgorithm::Sha256,
                profile: CryptoProfile::Cnsa2
            }
        ),
        "{err}"
    );
}

#[test]
fn relabelling_the_chain_algorithm_breaks_verification() {
    let (_dir, db) = cnsa2_db();
    let export = export_one(&db, &ExportOptions::new("db")).unwrap();

    // The chain label alone: it no longer matches the signed metadata.
    let mut relabelled = export.clone();
    relabelled.chain.algorithm = HASH_ALGORITHM.to_string();
    assert!(matches!(
        relabelled.verify(None).unwrap_err(),
        AuditError::ContentTampered(_)
    ));

    // Both labels: the metadata is folded into the root and the hashes are
    // the wrong length, so it fails.
    relabelled.metadata.hash_algorithm = HASH_ALGORITHM.to_string();
    assert!(relabelled.verify(None).is_err());

    // An unknown algorithm is refused.
    let mut unknown = export;
    unknown.chain.algorithm = "sha512-linked-v1".to_string();
    unknown.metadata.hash_algorithm = "sha512-linked-v1".to_string();
    assert!(matches!(
        unknown.verify(None).unwrap_err(),
        AuditError::ContentTampered(_)
    ));
}

#[test]
fn a_format_2_artifact_must_use_a_sha256_chain() {
    let (_dir, db) = cnsa2_db();
    let mut export = export_one(&db, &ExportOptions::new("db")).unwrap();
    export.format_version = LEGACY_ED25519_FORMAT_VERSION;
    assert!(matches!(
        export.chain_digest().unwrap_err(),
        AuditError::ContentTampered(_)
    ));
}

#[test]
fn hash_algorithm_ids_round_trip() {
    for digest in [DigestAlgorithm::Sha256, DigestAlgorithm::Sha384] {
        let id = hash_algorithm_id(digest).unwrap();
        assert_eq!(hash_algorithm_digest(id), Some(digest));
    }
    assert_eq!(hash_algorithm_id(DigestAlgorithm::Sha512), None);
    assert_eq!(hash_algorithm_digest("sha512-linked-v1"), None);
}
