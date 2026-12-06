use super::*;
use std::fs;
use std::io::Write;
use tempfile::NamedTempFile;

#[test]
fn test_save_load_round_trip() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let data = 42u64;

    // Save
    save_encoded_with_crc(&data, path).unwrap();

    // Load
    let loaded: u64 = load_encoded_with_crc(path, 1024, "Test").unwrap();
    assert_eq!(loaded, data);
}

#[test]
fn test_checksum_mismatch() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let data = 42u64;

    // Save
    save_encoded_with_crc(&data, path).unwrap();

    // Corrupt file (flip a bit in the data)
    let mut bytes = fs::read(path).unwrap();
    bytes[0] ^= 0xFF; // Flip first byte
    let mut file_rw = fs::File::create(path).unwrap();
    file_rw.write_all(&bytes).unwrap();

    // Load should fail
    let result: Result<u64> = load_encoded_with_crc(path, 1024, "Test");
    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        IndexPersistenceError::Corrupted { .. }
    ));
}

#[test]
fn test_size_limit_exceeded() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let data = vec![0u8; 100]; // 100 bytes + overhead

    // Save
    save_encoded_with_crc(&data, path).unwrap();

    // Load with tiny limit
    let result: Result<Vec<u8>> = load_encoded_with_crc(path, 10, "Test");
    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        IndexPersistenceError::SizeLimitExceeded { .. }
    ));
}

#[test]
fn test_file_too_small() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();

    // Write junk < 4 bytes
    let mut file_rw = fs::File::create(path).unwrap();
    file_rw.write_all(&[1, 2, 3]).unwrap();

    // Load should fail
    let result: Result<u64> = load_encoded_with_crc(path, 1024, "Test");
    assert!(result.is_err());
    match result.unwrap_err() {
        IndexPersistenceError::Corrupted { source, .. } => {
            assert!(source.to_string().contains("File too small"));
        }
        _ => panic!("Expected corrupted error for small file"),
    }
}

// ── Encrypted variant tests ────────────────────────────────────

fn test_cipher() -> Arc<dyn Cipher> {
    use crate::encryption::Aes256GcmCipher;
    use zeroize::Zeroizing;

    let mut key = Zeroizing::new([0u8; 32]);
    key[0] = 0xAB;
    key[1] = 0xCD;
    Arc::new(Aes256GcmCipher::new(&key))
}

fn different_cipher() -> Arc<dyn Cipher> {
    use crate::encryption::Aes256GcmCipher;
    use zeroize::Zeroizing;

    let mut key = Zeroizing::new([0u8; 32]);
    key[0] = 0x12;
    key[1] = 0x34;
    Arc::new(Aes256GcmCipher::new(&key))
}

#[test]
fn test_encrypted_save_load_round_trip() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher = test_cipher();
    let data = 42u64;

    // Save encrypted
    save_encoded_encrypted(&data, path, &cipher).unwrap();

    // Load encrypted
    let loaded: u64 = load_encoded_maybe_encrypted(path, 4096, "Test", Some(&cipher)).unwrap();
    assert_eq!(loaded, data);
}

#[test]
fn test_encrypted_complex_data_round_trip() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher = test_cipher();
    let data = vec![1u8, 2, 3, 4, 5, 100, 200, 255];

    save_encoded_encrypted(&data, path, &cipher).unwrap();

    let loaded: Vec<u8> = load_encoded_maybe_encrypted(path, 4096, "Test", Some(&cipher)).unwrap();
    assert_eq!(loaded, data);
}

#[test]
fn test_encrypted_tampered_file_fails() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher = test_cipher();
    let data = 42u64;

    save_encoded_encrypted(&data, path, &cipher).unwrap();

    // Corrupt the encrypted bytes on disk
    let mut bytes = fs::read(path).unwrap();
    // Flip a byte in the middle of the ciphertext
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xFF;
    let mut file_rw = fs::File::create(path).unwrap();
    file_rw.write_all(&bytes).unwrap();

    // Decryption should fail
    let result: Result<u64> = load_encoded_maybe_encrypted(path, 4096, "Test", Some(&cipher));
    assert!(result.is_err());
    assert!(
        matches!(result.unwrap_err(), IndexPersistenceError::Corrupted { .. }),
        "Expected Corrupted error for tampered encrypted file"
    );
}

