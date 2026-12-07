//! Signature-scheme tests for audit keys (ADR-0073 Phase 2).

use super::*;

const ROOT: [u8; 32] = [7u8; 32];

fn key() -> AuditSigningKey {
    AuditSigningKey::from_seed_bytes([3u8; 32])
}

/// An Ed25519 signature over the bare root, as every artifact before Phase 2.
fn legacy_signature(seed: [u8; 32], root: &[u8; 32]) -> Vec<u8> {
    use ed25519_dalek::Signer as _;
    SigningKey::from_bytes(&seed).sign(root).to_bytes().to_vec()
}

#[test]
fn composite_signature_round_trips() {
    let k = key();
    let sig = k.sign_root(SignatureScheme::Ed25519MlDsa87, &ROOT).unwrap();
    assert_eq!(sig.len(), ED25519_SIGNATURE_LEN + ML_DSA_87_SIGNATURE_LEN);
    let public = k.public_key();
    public
        .verify_root(SignatureScheme::Ed25519MlDsa87, &ROOT, &sig)
        .unwrap();
}

#[test]
fn ml_dsa_signature_round_trips() {
    let k = key();
    let sig = k.sign_root(SignatureScheme::MlDsa87, &ROOT).unwrap();
    assert_eq!(sig.len(), ML_DSA_87_SIGNATURE_LEN);
    let public = k.public_key().for_scheme(SignatureScheme::MlDsa87).unwrap();
    assert_eq!(public.scheme(), SignatureScheme::MlDsa87);
    public
        .verify_root(SignatureScheme::MlDsa87, &ROOT, &sig)
        .unwrap();
}

#[test]
fn ed25519_alone_is_verify_only() {
    let err = key()
        .sign_root(SignatureScheme::Ed25519, &ROOT)
        .unwrap_err();
    assert!(matches!(err, AuditError::InvalidKey(_)), "{err}");
}

#[test]
fn a_pre_phase_2_signature_still_verifies() {
    let seed = [3u8; 32];
    let sig = legacy_signature(seed, &ROOT);
    let public = key()
        .public_key()
        .for_scheme(SignatureScheme::Ed25519)
        .unwrap();
    public
        .verify_root(SignatureScheme::Ed25519, &ROOT, &sig)
        .unwrap();
}

#[test]
fn every_part_of_a_composite_signature_must_verify() {
    let k = key();
    let public = k.public_key();
    let sig = k.sign_root(SignatureScheme::Ed25519MlDsa87, &ROOT).unwrap();
    for index in [0, ED25519_SIGNATURE_LEN + 10] {
        let mut bad = sig.clone();
        bad[index] ^= 1;
        assert!(
            public
                .verify_root(SignatureScheme::Ed25519MlDsa87, &ROOT, &bad)
                .is_err(),
            "a flipped byte at {index} verified"
        );
    }
    let mut other_root = ROOT;
    other_root[0] ^= 1;
    assert!(
        public
            .verify_root(SignatureScheme::Ed25519MlDsa87, &other_root, &sig)
            .is_err()
    );
}

#[test]
fn a_stripped_composite_signature_does_not_verify_alone() {
    let k = key();
    let public = k.public_key();
    let sig = k.sign_root(SignatureScheme::Ed25519MlDsa87, &ROOT).unwrap();
    let (ed_part, ml_part) = sig.split_at(ED25519_SIGNATURE_LEN);
    // The Ed25519 part signed the domain-tagged message, not the bare root.
    assert!(
        public
            .verify_root(SignatureScheme::Ed25519, &ROOT, ed_part)
            .is_err()
    );
    // The ML-DSA-87 part signed the composite id, not the ml-dsa-87 id.
    assert!(
        public
            .verify_root(SignatureScheme::MlDsa87, &ROOT, ml_part)
            .is_err()
    );
}

#[test]
fn a_wrong_length_signature_is_refused() {
    let k = key();
    let sig = k.sign_root(SignatureScheme::MlDsa87, &ROOT).unwrap();
    let err = k
        .public_key()
        .verify_root(SignatureScheme::Ed25519MlDsa87, &ROOT, &sig)
        .unwrap_err();
    assert!(matches!(err, AuditError::SignatureInvalid(_)), "{err}");
}

#[test]
fn a_key_without_the_scheme_part_refuses_to_verify() {
    let k = key();
    let sig = k.sign_root(SignatureScheme::Ed25519MlDsa87, &ROOT).unwrap();
    let ed_only = k.public_key().for_scheme(SignatureScheme::Ed25519).unwrap();
    assert!(
        ed_only
            .verify_root(SignatureScheme::Ed25519MlDsa87, &ROOT, &sig)
            .is_err()
    );
    let ml_only = k.public_key().for_scheme(SignatureScheme::MlDsa87).unwrap();
    assert!(
        ml_only
            .verify_root(SignatureScheme::Ed25519MlDsa87, &ROOT, &sig)
            .is_err()
    );
    assert!(ml_only.for_scheme(SignatureScheme::Ed25519).is_err());
    assert!(ed_only.for_scheme(SignatureScheme::MlDsa87).is_err());
}

