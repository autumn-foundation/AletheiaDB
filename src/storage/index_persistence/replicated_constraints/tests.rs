use std::sync::Arc;

use super::*;
use crate::encryption::Aes256GcmCipher;
use crate::encryption::cipher::Cipher;

fn set(local_lsn: u64) -> ReplicatedConstraints {
    ReplicatedConstraints::new(
        local_lsn,
        vec![UniqueConstraintDescriptor {
            label: "ReplicaSecretLabel".to_string(),
            property: "email".to_string(),
        }],
    )
}

#[test]
fn a_directory_without_the_file_has_no_set() {
    let dir = tempfile::tempdir().unwrap();
    let manager = IndexPersistenceManager::new(dir.path());
    assert_eq!(manager.load_replicated_constraints().unwrap(), None);
    manager.remove_replicated_constraints().unwrap();
}

#[test]
fn a_saved_set_loads_until_it_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let manager = IndexPersistenceManager::new(dir.path());
    manager.save_replicated_constraints(&set(3)).unwrap();
    manager.save_replicated_constraints(&set(7)).unwrap();
    assert_eq!(manager.load_replicated_constraints().unwrap(), Some(set(7)));
    manager.remove_replicated_constraints().unwrap();
    assert_eq!(manager.load_replicated_constraints().unwrap(), None);
}

/// Label and property names are user data, so they are encrypted at rest.
#[test]
fn the_file_is_encrypted_with_the_index_key() {
    let dir = tempfile::tempdir().unwrap();
    let cipher: Arc<dyn Cipher> =
        Arc::new(Aes256GcmCipher::new(&zeroize::Zeroizing::new([7u8; 32])));
    let manager = IndexPersistenceManager::with_cipher(dir.path(), Some(cipher));
    manager.save_replicated_constraints(&set(3)).unwrap();

    let raw = std::fs::read(manager.replicated_constraints_path()).unwrap();
    let name = b"ReplicaSecretLabel";
    assert!(!raw.windows(name.len()).any(|w| w == name));
    assert_eq!(manager.load_replicated_constraints().unwrap(), Some(set(3)));
    assert!(
        IndexPersistenceManager::new(dir.path())
            .load_replicated_constraints()
            .is_err(),
        "a set that cannot be decrypted is an error, not an empty set"
    );
}

#[test]
fn a_damaged_or_newer_file_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let manager = IndexPersistenceManager::new(dir.path());
    let newer = ReplicatedConstraints {
        version: FORMAT_VERSION + 1,
        ..set(3)
    };
    manager.save_replicated_constraints(&newer).unwrap();
    assert!(matches!(
        manager.load_replicated_constraints(),
        Err(IndexPersistenceError::UnsupportedVersion { .. })
    ));
    std::fs::write(manager.replicated_constraints_path(), b"damaged").unwrap();
    assert!(manager.load_replicated_constraints().is_err());
}
