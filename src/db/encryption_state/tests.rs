use super::*;

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

#[test]
fn absent_reads_as_none() {
    let dir = tmp();
    assert_eq!(read_encryption_state(dir.path()).unwrap(), None);
}

#[test]
fn round_trips_enabled_file_source() {
    let dir = tmp();
    let state = EncryptionState::enabled(KeyProviderConfig::File {
        path: "/etc/aletheia/mek.key".into(),
    });
    write_encryption_state_durable(dir.path(), &state).unwrap();
    assert_eq!(read_encryption_state(dir.path()).unwrap(), Some(state));
}

#[test]
fn round_trips_enabled_env_source() {
    let dir = tmp();
    let state = EncryptionState::enabled(KeyProviderConfig::Env {
        variable: "ALETHEIADB_MEK".to_string(),
    });
    write_encryption_state_durable(dir.path(), &state).unwrap();
    assert_eq!(read_encryption_state(dir.path()).unwrap(), Some(state));
}

#[test]
fn round_trips_disabled() {
    let dir = tmp();
    let state = EncryptionState {
        enabled: false,
        key_source: None,
        algorithm: None,
    };
    write_encryption_state_durable(dir.path(), &state).unwrap();
    assert_eq!(read_encryption_state(dir.path()).unwrap(), Some(state));
}

#[test]
fn round_trips_pinned_algorithm() {
    // A v3 (serde) authority pins the concrete algorithm; it round-trips.
    for algo in [Algorithm::Aes256Gcm, Algorithm::ChaCha20Poly1305] {
        let dir = tmp();
        let state = EncryptionState::enabled_with_algorithm(
            KeyProviderConfig::File {
                path: "/etc/aletheia/mek.key".into(),
            },
            algo,
        );
        write_encryption_state_durable(dir.path(), &state).unwrap();
        let read = read_encryption_state(dir.path()).unwrap().unwrap();
        assert_eq!(read.algorithm, Some(algo));
        assert_eq!(read, state);
        // The pinned token is on disk under the additive `algorithm=` key.
        let text = std::fs::read_to_string(encryption_state_path(dir.path())).unwrap();
        assert!(text.contains("version=3"));
        assert!(text.contains("algorithm="));
    }
}

#[test]
fn auto_is_pinned_to_a_concrete_algorithm() {
    // Pinning `Auto` records the host-resolved concrete algorithm, never `Auto`.
    let dir = tmp();
    let state = EncryptionState::enabled_with_algorithm(
        KeyProviderConfig::Env {
            variable: "MEK".to_string(),
        },
        Algorithm::Auto,
    );
    write_encryption_state_durable(dir.path(), &state).unwrap();
    let read = read_encryption_state(dir.path()).unwrap().unwrap();
    assert!(matches!(
        read.algorithm,
        Some(Algorithm::Aes256Gcm) | Some(Algorithm::ChaCha20Poly1305)
    ));
    assert_ne!(read.algorithm, Some(Algorithm::Auto));
}

#[test]
fn legacy_v1_authority_reads_with_no_pinned_algorithm() {
    // A pre-#3616-PR3 `version=1` authority (no `algorithm` line) still loads,
    // with `algorithm: None` — reopen then falls back to the config algorithm.
    let dir = tmp();
    std::fs::write(
        encryption_state_path(dir.path()),
        b"version=1\nenabled=true\nkey_source_kind=env\nkey_source_value=MEK\n",
    )
    .unwrap();
    let read = read_encryption_state(dir.path()).unwrap().unwrap();
    assert!(read.enabled);
    assert_eq!(read.algorithm, None, "legacy v1 pins no algorithm");
}

#[test]
fn corrupt_unknown_algorithm_token_fails_closed() {
    let dir = tmp();
    std::fs::write(
        encryption_state_path(dir.path()),
        b"version=2\nenabled=true\nkey_source_kind=env\nkey_source_value=MEK\nalgorithm=twofish\n",
    )
    .unwrap();
    assert!(read_encryption_state(dir.path()).is_err());
}

#[test]
fn write_leaves_no_temp_file() {
    // The atomic write must not leave a `.tmp` sibling on success.
    let dir = tmp();
    write_encryption_state_durable(
        dir.path(),
        &EncryptionState::enabled(KeyProviderConfig::Env {
            variable: "MEK".to_string(),
        }),
    )
    .unwrap();
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temp file left behind: {leftovers:?}");
}

