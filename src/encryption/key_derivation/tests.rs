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
    let kd = KeyDerivation::new(mek.clone());

    let dek1 = kd.derive_dek("wal").unwrap();
    let dek2 = kd.derive_dek("wal").unwrap();
    assert_eq!(dek1.as_ref(), dek2.as_ref());
}

#[test]
fn different_components_different_deks() {
    let mek = random_mek();
    let kd = KeyDerivation::new(mek);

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
    let kd1 = KeyDerivation::new(mek1);
    let kd2 = KeyDerivation::new(mek2);

    let dek1 = kd1.derive_wal_dek().unwrap();
    let dek2 = kd2.derive_wal_dek().unwrap();
    assert_ne!(dek1.as_ref(), dek2.as_ref());
}

#[test]
fn custom_component_works() {
    let mek = random_mek();
    let kd = KeyDerivation::new(mek);

    let dek = kd.derive_dek("my-custom-component").unwrap();
    assert_eq!(dek.as_ref().len(), 32);
}

#[test]
fn dek_is_32_bytes() {
    let mek = random_mek();
    let kd = KeyDerivation::new(mek);

    assert_eq!(kd.derive_wal_dek().unwrap().as_ref().len(), 32);
    assert_eq!(kd.derive_index_dek().unwrap().as_ref().len(), 32);
    assert_eq!(kd.derive_cold_dek().unwrap().as_ref().len(), 32);
    assert_eq!(kd.derive_checkpoint_dek().unwrap().as_ref().len(), 32);
}
