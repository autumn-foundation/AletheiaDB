use super::*;
use rand::RngCore;

fn random_mek() -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0u8; 32]);
    rand::rng().fill_bytes(key.as_mut());
    key
}

#[test]
fn derive_dek_deterministic() {
    let mek = random_mek();
    let kd = KeyDerivation::new(mek.clone(), KeyDerivationAlgorithm::HkdfSha256);

    let dek1 = kd.derive_dek("wal").unwrap();
    let dek2 = kd.derive_dek("wal").unwrap();
    assert_eq!(dek1.as_ref(), dek2.as_ref());
}

#[test]
fn different_components_different_deks() {
    let mek = random_mek();
    let kd = KeyDerivation::new(mek, KeyDerivationAlgorithm::HkdfSha256);

    let wal = kd.derive_wal_dek().unwrap();
    let index = kd.derive_index_dek().unwrap();
    let cold = kd.derive_cold_dek().unwrap();
    let checkpoint = kd.derive_checkpoint_dek().unwrap();

    // All four must be distinct
    let deks: Vec<&[u8; 32]> = vec![&*wal, &*index, &*cold, &*checkpoint];
    for i in 0..deks.len() {
        for j in (i + 1)..deks.len() {
            assert_ne!(deks[i], deks[j], "DEK {i} and {j} must differ");
        }
    }
}

#[test]
fn different_mek_different_deks() {
    let mek1 = random_mek();
    let mek2 = random_mek();
    let kd1 = KeyDerivation::new(mek1, crate::encryption::KeyDerivationAlgorithm::HkdfSha256);
    let kd2 = KeyDerivation::new(mek2, crate::encryption::KeyDerivationAlgorithm::HkdfSha256);

    let dek1 = kd1.derive_wal_dek().unwrap();
    let dek2 = kd2.derive_wal_dek().unwrap();
    assert_ne!(dek1.as_ref(), dek2.as_ref());
}

#[test]
fn custom_component_works() {
    let mek = random_mek();
    let kd = KeyDerivation::new(mek, KeyDerivationAlgorithm::HkdfSha256);

    let dek = kd.derive_dek("my-custom-component").unwrap();
    assert_eq!(dek.as_ref().len(), 32);
}

#[test]
fn dek_is_32_bytes() {
    let mek = random_mek();
    let kd = KeyDerivation::new(mek, KeyDerivationAlgorithm::HkdfSha256);

    assert_eq!(kd.derive_wal_dek().unwrap().as_ref().len(), 32);
    assert_eq!(kd.derive_index_dek().unwrap().as_ref().len(), 32);
    assert_eq!(kd.derive_cold_dek().unwrap().as_ref().len(), 32);
    assert_eq!(kd.derive_checkpoint_dek().unwrap().as_ref().len(), 32);
}

/// Known answers computed independently (RFC 5869 HKDF, no salt, info
/// `aletheiadb-wal-dek-v1`, MEK = 32 bytes of 0x07). The SHA-256 value pins
/// the key schedule of every existing database.
#[test]
fn hkdf_known_answers() {
    let mek = Zeroizing::new([7u8; 32]);
    for (kdf, expected) in [
        (
            KeyDerivationAlgorithm::HkdfSha256,
            "8036506309a998eedbf0f7d4c2d169096f22e356ac8ee8e7c9767dc61e74bc55",
        ),
        (
            KeyDerivationAlgorithm::HkdfSha384,
            "35c2e761ea2a5073db034c6eaa423af2a3ca147ca8fc5bd7aeededba093110c2",
        ),
    ] {
        let kd = KeyDerivation::new(mek.clone(), kdf);
        assert_eq!(kd.algorithm(), kdf);
        let dek = kd.derive_wal_dek().unwrap();
        assert_eq!(crate::core::hex::encode(dek.as_ref()), expected, "{kdf}");
    }
}

#[test]
fn the_two_kdfs_give_different_keys() {
    let mek = random_mek();
    let sha256 = KeyDerivation::new(mek.clone(), KeyDerivationAlgorithm::HkdfSha256);
    let sha384 = KeyDerivation::new(mek, KeyDerivationAlgorithm::HkdfSha384);
    assert_ne!(
        sha256.derive_index_dek().unwrap().as_ref(),
        sha384.derive_index_dek().unwrap().as_ref()
    );
}

#[test]
fn kdf_ids_digests_and_profiles() {
    use crate::crypto_profile::{CryptoProfile, DigestAlgorithm};
    for (kdf, id, digest) in [
        (
            KeyDerivationAlgorithm::HkdfSha256,
            "hkdf-sha256",
            DigestAlgorithm::Sha256,
        ),
        (
            KeyDerivationAlgorithm::HkdfSha384,
            "hkdf-sha384",
            DigestAlgorithm::Sha384,
        ),
    ] {
        assert_eq!(kdf.id(), id);
        assert_eq!(kdf.to_string(), id);
        assert_eq!(KeyDerivationAlgorithm::from_id(id), Some(kdf));
        assert_eq!(kdf.digest(), digest);
    }
    assert_eq!(KeyDerivationAlgorithm::from_id("hkdf-md5"), None);
    assert_eq!(
        KeyDerivationAlgorithm::default(),
        KeyDerivationAlgorithm::HkdfSha256
    );
    assert_eq!(
        KeyDerivationAlgorithm::for_profile(CryptoProfile::Default),
        KeyDerivationAlgorithm::HkdfSha256
    );
    assert_eq!(
        KeyDerivationAlgorithm::for_profile(CryptoProfile::Cnsa2),
        KeyDerivationAlgorithm::HkdfSha384
    );
}