#[test]
fn no_key_bytes_on_disk_only_reference() {
    // Hygiene: the file must carry only a path/name reference, never key
    // material. We seed a File source whose *path string* is distinctive and
    // assert the on-disk bytes contain the reference but nothing resembling
    // raw key bytes beyond it.
    let dir = tmp();
    write_encryption_state_durable(
        dir.path(),
        &EncryptionState::enabled(KeyProviderConfig::File {
            path: "/keys/unique-ref-path.key".into(),
        }),
    )
    .unwrap();
    let bytes = std::fs::read(encryption_state_path(dir.path())).unwrap();
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains("/keys/unique-ref-path.key"));
    // Since #3620 the source is the full non-secret config as JSON.
    assert!(text.contains("key_source_json="));
    // Only the documented keys appear.
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let key = line.split_once('=').unwrap().0;
        assert!(
            matches!(key, "version" | "enabled" | "key_source_json" | "algorithm"),
            "unexpected key on disk: {key}"
        );
    }
}

#[test]
fn corrupt_missing_version_fails_closed() {
    let dir = tmp();
    std::fs::write(
        encryption_state_path(dir.path()),
        b"enabled=true\nkey_source_kind=env\nkey_source_value=MEK\n",
    )
    .unwrap();
    assert!(read_encryption_state(dir.path()).is_err());
}

#[test]
fn corrupt_unknown_version_fails_closed() {
    let dir = tmp();
    std::fs::write(
        encryption_state_path(dir.path()),
        b"version=99\nenabled=true\nkey_source_kind=env\nkey_source_value=MEK\n",
    )
    .unwrap();
    assert!(read_encryption_state(dir.path()).is_err());
}

#[test]
fn corrupt_malformed_line_fails_closed() {
    let dir = tmp();
    std::fs::write(
        encryption_state_path(dir.path()),
        b"version=1\nthis_is_not_kv\n",
    )
    .unwrap();
    assert!(read_encryption_state(dir.path()).is_err());
}

#[test]
fn enabled_without_key_source_is_corrupt() {
    // Fail-closed: an enabled authority MUST resolve a key source; a record
    // that says enabled but names none is corrupt, never a plaintext fallback.
    let dir = tmp();
    std::fs::write(
        encryption_state_path(dir.path()),
        b"version=1\nenabled=true\n",
    )
    .unwrap();
    assert!(read_encryption_state(dir.path()).is_err());
}

#[test]
fn enabled_with_unknown_kind_is_corrupt() {
    let dir = tmp();
    std::fs::write(
        encryption_state_path(dir.path()),
        b"version=1\nenabled=true\nkey_source_kind=kms\nkey_source_value=arn:whatever\n",
    )
    .unwrap();
    assert!(read_encryption_state(dir.path()).is_err());
}

#[test]
fn secret_backed_source_round_trips_in_v3_authority() {
    // Issue #3620: a passphrase/KMS/Vault source now round-trips through the
    // v3 (serde) authority — the config carries a path + env NAME, never a
    // secret. (A non-serde build still refuses it; this crate's default and
    // --all-features configs both compile serde.)
    let dir = tmp();
    let source = KeyProviderConfig::PassphraseFile {
        path: "/k.aekf".into(),
        passphrase_env: "PASS_ENV_NAME".to_string(),
    };
    let state = EncryptionState {
        enabled: true,
        key_source: Some(source.clone()),
        algorithm: None,
    };
    write_encryption_state_durable(dir.path(), &state).unwrap();
    assert_eq!(read_encryption_state(dir.path()).unwrap(), Some(state));
    // Only the env-var NAME lands on disk, never a secret value.
    let text = std::fs::read_to_string(encryption_state_path(dir.path())).unwrap();
    assert!(text.contains("PASS_ENV_NAME") && text.contains("key_source_json="));
}

#[test]
fn v2_enabled_two_string_source_reconstructs() {
    // Issue #3620 (FIX 4): a legacy `version=2` ENABLED authority (the
    // two-string File/Env source plus the pinned `algorithm` line) must still
    // reconstruct its `key_source` and `algorithm`. Only v1 (no algorithm
    // line) was covered before; this pins the v2 two-string read path.
    let dir = tmp();
    std::fs::write(
        encryption_state_path(dir.path()),
        b"version=2\nenabled=true\nkey_source_kind=file\nkey_source_value=/etc/aletheia/mek.key\nalgorithm=aes256gcm\n",
    )
    .unwrap();
    let got = read_encryption_state(dir.path()).unwrap().unwrap();
    assert!(got.enabled);
    assert_eq!(
        got.key_source,
        Some(KeyProviderConfig::File {
            path: "/etc/aletheia/mek.key".into()
        })
    );
    assert_eq!(
        got.algorithm,
        Some(crate::encryption::factory::Algorithm::Aes256Gcm)
    );
}

#[test]
fn overwrite_replaces_prior_state() {
    let dir = tmp();
    write_encryption_state_durable(
        dir.path(),
        &EncryptionState::enabled(KeyProviderConfig::Env {
            variable: "OLD".to_string(),
        }),
    )
    .unwrap();
    let updated = EncryptionState::enabled(KeyProviderConfig::File {
        path: "/new.key".into(),
    });
    write_encryption_state_durable(dir.path(), &updated).unwrap();
    assert_eq!(read_encryption_state(dir.path()).unwrap(), Some(updated));
}