#[test]
fn test_encrypted_wrong_key_fails() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher1 = test_cipher();
    let cipher2 = different_cipher();
    let data = 42u64;

    // Encrypt with cipher1
    save_encoded_encrypted(&data, path, &cipher1).unwrap();

    // Attempt to decrypt with cipher2
    let result: Result<u64> = load_encoded_maybe_encrypted(path, 4096, "Test", Some(&cipher2));
    assert!(result.is_err());
    assert!(
        matches!(result.unwrap_err(), IndexPersistenceError::Corrupted { .. }),
        "Expected Corrupted error when using wrong key"
    );
}

#[test]
fn test_encrypted_size_limit_exceeded() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher = test_cipher();
    let data = vec![0u8; 100];

    save_encoded_encrypted(&data, path, &cipher).unwrap();

    // Load with tiny limit
    let result: Result<Vec<u8>> = load_encoded_maybe_encrypted(path, 10, "Test", Some(&cipher));
    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        IndexPersistenceError::SizeLimitExceeded { .. }
    ));
}

#[test]
fn test_encrypted_file_not_readable_as_unencrypted() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher = test_cipher();
    let data = 42u64;

    // Save encrypted
    save_encoded_encrypted(&data, path, &cipher).unwrap();

    // Attempting to load as unencrypted should fail (CRC or decode mismatch)
    let result: Result<u64> = load_encoded_with_crc(path, 4096, "Test");
    assert!(result.is_err());
}

// ── Header-aware / mixed-directory tests (Issue #481) ────────────

#[test]
fn test_encrypted_file_has_plaintext_header_on_disk() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher = test_cipher();

    save_encoded_encrypted(&99u64, path, &cipher).unwrap();

    let raw = fs::read(path).unwrap();
    assert!(is_encrypted_index(&raw), "expected AEIX header on disk");
    assert_eq!(&raw[..4], &ENC_INDEX_MAGIC);
    assert_eq!(raw[4], ENC_INDEX_FORMAT_V1, "format version byte");
    assert_eq!(raw[5], cipher.algorithm_id(), "algorithm id byte");
    assert_eq!(
        u32::from_le_bytes(raw[6..10].try_into().unwrap()),
        ENC_INDEX_KEY_VERSION_V1
    );
}

#[test]
fn test_maybe_encrypted_none_writes_plaintext_no_header() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();

    save_encoded_maybe_encrypted(&123u64, path, None).unwrap();

    let raw = fs::read(path).unwrap();
    assert!(
        !is_encrypted_index(&raw),
        "None cipher must not add a header"
    );

    // Round-trips through both the plaintext and sniffing loaders.
    let a: u64 = load_encoded_with_crc(path, 4096, "Test").unwrap();
    let b: u64 = load_encoded_maybe_encrypted(path, 4096, "Test", None).unwrap();
    assert_eq!(a, 123);
    assert_eq!(b, 123);
}

#[test]
fn test_maybe_encrypted_roundtrip_with_cipher() {
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher = test_cipher();
    let data = vec![7u8, 8, 9, 10];

    save_encoded_maybe_encrypted(&data, path, Some(&cipher)).unwrap();
    assert!(is_encrypted_index(&fs::read(path).unwrap()));

    let loaded: Vec<u8> = load_encoded_maybe_encrypted(path, 4096, "Test", Some(&cipher)).unwrap();
    assert_eq!(loaded, data);
}

#[test]
fn test_legacy_plaintext_loads_with_cipher_present() {
    // A file written WITHOUT encryption must still load when a cipher is
    // supplied (the upgrade scenario): the sniff path sees no AEIX header.
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher = test_cipher();

    save_encoded_with_crc(&555u64, path).unwrap();
    let loaded: u64 = load_encoded_maybe_encrypted(path, 4096, "Test", Some(&cipher)).unwrap();
    assert_eq!(loaded, 555);
}

#[test]
fn test_encrypted_file_fails_closed_without_cipher() {
    // Header says encrypted but no cipher available => structured error,
    // never a silent fallback to reading ciphertext as plaintext.
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher = test_cipher();

    save_encoded_encrypted(&1u64, path, &cipher).unwrap();

    let result: Result<u64> = load_encoded_maybe_encrypted(path, 4096, "Test", None);
    assert!(matches!(
        result.unwrap_err(),
        IndexPersistenceError::Corrupted { .. }
    ));
}

#[test]
fn test_tampered_header_algorithm_id_fails() {
    // Flipping the algorithm_id in the plaintext header must break
    // authentication because the header is AAD.
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher = test_cipher();

    save_encoded_encrypted(&321u64, path, &cipher).unwrap();

    let mut raw = fs::read(path).unwrap();
    raw[5] ^= 0xFF; // algorithm_id byte
    fs::write(path, &raw).unwrap();

    let result: Result<u64> = load_encoded_maybe_encrypted(path, 4096, "Test", Some(&cipher));
    assert!(matches!(
        result.unwrap_err(),
        IndexPersistenceError::Corrupted { .. }
    ));
}

