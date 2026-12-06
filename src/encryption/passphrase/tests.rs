use super::*;

fn fast_argon() -> PassphraseKdf {
    // Tiny cost so tests are fast; still exercises the Argon2id code path.
    PassphraseKdf::Argon2id {
        m_cost: 8,
        t_cost: 1,
        p_cost: 1,
    }
}

fn fast_pbkdf2() -> PassphraseKdf {
    PassphraseKdf::Pbkdf2 { iterations: 1000 }
}

#[test]
fn round_trip_argon2id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("argon.aekf");

    let generated =
        generate_passphrase_key_file_with_kdf(&path, "correct horse battery", true, fast_argon())
            .unwrap();

    let provider = PassphraseFileKeyProvider::new(&path, "correct horse battery");
    let loaded = provider.get_mek().unwrap();
    assert_eq!(generated.as_ref(), loaded.as_ref());
    assert!(provider.health_check().is_ok());
    assert_eq!(provider.provider_name(), "passphrase");
}

#[test]
fn round_trip_pbkdf2() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pbkdf2.aekf");

    let generated =
        generate_passphrase_key_file_with_kdf(&path, "hunter2-is-bad", true, fast_pbkdf2())
            .unwrap();

    let provider = PassphraseFileKeyProvider::new(&path, "hunter2-is-bad");
    let loaded = provider.get_mek().unwrap();
    assert_eq!(generated.as_ref(), loaded.as_ref());
}

#[test]
fn wrong_passphrase_is_access_denied_not_panic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wrong.aekf");
    generate_passphrase_key_file_with_kdf(&path, "the-right-one", true, fast_argon()).unwrap();

    let provider = PassphraseFileKeyProvider::new(&path, "the-WRONG-one");
    let err = provider.get_mek().unwrap_err();
    assert!(
        matches!(err, KeyProviderError::AccessDenied(_)),
        "expected AccessDenied, got: {err}"
    );
    // The error text must not leak the passphrase.
    let text = err.to_string();
    assert!(!text.contains("the-WRONG-one"));
    assert!(!text.contains("the-right-one"));
}

#[test]
fn truncated_file_is_invalid_format() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trunc.aekf");
    std::fs::write(&path, b"AEKF short").unwrap();

    let provider = PassphraseFileKeyProvider::new(&path, "whatever");
    let err = provider.get_mek().unwrap_err();
    assert!(
        matches!(err, KeyProviderError::InvalidKeyFormat(_)),
        "expected InvalidKeyFormat, got: {err}"
    );
}

#[test]
fn garbage_full_length_file_is_invalid_or_denied() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("garbage.aekf");
    // Right length, wrong magic.
    std::fs::write(&path, vec![0xABu8; FILE_LEN]).unwrap();

    let provider = PassphraseFileKeyProvider::new(&path, "whatever");
    let err = provider.get_mek().unwrap_err();
    assert!(
        matches!(err, KeyProviderError::InvalidKeyFormat(_)),
        "expected InvalidKeyFormat for bad magic, got: {err}"
    );
}

#[test]
fn missing_file_is_key_not_found() {
    let provider = PassphraseFileKeyProvider::new("/nonexistent/pp.aekf", "x");
    let err = provider.get_mek().unwrap_err();
    assert!(matches!(err, KeyProviderError::KeyNotFound), "got: {err}");
}

#[cfg(unix)]
#[test]
fn generated_file_is_0600() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("perm.aekf");
    generate_passphrase_key_file_with_kdf(&path, "pw", true, fast_argon()).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "got {mode:o}");
}

#[test]
fn no_overwrite_refuses_existing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("exists.aekf");
    std::fs::write(&path, b"pre-existing").unwrap();
    let err = generate_passphrase_key_file_with_kdf(&path, "pw", false, fast_argon()).unwrap_err();
    assert!(matches!(err, KeyProviderError::Io(_)), "got: {err}");
    assert_eq!(std::fs::read(&path).unwrap(), b"pre-existing");
}

#[test]
fn debug_does_not_leak_passphrase() {
    let provider = PassphraseFileKeyProvider::new("/tmp/k.aekf", "super-secret-phrase");
    let dbg = format!("{provider:?}");
    assert!(
        !dbg.contains("super-secret-phrase"),
        "debug leaked passphrase: {dbg}"
    );
    assert!(dbg.contains("redacted"));
}

#[test]
fn get_key_version_returns_sole_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.aekf");
    let generated = generate_passphrase_key_file_with_kdf(&path, "pw", true, fast_argon()).unwrap();
    let provider = PassphraseFileKeyProvider::new(&path, "pw");
    // Single-version provider: the current version (1) and the sentinel 0
    // resolve to the sole key; any other version is a typed KeyNotFound.
    assert_eq!(
        provider.get_key_version(0).unwrap().as_ref(),
        generated.as_ref()
    );
    assert_eq!(
        provider.get_key_version(1).unwrap().as_ref(),
        generated.as_ref()
    );
    assert!(matches!(
        provider.get_key_version(99).unwrap_err(),
        KeyProviderError::KeyNotFound
    ));
}

#[test]
fn flipping_header_byte_fails_authenticated_decrypt() {
    // The seal binds the whole header as AAD, so tampering with an
    // otherwise-unauthenticated header byte fails the authenticated decrypt
    // (AccessDenied) instead of silently succeeding. A *reserved* KDF param
    // byte is chosen deliberately: it neither changes the derived key nor is
    // read by `decode`, so before AAD binding this flip would decrypt fine.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aad.aekf");
    generate_passphrase_key_file_with_kdf(&path, "pw", true, fast_argon()).unwrap();

    let mut raw = std::fs::read(&path).unwrap();
    // Argon2id kdf_params layout: m_cost|t_cost|p_cost|reserved (each u32 BE).
    // The reserved word starts 12 bytes into kdf_params.
    let reserved_off = OFF_KDF_PARAMS + 12;
    raw[reserved_off] ^= 0xFF;
    std::fs::write(&path, &raw).unwrap();

    let provider = PassphraseFileKeyProvider::new(&path, "pw");
    let err = provider.get_mek().unwrap_err();
    assert!(
        matches!(
            err,
            KeyProviderError::AccessDenied(_) | KeyProviderError::InvalidKeyFormat(_)
        ),
        "tampered header must fail authenticated decrypt, got: {err}"
    );
}

#[test]
fn absurd_m_cost_header_is_rejected_without_oom() {
    // A crafted AEKF whose Argon2 m_cost is ~u32::MAX must be rejected with a
    // typed InvalidKeyFormat BEFORE any Argon2 allocation is attempted — no
    // OOM. The clamp in `derive` fires ahead of the AEAD decrypt.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("absurd.aekf");
    generate_passphrase_key_file_with_kdf(&path, "pw", true, fast_argon()).unwrap();

    let mut raw = std::fs::read(&path).unwrap();
    // Overwrite the m_cost word (first 4 bytes of kdf_params) with u32::MAX.
    raw[OFF_KDF_PARAMS..OFF_KDF_PARAMS + 4].copy_from_slice(&u32::MAX.to_be_bytes());
    std::fs::write(&path, &raw).unwrap();

    let provider = PassphraseFileKeyProvider::new(&path, "pw");
    let err = provider.get_mek().unwrap_err();
    assert!(
        matches!(err, KeyProviderError::InvalidKeyFormat(_)),
        "absurd m_cost must be rejected as InvalidKeyFormat, got: {err}"
    );
}
