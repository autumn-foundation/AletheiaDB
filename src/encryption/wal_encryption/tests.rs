use super::*;
use crate::encryption::{Aes256GcmCipher, ChaCha20Poly1305Cipher};
use rand::RngCore;
use zeroize::Zeroizing;

/// Build a fake serialized WAL entry with a recognizable payload.
fn fake_entry(payload_len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; WAL_HEADER_SIZE + payload_len];
    // Fake LSN = 42
    buf[..8].copy_from_slice(&42u64.to_le_bytes());
    // Op type = 1 (CreateNode)
    buf[24] = 1;
    // Fill payload with a recognizable pattern
    for (i, b) in buf[WAL_HEADER_SIZE..].iter_mut().enumerate() {
        *b = (i % 256) as u8;
    }
    buf
}

fn random_key() -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0u8; 32]);
    rand::rng().fill_bytes(key.as_mut());
    key
}

fn aes_cipher() -> Arc<dyn Cipher> {
    Arc::new(Aes256GcmCipher::new(&random_key()))
}

fn chacha_cipher() -> Arc<dyn Cipher> {
    Arc::new(ChaCha20Poly1305Cipher::new(&random_key()))
}

#[test]
fn roundtrip_aes() {
    let cipher = aes_cipher();
    let entry = fake_entry(128);

    let encrypted = encrypt_wal_payload(&entry, &cipher).unwrap();
    let decrypted = decrypt_wal_payload(&encrypted, &cipher).unwrap();

    assert_eq!(decrypted, entry);
}

#[test]
fn roundtrip_chacha() {
    let cipher = chacha_cipher();
    let entry = fake_entry(128);

    let encrypted = encrypt_wal_payload(&entry, &cipher).unwrap();
    let decrypted = decrypt_wal_payload(&encrypted, &cipher).unwrap();

    assert_eq!(decrypted, entry);
}

#[test]
fn header_preserved_in_encrypted_output() {
    let cipher = aes_cipher();
    let entry = fake_entry(64);

    let encrypted = encrypt_wal_payload(&entry, &cipher).unwrap();

    // First 25 bytes (header + op type) must be identical to the original.
    assert_eq!(&encrypted[..WAL_HEADER_SIZE], &entry[..WAL_HEADER_SIZE]);
}

#[test]
fn payload_is_encrypted() {
    let cipher = aes_cipher();
    let entry = fake_entry(64);

    let encrypted = encrypt_wal_payload(&entry, &cipher).unwrap();

    // Bytes after the header must differ from the original plaintext payload.
    assert_ne!(
        &encrypted[WAL_HEADER_SIZE..],
        &entry[WAL_HEADER_SIZE..],
        "payload should be encrypted (different from plaintext)"
    );
}

#[test]
fn encrypted_is_larger() {
    let cipher = aes_cipher();
    let entry = fake_entry(64);

    let encrypted = encrypt_wal_payload(&entry, &cipher).unwrap();

    assert_eq!(encrypted.len(), entry.len() + cipher.overhead());
}

#[test]
fn tampered_header_fails_decryption() {
    let cipher = aes_cipher();
    let entry = fake_entry(64);

    let mut encrypted = encrypt_wal_payload(&entry, &cipher).unwrap();
    // Flip a bit in the LSN portion of the header.
    encrypted[0] ^= 0xFF;

    let result = decrypt_wal_payload(&encrypted, &cipher);
    assert!(result.is_err(), "tampered header should fail AAD check");
}

#[test]
fn empty_payload_roundtrips() {
    let cipher = aes_cipher();
    // Entry with exactly 25 bytes -- header + op type, zero-length payload.
    let entry = fake_entry(0);
    assert_eq!(entry.len(), WAL_HEADER_SIZE);

    let encrypted = encrypt_wal_payload(&entry, &cipher).unwrap();
    let decrypted = decrypt_wal_payload(&encrypted, &cipher).unwrap();

    assert_eq!(decrypted, entry);
}

#[test]
fn too_short_entry_fails() {
    let cipher = aes_cipher();
    let short = vec![0u8; 10];

    let result = encrypt_wal_payload(&short, &cipher);
    assert!(matches!(
        result,
        Err(EncryptionError::InvalidWalEntry {
            expected: WAL_HEADER_SIZE,
            actual: 10
        })
    ));
}

// ── WalKeyring (Issue #3617) ─────────────────────────────────────

#[test]
fn keyring_single_matches_any_version() {
    let cipher = aes_cipher();
    let ring = WalKeyring::single(Arc::clone(&cipher));
    assert_eq!(ring.current_version(), INITIAL_WAL_KEY_VERSION);
    assert_eq!(ring.generation_count(), 1);
    // A single-cipher keyring decrypts any segment: a legacy header (None),
    // its own version, or an unrelated version stamped during a since-
    // completed rotation (post-provider-switch state).
    assert!(ring.cipher_for_segment(None).is_some());
    assert!(
        ring.cipher_for_segment(Some(INITIAL_WAL_KEY_VERSION))
            .is_some()
    );
    assert!(ring.cipher_for_segment(Some(999)).is_some());
    assert!(ring.has_version(7));
}

#[test]
fn keyring_dual_generation_dispatch() {
    let old = aes_cipher();
    let new = aes_cipher();
    let ring = WalKeyring::single(Arc::clone(&old));
    ring.add_generation(2, Arc::clone(&new));
    // Now strict: current stamps the new version.
    assert_eq!(ring.current_version(), 2);
    assert_eq!(ring.generation_count(), 2);
    let (cur, v) = ring.current().unwrap();
    assert_eq!(v, 2);
    assert!(Arc::ptr_eq(&cur, &new));
    // Legacy segment (no key_version) resolves to the pre-rotation (oldest)
    // generation.
    assert!(Arc::ptr_eq(&ring.cipher_for_segment(None).unwrap(), &old));
    // Keyversioned segments resolve to their exact generation.
    assert!(Arc::ptr_eq(
        &ring.cipher_for_segment(Some(1)).unwrap(),
        &old
    ));
    assert!(Arc::ptr_eq(
        &ring.cipher_for_segment(Some(2)).unwrap(),
        &new
    ));
    // An unheld version is a loud miss (no silent wrong-key), not a fallback.
    assert!(ring.cipher_for_segment(Some(3)).is_none());
}

#[test]
fn keyring_add_generation_is_idempotent_for_same_version() {
    let old = aes_cipher();
    let new = aes_cipher();
    let ring = WalKeyring::single(Arc::clone(&old));
    ring.add_generation(2, Arc::clone(&new));
    ring.add_generation(2, Arc::clone(&new));
    assert_eq!(ring.generation_count(), 2);
    assert_eq!(ring.current_version(), 2);
}

#[test]
fn keyring_debug_redacts_key_material() {
    let ring = WalKeyring::single(aes_cipher());
    let rendered = format!("{ring:?}");
    assert!(rendered.contains("WalKeyring"));
    assert!(rendered.contains("current_version"));
    // Never renders the cipher/algorithm/key bytes.
    assert!(!rendered.to_lowercase().contains("aes"));
}
