use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

// Unique env var counter to avoid test interference
static ENV_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_env_var(prefix: &str) -> String {
    let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("ALETHEIADB_TEST_{prefix}_{id}_{}", std::process::id())
}

fn hex_key_string() -> (String, Zeroizing<[u8; 32]>) {
    let mut key = Zeroizing::new([0u8; 32]);
    rand::rng().fill_bytes(key.as_mut());
    (bytes_to_hex(key.as_ref()), key)
}

#[test]
fn file_provider_hex_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key.hex");

    let (hex_str, expected) = hex_key_string();
    std::fs::write(&path, &hex_str).unwrap();

    let provider = FileKeyProvider::new(&path);
    let mek = provider.get_mek().unwrap();
    assert_eq!(mek.as_ref(), expected.as_ref());
}

#[test]
fn file_provider_hex_with_newline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key_nl.hex");

    let (hex_str, expected) = hex_key_string();
    std::fs::write(&path, format!("{hex_str}\n")).unwrap();

    let provider = FileKeyProvider::new(&path);
    let mek = provider.get_mek().unwrap();
    assert_eq!(mek.as_ref(), expected.as_ref());
}

#[test]
fn file_provider_binary_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key.bin");

    let mut expected = Zeroizing::new([0u8; 32]);
    rand::rng().fill_bytes(expected.as_mut());
    std::fs::write(&path, expected.as_ref()).unwrap();

    let provider = FileKeyProvider::new(&path);
    let mek = provider.get_mek().unwrap();
    assert_eq!(mek.as_ref(), expected.as_ref());
}

#[test]
fn file_provider_invalid_length() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key_bad.bin");
    std::fs::write(&path, [0u8; 17]).unwrap();

    let provider = FileKeyProvider::new(&path);
    let err = provider.get_mek().unwrap_err();
    assert!(
        matches!(err, KeyProviderError::InvalidKeyFormat(_)),
        "expected InvalidKeyFormat, got: {err}"
    );
}

#[test]
fn file_provider_missing_file() {
    let provider = FileKeyProvider::new("/nonexistent/path/key.hex");
    let err = provider.get_mek().unwrap_err();
    assert!(
        matches!(err, KeyProviderError::KeyNotFound),
        "expected KeyNotFound, got: {err}"
    );
}

#[test]
fn file_provider_health_check() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("healthy.hex");

    let (hex_str, _) = hex_key_string();
    std::fs::write(&path, &hex_str).unwrap();

    let provider = FileKeyProvider::new(&path);
    assert!(provider.health_check().is_ok());
}

#[test]
fn file_provider_health_check_missing() {
    let provider = FileKeyProvider::new("/nonexistent/path/key.hex");
    let err = provider.health_check().unwrap_err();
    assert!(
        matches!(err, KeyProviderError::KeyNotFound),
        "expected KeyNotFound, got: {err}"
    );
}

#[test]
fn generate_key_file_creates_valid_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("subdir").join("generated.hex");

    let generated = FileKeyProvider::generate_key_file(&path).unwrap();

    // Read it back via the provider
    let provider = FileKeyProvider::new(&path);
    let loaded = provider.get_mek().unwrap();
    assert_eq!(generated.as_ref(), loaded.as_ref());
}

/// The key file must be `0600` the instant `generate_key_file` returns --
/// proving the mode is applied at creation time and does NOT depend on any
/// post-hoc `chmod` by the caller. If it did, this test would observe the
/// looser default-umask mode.
#[cfg(unix)]
#[test]
fn generate_key_file_is_0600_immediately() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("created_0600.hex");

    let _key = FileKeyProvider::generate_key_file(&path).unwrap();

    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode, 0o600,
        "key file must be 0600 at creation time (no post-hoc chmod), got {mode:o}"
    );
}

/// The non-overwriting variant must fail (fail-closed) if a file already
/// exists at the path, and must leave that file's contents untouched.
#[test]
fn generate_key_file_no_overwrite_refuses_existing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.hex");
    std::fs::write(&path, b"pre-existing contents").unwrap();

    let err = FileKeyProvider::generate_key_file_with_overwrite(&path, false).unwrap_err();
    assert!(
        matches!(err, KeyProviderError::Io(_)),
        "expected an Io (AlreadyExists) error, got: {err}"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"pre-existing contents",
        "existing file must be left untouched when overwrite is refused"
    );
}

#[test]
fn env_provider_reads_hex() {
    let var = unique_env_var("HEX");
    let (hex_str, expected) = hex_key_string();
    // SAFETY: test-only, unique var names prevent races
    unsafe { std::env::set_var(&var, &hex_str) };

    let provider = EnvKeyProvider::new(&var);
    let mek = provider.get_mek().unwrap();
    assert_eq!(mek.as_ref(), expected.as_ref());

    // Clean up
    // SAFETY: test-only; the unique variable name means no other test reads or writes it.
    unsafe { std::env::remove_var(&var) };
}

#[test]
fn env_provider_missing_var() {
    let var = unique_env_var("MISSING");
    // Ensure it doesn't exist
    // SAFETY: test-only; the unique variable name means no other test reads or writes it.
    unsafe { std::env::remove_var(&var) };

    let provider = EnvKeyProvider::new(&var);
    let err = provider.get_mek().unwrap_err();
    assert!(
        matches!(err, KeyProviderError::KeyNotFound),
        "expected KeyNotFound, got: {err}"
    );
}

#[test]
fn provider_name() {
    let file_provider = FileKeyProvider::new("/tmp/key");
    assert_eq!(file_provider.provider_name(), "file");

    let env_provider = EnvKeyProvider::new("MY_KEY");
    assert_eq!(env_provider.provider_name(), "env");
}

#[test]
fn file_provider_get_key_version_returns_sole_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("versioned.hex");

    let (hex_str, expected) = hex_key_string();
    std::fs::write(&path, &hex_str).unwrap();

    let provider = FileKeyProvider::new(&path);
    // A single-version provider resolves the current version (1) and the
    // sentinel 0 to its sole key; any other version is KeyNotFound.
    assert_eq!(
        provider.get_key_version(1).unwrap().as_ref(),
        expected.as_ref()
    );
    assert_eq!(
        provider.get_key_version(0).unwrap().as_ref(),
        expected.as_ref()
    );
    assert!(matches!(
        provider.get_key_version(42).unwrap_err(),
        KeyProviderError::KeyNotFound
    ));
}

#[test]
fn env_provider_get_key_version_returns_sole_key() {
    let var = unique_env_var("VERSIONED");
    let (hex_str, expected) = hex_key_string();
    // SAFETY: test-only, unique var names prevent races
    unsafe { std::env::set_var(&var, &hex_str) };

    let provider = EnvKeyProvider::new(&var);
    // Current version (1) and the sentinel 0 resolve to the sole key; any
    // other version is KeyNotFound.
    assert_eq!(
        provider.get_key_version(1).unwrap().as_ref(),
        expected.as_ref()
    );
    assert_eq!(
        provider.get_key_version(0).unwrap().as_ref(),
        expected.as_ref()
    );
    assert!(matches!(
        provider.get_key_version(7).unwrap_err(),
        KeyProviderError::KeyNotFound
    ));

    // SAFETY: test-only; the unique variable name means no other test reads or writes it.
    unsafe { std::env::remove_var(&var) };
}
