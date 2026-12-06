use super::*;
use rand::RngCore;

fn test_key() -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0u8; 32]);
    rand::rng().fill_bytes(key.as_mut());
    key
}

#[test]
fn auto_resolves_to_concrete() {
    let resolved = Algorithm::Auto.resolve();
    assert!(
        resolved == Algorithm::Aes256Gcm || resolved == Algorithm::ChaCha20Poly1305,
        "Auto should resolve to AES or ChaCha, got: {resolved:?}"
    );
    // Must not remain Auto
    assert_ne!(resolved, Algorithm::Auto);
}

#[test]
fn explicit_algorithm_stays_unchanged() {
    assert_eq!(Algorithm::Aes256Gcm.resolve(), Algorithm::Aes256Gcm);
    assert_eq!(
        Algorithm::ChaCha20Poly1305.resolve(),
        Algorithm::ChaCha20Poly1305
    );
}

#[test]
fn create_cipher_roundtrips() {
    let key = test_key();
    let plaintext = b"factory test payload";
    let aad = b"test-aad";

    for algo in [Algorithm::Aes256Gcm, Algorithm::ChaCha20Poly1305] {
        let cipher = create_cipher(algo, &key);
        let encrypted = cipher.encrypt(plaintext, aad).unwrap();
        let decrypted = cipher.decrypt(&encrypted, aad).unwrap();
        assert_eq!(decrypted, plaintext, "roundtrip failed for {algo:?}");
    }
}

#[test]
fn algorithm_from_id_known() {
    assert_eq!(algorithm_from_id(1), Some(Algorithm::Aes256Gcm));
    assert_eq!(algorithm_from_id(2), Some(Algorithm::ChaCha20Poly1305));
}

#[test]
fn algorithm_from_id_unknown() {
    assert_eq!(algorithm_from_id(0), None);
    assert_eq!(algorithm_from_id(255), None);
}

#[test]
fn default_is_auto() {
    assert_eq!(Algorithm::default(), Algorithm::Auto);
}