#[test]
fn the_seed_keeps_its_ed25519_key_and_derives_a_stable_ml_dsa_key() {
    let seed = [3u8; 32];
    let expected_ed25519 = hex::encode(SigningKey::from_bytes(&seed).verifying_key().as_bytes());
    let a = AuditSigningKey::from_seed_bytes(seed).public_key();
    let b = AuditSigningKey::from_seed_bytes(seed).public_key();
    assert_eq!(a.ed25519_hex(), Some(expected_ed25519));
    assert!(a.has_ml_dsa());
    assert_eq!(a, b, "the ML-DSA-87 key is derived deterministically");
    let other = AuditSigningKey::from_seed_bytes([4u8; 32]).public_key();
    assert_ne!(a.to_hex(), other.to_hex());
}

#[test]
fn public_key_hex_round_trips_for_every_form() {
    let full = key().public_key();
    for scheme in SignatureScheme::ALL {
        let part = full.for_scheme(scheme).unwrap();
        let expected_len = match scheme {
            SignatureScheme::Ed25519 => ED25519_PUBLIC_KEY_LEN,
            SignatureScheme::MlDsa87 => ML_DSA_87_PUBLIC_KEY_LEN,
            SignatureScheme::Ed25519MlDsa87 => ED25519_PUBLIC_KEY_LEN + ML_DSA_87_PUBLIC_KEY_LEN,
        };
        assert_eq!(part.to_hex().len(), expected_len * 2, "{scheme}");
        let parsed = AuditPublicKey::from_hex(&part.to_hex()).unwrap();
        assert_eq!(parsed, part);
        assert_eq!(parsed.scheme(), scheme);
    }
}

#[test]
fn public_key_rejects_a_length_that_matches_no_form() {
    let err = AuditPublicKey::from_hex(&"00".repeat(33)).unwrap_err();
    assert!(matches!(err, AuditError::InvalidPublicKey(_)), "{err}");
}

#[test]
fn anchoring_requires_every_trusted_part() {
    let full = key().public_key();
    let ed_only = full.for_scheme(SignatureScheme::Ed25519).unwrap();
    let ml_only = full.for_scheme(SignatureScheme::MlDsa87).unwrap();
    // A trusted Ed25519 key from before Phase 2 anchors a composite artifact.
    assert!(ed_only.anchors(&full));
    assert!(ml_only.anchors(&full));
    assert!(full.anchors(&full));
    // A trusted composite key refuses an artifact without the ML-DSA-87
    // part, and anchors an ML-DSA-87-only (cnsa2) artifact.
    assert!(!full.anchors(&ed_only));
    assert!(full.anchors(&ml_only));
    // A trusted ML-DSA-87 key never anchors an Ed25519-only artifact, and an
    // Ed25519-only key never anchors an ML-DSA-87-only one.
    assert!(!ml_only.anchors(&ed_only));
    assert!(!ed_only.anchors(&ml_only));
    // A different signer never anchors, even with one matching part.
    let other = AuditSigningKey::from_seed_bytes([9u8; 32]).public_key();
    assert!(!other.anchors(&full));
    let mixed = AuditPublicKey::from_hex(&format!(
        "{}{}",
        other.ed25519_hex().unwrap(),
        &ml_only.to_hex()
    ))
    .unwrap();
    assert!(!mixed.anchors(&full), "the Ed25519 part differs");
    assert!(
        !other
            .for_scheme(SignatureScheme::Ed25519)
            .unwrap()
            .anchors(&full)
    );
}

#[test]
fn signature_lengths_identify_schemes() {
    for scheme in SignatureScheme::ALL {
        assert_eq!(
            scheme_for_signature_len(signature_len(scheme)),
            Some(scheme)
        );
    }
    assert_eq!(scheme_for_signature_len(65), None);
}

#[test]
fn signed_messages_differ_per_scheme() {
    let messages: Vec<_> = SignatureScheme::ALL
        .into_iter()
        .map(|scheme| signed_message(scheme, &ROOT))
        .collect();
    assert_eq!(messages[0], ROOT.to_vec());
    assert_ne!(messages[1], messages[2]);
    assert!(messages[1].ends_with(&ROOT));
}

#[test]
fn debug_prints_no_secret() {
    let k = AuditSigningKey::from_seed_bytes([0xAB; 32]);
    let rendered = format!("{k:?}");
    assert!(!rendered.contains("abab"), "{rendered}");
    assert!(rendered.contains("ml_dsa_87: true"), "{rendered}");
    let public = format!("{:?}", k.public_key());
    assert!(public.contains("ml_dsa_87: true"), "{public}");
}