#[test]
fn test_algorithm_mismatch_clear_error() {
    // Issue #481 (P1.2): a file whose header algorithm_id differs from the
    // configured cipher's must surface a clear "algorithm mismatch" error
    // (diagnostics only — the algo byte is already AAD) rather than a
    // generic "Decryption failed". We simulate a cross-algorithm file by
    // rewriting the header algorithm_id to a value the configured cipher
    // does not use, which the up-front check rejects before decryption.
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher = test_cipher(); // AES-256-GCM, algorithm_id == 1
    save_encoded_encrypted(&7u64, path, &cipher).unwrap();

    let mut raw = fs::read(path).unwrap();
    let configured = cipher.algorithm_id();
    raw[5] = configured.wrapping_add(1); // pretend a different algorithm
    fs::write(path, &raw).unwrap();

    let err = load_encoded_maybe_encrypted::<u64>(path, 4096, "Test", Some(&cipher)).unwrap_err();
    match err {
        IndexPersistenceError::Corrupted { source, .. } => {
            let msg = source.to_string();
            assert!(
                msg.contains("algorithm mismatch"),
                "expected algorithm-mismatch message, got: {msg}"
            );
        }
        other => panic!("expected Corrupted algorithm-mismatch error, got {other:?}"),
    }
}

#[test]
fn test_truncated_encrypted_file_errors() {
    // A crash-during-save that leaves a partial encrypted file must error,
    // never panic or return wrong data.
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher = test_cipher();

    save_encoded_encrypted(&vec![1u8; 64], path, &cipher).unwrap();

    let mut raw = fs::read(path).unwrap();
    raw.truncate(raw.len() / 2);
    fs::write(path, &raw).unwrap();

    let result: Result<Vec<u8>> = load_encoded_maybe_encrypted(path, 4096, "Test", Some(&cipher));
    assert!(result.is_err());
}

#[test]
fn test_unsupported_format_version_fails() {
    // A future/unknown header format version must fail closed with a clear
    // Corrupted error, before any decryption is attempted with the wrong
    // framing — never a panic, never a silent misparse.
    let file = NamedTempFile::new().unwrap();
    let path = file.path();
    let cipher = test_cipher();

    save_encoded_encrypted(&77u64, path, &cipher).unwrap();

    let mut raw = fs::read(path).unwrap();
    raw[4] = 99; // bogus format_version (header byte 4)
    fs::write(path, &raw).unwrap();

    let err = load_encoded_maybe_encrypted::<u64>(path, 4096, "Test", Some(&cipher)).unwrap_err();
    match err {
        IndexPersistenceError::Corrupted { source, .. } => {
            let msg = source.to_string();
            assert!(
                msg.contains("Unsupported encrypted index format version"),
                "expected unsupported-format-version message, got: {msg}"
            );
        }
        other => panic!("expected Corrupted unsupported-version error, got {other:?}"),
    }
}

#[test]
fn test_is_encrypted_index_boundaries() {
    // Empty and any buffer shorter than a full 10-byte header is NOT
    // treated as encrypted, even when the leading bytes match the magic —
    // detection requires a complete header so a tiny legacy file can never
    // be misclassified.
    assert!(!is_encrypted_index(b""));
    assert!(!is_encrypted_index(&ENC_INDEX_MAGIC[..])); // 4 bytes: magic but < header
    let short = {
        let mut v = ENC_INDEX_MAGIC.to_vec();
        v.extend_from_slice(&[0u8; ENC_HEADER_LEN - 4 - 1]); // total 9 bytes
        v
    };
    assert_eq!(short.len(), ENC_HEADER_LEN - 1);
    assert!(!is_encrypted_index(&short), "9-byte header must not match");

    // Exactly ENC_HEADER_LEN bytes with the magic => encrypted (boundary).
    let exact = {
        let mut v = ENC_INDEX_MAGIC.to_vec();
        v.extend_from_slice(&[0u8; ENC_HEADER_LEN - 4]);
        v
    };
    assert_eq!(exact.len(), ENC_HEADER_LEN);
    assert!(is_encrypted_index(&exact), "exact-length header must match");

    // Full-length buffer whose first 4 bytes are not the magic => legacy
    // plaintext (e.g. the bitcode scheme byte 0x00, never 'A').
    let mut wrong_magic = vec![0u8; ENC_HEADER_LEN + 8];
    wrong_magic[0] = 0x00;
    assert!(!is_encrypted_index(&wrong_magic));
}
