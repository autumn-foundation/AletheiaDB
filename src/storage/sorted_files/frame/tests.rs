use std::sync::Arc;

use super::*;
use crate::encryption::cipher::Aes256GcmCipher;

fn ring(key: u8) -> IndexKeyring {
    IndexKeyring::single(Arc::new(Aes256GcmCipher::new(&zeroize::Zeroizing::new(
        [key; 32],
    ))))
}

fn place(file: u64, offset: u64) -> Place {
    Place {
        section: Section::Records,
        file,
        offset,
    }
}

fn open(bytes: &[u8], at: Place, keyring: Option<&IndexKeyring>) -> Result<Vec<u8>> {
    unseal(bytes, at, keyring, Path::new("f"))
}

#[test]
fn a_block_comes_back_with_and_without_a_key() {
    let ring = ring(1);
    for plain in [&b""[..], b"short", &[7; 5000]] {
        for keyring in [None, Some(&ring)] {
            let sealed = Sealer::new(keyring)
                .unwrap()
                .seal(plain, place(3, 9))
                .unwrap();
            assert_eq!(open(&sealed, place(3, 9), keyring).unwrap(), plain);
        }
    }
}

#[test]
fn every_changed_bit_is_noticed() {
    let ring = ring(1);
    for keyring in [None, Some(&ring)] {
        let sealed = Sealer::new(keyring)
            .unwrap()
            .seal(&[7; 90], place(3, 9))
            .unwrap();
        for bit in 0..sealed.len() * 8 {
            let mut bad = sealed.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert!(open(&bad, place(3, 9), keyring).is_err(), "bit {bit}");
        }
        for len in 0..sealed.len() {
            assert!(open(&sealed[..len], place(3, 9), keyring).is_err());
        }
    }
}

#[test]
fn a_block_opens_only_in_its_own_place() {
    let sealed = Sealer::new(None)
        .unwrap()
        .seal(b"abc", place(3, 9))
        .unwrap();
    assert!(open(&sealed, place(4, 9), None).is_err());
    assert!(open(&sealed, place(3, 10), None).is_err());
}

#[test]
fn the_cipher_also_checks_the_place() {
    // An attacker can write a new checksum, but not a new tag.
    let ring = ring(1);
    let mut moved = Sealer::new(Some(&ring))
        .unwrap()
        .seal(b"abc", place(3, 9))
        .unwrap();
    let content = moved.len() - CRC_LEN;
    let crc = checksum(place(4, 9), &moved[..content]);
    moved[content..].copy_from_slice(&crc.to_le_bytes());
    let error = open(&moved, place(4, 9), Some(&ring)).unwrap_err();
    let IndexPersistenceError::Corrupted { source, .. } = error else {
        panic!("{error}");
    };
    assert!(source.to_string().contains("Decryption failed"), "{source}");
}

#[test]
fn an_encrypted_block_needs_its_key() {
    let sealed = Sealer::new(Some(&ring(1)))
        .unwrap()
        .seal(b"abc", place(3, 9))
        .unwrap();
    assert!(open(&sealed, place(3, 9), None).is_err());
    assert!(open(&sealed, place(3, 9), Some(&ring(2))).is_err());
}
