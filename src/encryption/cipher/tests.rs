use super::*;

fn test_key() -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0u8; 32]);
    rand::rng().fill_bytes(key.as_mut());
    key
}

// ── AES-256-GCM ──

/// Issue #488 P2.1: the retired-cipher key schedule is zeroized on drop.
/// There is no public API to observe the wipe, so this test's real job is to
/// keep the `zeroize` code path COMPILED IN: it constructs and drops both
/// AEAD ciphers, which only links when `aes-gcm`'s `zeroize` feature (and
/// ChaCha's unconditional zeroize) are present. A regression that dropped
/// the feature from `Cargo.toml` would not fail here, but the accompanying
/// `Cargo.toml` note and this smoke test document the requirement.
#[test]
fn ciphers_construct_and_drop_with_zeroize_compiled_in() {
    let key = test_key();
    {
        let c = Aes256GcmCipher::new(&key);
        let _ = c.encrypt(b"x", b"aad").unwrap();
    } // AES key schedule zeroized here.
    {
        let c = ChaCha20Poly1305Cipher::new(&key);
        let _ = c.encrypt(b"x", b"aad").unwrap();
    } // ChaCha key schedule zeroized here.
}

#[test]
fn aes256gcm_roundtrip() {
    let key = test_key();
    let cipher = Aes256GcmCipher::new(&key);
    let plaintext = b"Hello, AletheiaDB!";
    let aad = b"test-context";

    let encrypted = cipher.encrypt(plaintext, aad).unwrap();
    let decrypted = cipher.decrypt(&encrypted, aad).unwrap();

    assert_eq!(decrypted, plaintext);
}

#[test]
fn aes256gcm_overhead() {
    let key = test_key();
    let cipher = Aes256GcmCipher::new(&key);
    assert_eq!(cipher.overhead(), 28);
}

#[test]
fn aes256gcm_output_size() {
    let key = test_key();
    let cipher = Aes256GcmCipher::new(&key);
    let plaintext = b"short";

    let encrypted = cipher.encrypt(plaintext, &[]).unwrap();
    assert_eq!(encrypted.len(), plaintext.len() + cipher.overhead());
}

#[test]
fn aes256gcm_different_nonces() {
    let key = test_key();
    let cipher = Aes256GcmCipher::new(&key);
    let plaintext = b"same data twice";

    let enc1 = cipher.encrypt(plaintext, &[]).unwrap();
    let enc2 = cipher.encrypt(plaintext, &[]).unwrap();

    // Different nonces -> different ciphertext
    assert_ne!(enc1, enc2);
    // But both decrypt to same plaintext
    assert_eq!(cipher.decrypt(&enc1, &[]).unwrap(), plaintext);
    assert_eq!(cipher.decrypt(&enc2, &[]).unwrap(), plaintext);
}

#[test]
fn aes256gcm_wrong_aad_fails() {
    let key = test_key();
    let cipher = Aes256GcmCipher::new(&key);
    let encrypted = cipher.encrypt(b"secret", b"correct-aad").unwrap();

    let result = cipher.decrypt(&encrypted, b"wrong-aad");
    assert!(result.is_err());
}

#[test]
fn aes256gcm_wrong_key_fails() {
    let key1 = test_key();
    let key2 = test_key();
    let c1 = Aes256GcmCipher::new(&key1);
    let c2 = Aes256GcmCipher::new(&key2);

    let encrypted = c1.encrypt(b"data", &[]).unwrap();
    let result = c2.decrypt(&encrypted, &[]);
    assert!(result.is_err());
}

#[test]
fn aes256gcm_tampered_ciphertext_fails() {
    let key = test_key();
    let cipher = Aes256GcmCipher::new(&key);
    let mut encrypted = cipher.encrypt(b"important", &[]).unwrap();

    // Flip a byte in the ciphertext portion
    let mid = AES_NONCE_SIZE + 2;
    encrypted[mid] ^= 0xFF;

    let result = cipher.decrypt(&encrypted, &[]);
    assert!(result.is_err());
}

#[test]
fn aes256gcm_too_short_ciphertext() {
    let key = test_key();
    let cipher = Aes256GcmCipher::new(&key);

    let result = cipher.decrypt(&[0u8; 10], &[]);
    assert!(matches!(
        result,
        Err(EncryptionError::InvalidCiphertext {
            expected: 28,
            actual: 10
        })
    ));
}

#[test]
fn aes256gcm_empty_plaintext() {
    let key = test_key();
    let cipher = Aes256GcmCipher::new(&key);

    let encrypted = cipher.encrypt(&[], &[]).unwrap();
    assert_eq!(encrypted.len(), cipher.overhead());

    let decrypted = cipher.decrypt(&encrypted, &[]).unwrap();
    assert!(decrypted.is_empty());
}

#[test]
fn aes256gcm_large_payload() {
    let key = test_key();
    let cipher = Aes256GcmCipher::new(&key);
    let plaintext = vec![0xABu8; 1_000_000]; // 1MB

    let encrypted = cipher.encrypt(&plaintext, &[]).unwrap();
    let decrypted = cipher.decrypt(&encrypted, &[]).unwrap();
    assert_eq!(decrypted, plaintext);
}

#[test]
fn aes256gcm_algorithm_id() {
    let key = test_key();
    let cipher = Aes256GcmCipher::new(&key);
    assert_eq!(cipher.algorithm_id(), 1);
    assert_eq!(cipher.algorithm_name(), "AES-256-GCM");
}

// ── ChaCha20-Poly1305 ──

#[test]
fn chacha20_roundtrip() {
    let key = test_key();
    let cipher = ChaCha20Poly1305Cipher::new(&key);
    let plaintext = b"Hello, ChaCha!";

    let encrypted = cipher.encrypt(plaintext, &[]).unwrap();
    let decrypted = cipher.decrypt(&encrypted, &[]).unwrap();
    assert_eq!(decrypted, plaintext);
}

#[test]
fn chacha20_with_aad() {
    let key = test_key();
    let cipher = ChaCha20Poly1305Cipher::new(&key);
    let plaintext = b"authenticated data";
    let aad = b"metadata";

    let encrypted = cipher.encrypt(plaintext, aad).unwrap();
    let decrypted = cipher.decrypt(&encrypted, aad).unwrap();
    assert_eq!(decrypted, plaintext);

    // Wrong AAD fails
    assert!(cipher.decrypt(&encrypted, b"wrong").is_err());
}

#[test]
fn chacha20_algorithm_id() {
    let key = test_key();
    let cipher = ChaCha20Poly1305Cipher::new(&key);
    assert_eq!(cipher.algorithm_id(), 2);
    assert_eq!(cipher.algorithm_name(), "ChaCha20-Poly1305");
}

#[test]
fn chacha20_wrong_key_fails() {
    let k1 = test_key();
    let k2 = test_key();
    let c1 = ChaCha20Poly1305Cipher::new(&k1);
    let c2 = ChaCha20Poly1305Cipher::new(&k2);

    let encrypted = c1.encrypt(b"secret", &[]).unwrap();
    assert!(c2.decrypt(&encrypted, &[]).is_err());
}

// ── Cross-cipher interop ──

#[test]
fn different_ciphers_not_interoperable() {
    let key = test_key();
    let aes = Aes256GcmCipher::new(&key);
    let chacha = ChaCha20Poly1305Cipher::new(&key);

    let encrypted = aes.encrypt(b"data", &[]).unwrap();
    // ChaCha cannot decrypt AES-GCM output
    assert!(chacha.decrypt(&encrypted, &[]).is_err());
}
