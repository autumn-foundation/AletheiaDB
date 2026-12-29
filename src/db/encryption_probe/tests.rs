use super::*;
use crate::encryption::factory::create_cipher;
use crate::encryption::wal_encryption::encrypt_wal_payload;
use crate::storage::index_persistence::common::encrypt_index_bytes_versioned;
use std::fs;
use tempfile::TempDir;
use zeroize::Zeroizing;

const AES: Algorithm = Algorithm::Aes256Gcm;
const CHACHA: Algorithm = Algorithm::ChaCha20Poly1305;

fn cipher(algorithm: Algorithm, key: u8) -> Arc<dyn Cipher> {
    Arc::from(create_cipher(algorithm, &Zeroizing::new([key; 32])))
}

/// A data directory with a WAL and an index directory.
struct Dirs(TempDir);

impl Dirs {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("wal")).unwrap();
        fs::create_dir(dir.path().join("indexes")).unwrap();
        Self(dir)
    }

    fn wal(&self) -> std::path::PathBuf {
        self.0.path().join("wal")
    }

    fn indexes(&self) -> std::path::PathBuf {
        self.0.path().join("indexes")
    }

    /// A segment with one frame. The payload does not have to be an entry.
    fn segment(self, id: u32, cipher: &Arc<dyn Cipher>) -> Self {
        let frame = encrypt_wal_payload(&[1; 60], cipher).unwrap();
        let mut bytes = b"GWAL\x10\x01\0\0\0".to_vec();
        bytes.extend((frame.len() as u32).to_le_bytes());
        bytes.extend(frame);
        fs::write(self.wal().join(format!("{id}.log")), bytes).unwrap();
        self
    }

    fn index(self, name: &str, cipher: &Arc<dyn Cipher>, key_version: u32) -> Self {
        let bytes = encrypt_index_bytes_versioned(b"index", cipher, key_version).unwrap();
        fs::write(self.indexes().join(name), bytes).unwrap();
        self
    }

    fn choose(&self, configured: Algorithm) -> Algorithm {
        choose_algorithm(configured, &self.wal(), Some(&self.indexes()), &|a| {
            cipher(a, 1)
        })
    }

    fn check(&self, cipher: &Arc<dyn Cipher>) -> Result<()> {
        check_key(&self.wal(), &self.indexes(), 1, cipher, cipher)
    }
}

#[test]
fn auto_takes_the_cipher_that_reads_the_wal() {
    for (written, other) in [(AES, CHACHA), (CHACHA, AES)] {
        let dirs = Dirs::new()
            .segment(1, &cipher(written, 1))
            .segment(2, &cipher(other, 1))
            .index("a.idx", &cipher(other, 1), 1);
        assert_eq!(dirs.choose(Algorithm::Auto), written);
        assert_eq!(dirs.choose(other), other, "a named algorithm wins");
    }
}

#[test]
fn auto_takes_the_cipher_in_the_index_header_when_no_wal_entry_is_readable() {
    for written in [AES, CHACHA] {
        let dirs = Dirs::new().index("a.idx", &cipher(written, 1), 1);
        assert_eq!(dirs.choose(Algorithm::Auto), written);
        let dirs = dirs.segment(1, &cipher(AES, 9));
        assert_eq!(dirs.choose(Algorithm::Auto), written);
    }
}

#[test]
fn auto_uses_the_cpu_choice_when_the_files_say_nothing() {
    let dirs = Dirs::new();
    // Not an encrypted segment, an empty one, and one with no whole frame.
    fs::write(dirs.wal().join("1.log"), b"GWAL\x01rest").unwrap();
    fs::write(dirs.wal().join("2.log"), b"").unwrap();
    fs::write(dirs.wal().join("3.log"), b"GWAL\x10\x01\0\0\0\xFF\0\0\0ab").unwrap();
    fs::write(dirs.wal().join("4.log"), b"GWAL\x10\x01\0\0\0\0\0\0\0").unwrap();
    fs::write(dirs.indexes().join("plain.idx"), b"not encrypted at all").unwrap();
    assert_eq!(first_encrypted_frames(&dirs.wal()).count(), 0);
    assert_eq!(dirs.choose(Algorithm::Auto), Algorithm::Auto.resolve());
    dirs.check(&cipher(AES, 1)).expect("nothing to check");
}

#[test]
fn the_key_passes_when_it_reads_an_index_file_or_the_wal() {
    let (key, other) = (cipher(AES, 1), cipher(AES, 2));
    Dirs::new()
        .index("a.idx", &other, 1)
        .index("b.idx", &key, 1)
        .check(&key)
        .expect("reads one index file");
    Dirs::new()
        .index("a.idx", &other, 1)
        .segment(1, &other)
        .segment(2, &key)
        .check(&key)
        .expect("reads the WAL");
}

#[test]
fn an_index_file_of_another_key_generation_does_not_count() {
    let (key, next) = (cipher(AES, 1), cipher(AES, 2));
    let dirs = Dirs::new().index("a.idx", &next, 2);
    dirs.check(&key).expect("an interrupted rotation");
    dirs.index("b.idx", &next, 1)
        .check(&key)
        .expect_err("same generation, other key");
}

#[test]
fn a_refusal_names_its_cause() {
    let dirs = Dirs::new().index("a.idx", &cipher(AES, 1), 1);
    let wrong_key = dirs.check(&cipher(AES, 2)).unwrap_err().to_string();
    assert!(wrong_key.contains("is not the key"), "{wrong_key}");

    let wrong_cipher = dirs.check(&cipher(CHACHA, 1)).unwrap_err().to_string();
    assert!(
        wrong_cipher.contains("with aes-256-gcm, and this open uses chacha20-poly1305"),
        "{wrong_cipher}"
    );
    assert!(config_name(9).contains("id 9"));
}
