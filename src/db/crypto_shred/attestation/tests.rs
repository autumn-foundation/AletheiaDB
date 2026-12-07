//! Erasure-attestation signature tests (ADR-0073 Phase 2).

use super::*;

fn key() -> AuditSigningKey {
    AuditSigningKey::from_seed_bytes([5u8; 32])
}

fn sign(scheme: SignatureScheme) -> ErasureAttestation {
    ErasureAttestation::sign(&key(), scheme, "subject-1", 3, 1_700_000_000_000_000).unwrap()
}

/// An attestation record exactly as written before Phase 2: Ed25519 over the
/// bare canonical root, a 32-byte public key.
fn legacy_record() -> AttestationRecord {
    use ed25519_dalek::Signer as _;
    let seed = [5u8; 32];
    let signer = ed25519_dalek::SigningKey::from_bytes(&seed);
    let root = canonical_root(
        SignatureScheme::Ed25519,
        "subject-1",
        3,
        1_700_000_000_000_000,
    );
    AttestationRecord {
        subject_id: "subject-1".to_string(),
        entity_count: 3,
        timestamp_micros: 1_700_000_000_000_000,
        signature: signer.sign(&root).to_bytes().to_vec(),
        signer_public_key_hex: crate::core::hex::encode(signer.verifying_key().as_bytes()),
    }
}

#[test]
fn composite_and_ml_dsa_attestations_verify() {
    for scheme in [SignatureScheme::Ed25519MlDsa87, SignatureScheme::MlDsa87] {
        let attestation = sign(scheme);
        assert_eq!(attestation.scheme, scheme);
        assert_eq!(attestation.signer_public_key.scheme(), scheme);
        assert_eq!(
            attestation.signature.len(),
            crate::audit::signature_len(scheme)
        );
        assert!(attestation.verify(), "{scheme}");
    }
}

#[test]
fn ed25519_alone_can_not_sign_an_attestation() {
    let err = ErasureAttestation::sign(&key(), SignatureScheme::Ed25519, "s", 1, 1).unwrap_err();
    assert!(matches!(err, CryptoShredError::Crypto(_)), "{err}");
}

#[test]
fn records_round_trip_and_keep_their_scheme() {
    for scheme in [SignatureScheme::Ed25519MlDsa87, SignatureScheme::MlDsa87] {
        let attestation = sign(scheme);
        let restored = ErasureAttestation::from_record(&attestation.to_record()).unwrap();
        assert_eq!(restored.scheme, scheme);
        assert_eq!(restored.signature, attestation.signature);
        assert_eq!(restored.signer_public_key, attestation.signer_public_key);
        assert!(restored.verify());
    }
}

#[test]
fn a_pre_phase_2_record_still_verifies() {
    let restored = ErasureAttestation::from_record(&legacy_record()).unwrap();
    assert_eq!(restored.scheme, SignatureScheme::Ed25519);
    assert!(restored.verify());
}

#[test]
fn tampered_fields_or_signatures_fail() {
    let mut attestation = sign(SignatureScheme::Ed25519MlDsa87);
    attestation.entity_count += 1;
    assert!(!attestation.verify());

    let mut attestation = sign(SignatureScheme::Ed25519MlDsa87);
    let last = attestation.signature.len() - 1;
    attestation.signature[last] ^= 1;
    assert!(!attestation.verify());
}

#[test]
fn a_stripped_composite_attestation_fails() {
    let mut attestation = sign(SignatureScheme::Ed25519MlDsa87);
    attestation
        .signature
        .truncate(crate::audit::ED25519_SIGNATURE_LEN);
    attestation.scheme = SignatureScheme::Ed25519;
    attestation.signer_public_key = attestation
        .signer_public_key
        .for_scheme(SignatureScheme::Ed25519)
        .unwrap();
    assert!(
        !attestation.verify(),
        "the Ed25519 part signed a tagged message"
    );
}

#[test]
fn a_key_that_does_not_match_the_scheme_fails() {
    let mut attestation = sign(SignatureScheme::MlDsa87);
    attestation.signer_public_key = key().public_key();
    assert!(!attestation.verify());
}

#[test]
fn a_record_with_an_unknown_signature_length_is_corrupt() {
    let mut record = legacy_record();
    record.signature.push(0);
    let err = ErasureAttestation::from_record(&record).unwrap_err();
    assert!(matches!(err, CryptoShredError::KeyringCorrupt(_)), "{err}");
}

#[test]
fn the_cnsa2_scheme_signs_a_sha384_root() {
    assert_eq!(
        root_digest(SignatureScheme::MlDsa87),
        DigestAlgorithm::Sha384
    );
    assert_eq!(
        root_digest(SignatureScheme::Ed25519MlDsa87),
        DigestAlgorithm::Sha256
    );
    assert_eq!(
        root_digest(SignatureScheme::Ed25519),
        DigestAlgorithm::Sha256
    );
    let root = canonical_root(SignatureScheme::MlDsa87, "subject-1", 3, 1);
    assert_eq!(root.len(), 48);

    // A signature over the SHA-256 root does not verify as an ml-dsa-87
    // attestation, so the two digests can't be swapped.
    let mut attestation = sign(SignatureScheme::MlDsa87);
    let sha256_root = canonical_root(
        SignatureScheme::Ed25519MlDsa87,
        &attestation.subject_id,
        attestation.entity_count,
        attestation.timestamp_micros,
    );
    attestation.signature = key()
        .sign_root(SignatureScheme::MlDsa87, &sha256_root)
        .unwrap();
    assert!(!attestation.verify());
}
