//! Key-derivation record tests (ADR-0073 Phase 3).

use super::*;

fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("indexes");
    let wal = root.path().join("wal");
    (root, data, wal)
}

#[test]
fn a_missing_record_reads_as_none() {
    let (_root, data, _wal) = dirs();
    assert_eq!(read_key_derivation(&data).unwrap(), None);
}

#[test]
fn the_record_round_trips() {
    let (_root, data, _wal) = dirs();
    for kdf in [
        KeyDerivationAlgorithm::HkdfSha256,
        KeyDerivationAlgorithm::HkdfSha384,
    ] {
        write_key_derivation(&data, kdf).unwrap();
        assert_eq!(read_key_derivation(&data).unwrap(), Some(kdf));
    }
    let body = std::fs::read_to_string(key_derivation_state_path(&data)).unwrap();
    assert_eq!(body, "kdf=hkdf-sha384\n");
}

#[test]
fn a_corrupt_record_is_an_error() {
    let (_root, data, _wal) = dirs();
    std::fs::create_dir_all(&data).unwrap();
    for body in [
        "",
        "kdf=hkdf-md5\n",
        "algorithm=hkdf-sha384\n",
        "kdf=hkdf-sha256\nkdf=hkdf-sha384\n",
        "garbage\n",
    ] {
        std::fs::write(key_derivation_state_path(&data), body).unwrap();
        let err = read_key_derivation(&data).unwrap_err();
        assert!(
            err.to_string().contains("key_derivation.state"),
            "{body:?}: {err}"
        );
    }
}

#[test]
fn a_new_encrypted_cnsa2_database_records_hkdf_sha384() {
    let (_root, data, wal) = dirs();
    let kdf = resolve_key_derivation(&data, &wal, CryptoProfile::Cnsa2, true).unwrap();
    assert_eq!(kdf, KeyDerivationAlgorithm::HkdfSha384);
    assert_eq!(read_key_derivation(&data).unwrap(), Some(kdf));
    // The record now wins, even though the directory is no longer empty.
    std::fs::create_dir_all(&wal).unwrap();
    std::fs::write(wal.join("segment"), b"x").unwrap();
    assert_eq!(
        resolve_key_derivation(&data, &wal, CryptoProfile::Default, true).unwrap(),
        KeyDerivationAlgorithm::HkdfSha384
    );
}

#[test]
fn the_default_profile_writes_no_record() {
    let (_root, data, wal) = dirs();
    let kdf = resolve_key_derivation(&data, &wal, CryptoProfile::Default, true).unwrap();
    assert_eq!(kdf, KeyDerivationAlgorithm::HkdfSha256);
    assert!(!key_derivation_state_path(&data).exists());
}

#[test]
fn a_new_plaintext_database_records_nothing() {
    let (_root, data, wal) = dirs();
    let kdf = resolve_key_derivation(&data, &wal, CryptoProfile::Cnsa2, false).unwrap();
    assert_eq!(kdf, KeyDerivationAlgorithm::HkdfSha384);
    assert!(!key_derivation_state_path(&data).exists());
}

#[test]
fn an_existing_database_without_a_record_uses_hkdf_sha256() {
    for populated in ["indexes", "wal"] {
        let (root, data, wal) = dirs();
        let dir = root.path().join(populated);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("file"), b"x").unwrap();
        let kdf = resolve_key_derivation(&data, &wal, CryptoProfile::Cnsa2, true).unwrap();
        assert_eq!(kdf, KeyDerivationAlgorithm::HkdfSha256, "{populated}");
        assert!(!key_derivation_state_path(&data).exists());
    }
}

#[test]
fn empty_directories_count_as_new() {
    let (_root, data, wal) = dirs();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&wal).unwrap();
    assert_eq!(
        resolve_key_derivation(&data, &wal, CryptoProfile::Cnsa2, true).unwrap(),
        KeyDerivationAlgorithm::HkdfSha384
    );
}
