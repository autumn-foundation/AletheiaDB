use super::*;

#[test]
fn encryption_error_display() {
    let err = EncryptionError::EncryptFailed("bad data".into());
    assert!(err.to_string().contains("bad data"));
}

#[test]
fn encryption_error_invalid_ciphertext() {
    let err = EncryptionError::InvalidCiphertext {
        expected: 28,
        actual: 10,
    };
    assert!(err.to_string().contains("28"));
    assert!(err.to_string().contains("10"));
}

#[test]
fn key_provider_error_display() {
    let err = KeyProviderError::KeyNotFound;
    assert_eq!(err.to_string(), "Key not found");
}

#[test]
fn key_provider_error_io() {
    let io_err = std::io::Error::new(std::io::ErrorKind::NotFound, "file gone");
    let err = KeyProviderError::from(io_err);
    assert!(err.to_string().contains("file gone"));
}

#[test]
fn key_derivation_error_display() {
    let err = KeyDerivationError::InvalidKeyLength(16);
    assert!(err.to_string().contains("16"));
}
