use super::*;
use crate::encryption::Aes256GcmCipher;
use zeroize::Zeroizing;

const OLD_V: u32 = 1;
const NEW_V: u32 = 2;

fn cipher_from_seed(seed: u8) -> Arc<dyn Cipher> {
    let mut key = Zeroizing::new([0u8; 32]);
    key[0] = seed;
    key[1] = seed.wrapping_add(7);
    Arc::new(Aes256GcmCipher::new(&key))
}

/// A strict (per-version dispatch) keyring holding both generations.
fn rotating_keyring(old: &Arc<dyn Cipher>, new: &Arc<dyn Cipher>) -> IndexKeyring {
    let ring = IndexKeyring::single_versioned(old.clone(), OLD_V);
    ring.add_generation(NEW_V, new.clone());
    ring
}

fn engine(dir: &Path, old: &Arc<dyn Cipher>, new: &Arc<dyn Cipher>) -> IndexKeyRotation {
    let keyring = rotating_keyring(old, new);
    IndexKeyRotation::new(dir, keyring, OLD_V, old.clone(), NEW_V, new.clone())
}

/// Write an encrypted index file at `path` with `key_version`, containing
/// `plaintext` (CRC-appended so it round-trips like a real index file).
fn write_enc(path: &Path, cipher: &Arc<dyn Cipher>, key_version: u32, plaintext: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let bytes = encrypt_index_bytes_versioned(plaintext, cipher, key_version).unwrap();
    atomic_write(path, &bytes).unwrap();
}

/// Decrypt an encrypted index file through a keyring (dispatch on header).
fn read_enc(path: &Path, keyring: &IndexKeyring) -> Vec<u8> {
    let bytes = std::fs::read(path).unwrap();
    decrypt_index_bytes_with_keyring(&bytes, path, Some(keyring)).unwrap()
}

/// Lay down a realistic set of old-key (v1) encrypted files under
/// `indexes/`, returning (path, plaintext) pairs.
fn seed_old_files(indexes: &Path, old: &Arc<dyn Cipher>) -> Vec<(PathBuf, Vec<u8>)> {
    let files = vec![
        (indexes.join("manifest.idx"), b"MANIFEST-payload-0".to_vec()),
        (
            indexes.join("strings").join("interner.idx"),
            b"interner-payload-1".to_vec(),
        ),
        (
            indexes.join("graph").join("adjacency.idx"),
            b"graph-payload-2".to_vec(),
        ),
        (
            indexes.join("temporal").join("versions.idx"),
            b"temporal-payload-3".to_vec(),
        ),
        (
            indexes.join("vector").join("emb").join("meta.idx"),
            b"vector-meta-4".to_vec(),
        ),
        (
            indexes.join("vector").join("emb").join("current.usearch"),
            b"native-usearch-bytes-5".to_vec(),
        ),
    ];
    for (p, pt) in &files {
        write_enc(p, old, OLD_V, pt);
    }
    files
}

#[test]
fn re_encrypt_advances_all_headers_and_preserves_data() {
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let (old, new) = (cipher_from_seed(0x11), cipher_from_seed(0x22));
    let files = seed_old_files(&indexes, &old);

    let eng = engine(&indexes, &old, &new);
    let prog = eng.re_encrypt(&mut |_| true).unwrap();
    assert_eq!(prog.files_total, files.len());
    assert_eq!(prog.files_reencrypted, files.len());
    assert_eq!(prog.files_skipped, 0);

    // Every file now carries the new key_version and decrypts under new.
    let new_ring = IndexKeyring::single_versioned(new.clone(), NEW_V);
    for (p, pt) in &files {
        assert_eq!(peek_key_version(p).unwrap(), Some(NEW_V));
        assert_eq!(&read_enc(p, &new_ring), pt);
    }
    assert!(eng.status().unwrap().is_fully_rotated());
}

#[test]
fn live_reads_dispatch_on_key_version_in_mixed_state() {
    // Rotate only SOME files, leaving a genuine mix, and assert reads via
    // the keyring return correct data for BOTH old- and new-key files.
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let (old, new) = (cipher_from_seed(0x33), cipher_from_seed(0x44));
    let files = seed_old_files(&indexes, &old);
    let keyring = rotating_keyring(&old, &new);

    // Stop after 3 files: a real mix of old and new on disk.
    let eng = IndexKeyRotation::new(
        &indexes,
        keyring.clone(),
        OLD_V,
        old.clone(),
        NEW_V,
        new.clone(),
    );
    let mut done = 0;
    eng.re_encrypt(&mut |_| {
        done += 1;
        done < 3
    })
    .unwrap();

    let status = eng.status().unwrap();
    assert!(
        status.at_current > 0 && status.at_old > 0,
        "expected a mix: {status:?}"
    );

    // Every file still reads correctly through the dispatching keyring,
    // regardless of which key encrypted it.
    for (p, pt) in &files {
        assert_eq!(
            &read_enc(p, &keyring),
            pt,
            "mixed-state read failed for {p:?}"
        );
    }
}

#[test]
fn re_encrypt_is_idempotent_and_resumable() {
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let (old, new) = (cipher_from_seed(0x55), cipher_from_seed(0x66));
    let files = seed_old_files(&indexes, &old);

    let eng = engine(&indexes, &old, &new);
    // First pass: stop after 2 files (simulated crash).
    let mut n = 0;
    eng.re_encrypt(&mut |_| {
        n += 1;
        n < 2
    })
    .unwrap();
    assert!(!eng.status().unwrap().is_fully_rotated());

    // Resume: re-run the same pass; it must finish and SKIP already-done.
    let prog = eng.re_encrypt(&mut |_| true).unwrap();
    assert!(
        prog.files_skipped >= 1,
        "resume must skip already-rotated files"
    );
    assert_eq!(prog.files_reencrypted + prog.files_skipped, files.len());
    assert!(eng.status().unwrap().is_fully_rotated());
    // A third pass is a pure no-op (all skipped) — idempotent.
    let again = eng.re_encrypt(&mut |_| true).unwrap();
    assert_eq!(again.files_reencrypted, 0);
    assert_eq!(again.files_skipped, files.len());
}

#[test]
fn complete_refuses_until_full_pass_then_retires_old() {
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let (old, new) = (cipher_from_seed(0x77), cipher_from_seed(0x88));
    seed_old_files(&indexes, &old);
    let keyring = rotating_keyring(&old, &new);
    let eng = IndexKeyRotation::new(
        &indexes,
        keyring.clone(),
        OLD_V,
        old.clone(),
        NEW_V,
        new.clone(),
    );

    // Partial: complete must refuse.
    let mut n = 0;
    eng.re_encrypt(&mut |_| {
        n += 1;
        n < 2
    })
    .unwrap();
    assert!(matches!(
        eng.complete().unwrap_err(),
        RotationError::OldKeyFilesRemain { .. }
    ));

    // Full pass, then complete succeeds and the old generation is retired.
    eng.re_encrypt(&mut |_| true).unwrap();
    eng.complete().unwrap();
    // After retiring old, the keyring no longer holds the old version.
    assert_eq!(keyring.current_version(), NEW_V);
    assert!(!keyring.has_version(OLD_V));
}

#[test]
fn cancel_rolls_back_to_old_key() {
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let (old, new) = (cipher_from_seed(0x99), cipher_from_seed(0xAA));
    let files = seed_old_files(&indexes, &old);
    let keyring = rotating_keyring(&old, &new);
    let eng = IndexKeyRotation::new(
        &indexes,
        keyring.clone(),
        OLD_V,
        old.clone(),
        NEW_V,
        new.clone(),
    );

    // Migrate a few, then cancel: all files return to the old key.
    let mut n = 0;
    eng.re_encrypt(&mut |_| {
        n += 1;
        n < 3
    })
    .unwrap();
    eng.cancel().unwrap();

    let old_ring = IndexKeyring::single_versioned(old.clone(), OLD_V);
    for (p, pt) in &files {
        assert_eq!(peek_key_version(p).unwrap(), Some(OLD_V));
        assert_eq!(&read_enc(p, &old_ring), pt);
    }
    assert_eq!(keyring.current_version(), OLD_V);
}

#[test]
fn foreign_key_file_at_new_version_wedges_verify_and_complete() {
    // Issue #488 P0.3: a file stamped with the NEW key_version but encrypted
    // under a THIRD (foreign) key — as an interrupted second rotation would
    // leave — must NOT be treated as already-migrated. verify_complete and
    // complete must refuse (ForeignKeyVersionFile), never retire the old key.
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let (old, new) = (cipher_from_seed(0xD0), cipher_from_seed(0xD1));
    let foreign = cipher_from_seed(0xEE); // neither old nor new

    // A normal old-key file plus a file stamped NEW_V but written by the
    // foreign key.
    write_enc(&indexes.join("normal.idx"), &old, OLD_V, b"payload-normal");
    write_enc(
        &indexes.join("foreign.idx"),
        &foreign,
        NEW_V,
        b"payload-foreign",
    );

    let eng = engine(&indexes, &old, &new);
    // Full forward pass: the old-key file re-encrypts fine, but the
    // foreign-key file (already at NEW_V number) is detected on the skip
    // path and wedges.
    let err = eng.re_encrypt(&mut |_| true).unwrap_err();
    assert!(
        matches!(err, RotationError::ForeignKeyVersionFile { .. }),
        "expected ForeignKeyVersionFile, got {err:?}"
    );

    // verify_complete independently refuses (key-identity, not number).
    let verr = eng.verify_complete().unwrap_err();
    assert!(
        matches!(verr, RotationError::ForeignKeyVersionFile { .. }),
        "verify_complete must wedge on a foreign-key new-version file, got {verr:?}"
    );

    // complete() must therefore refuse and NOT retire the old generation.
    assert!(eng.complete().is_err());
    assert!(
        eng.status().is_ok(),
        "engine still holds both generations after refusal"
    );
}

#[test]
fn plaintext_files_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let (old, new) = (cipher_from_seed(0x01), cipher_from_seed(0x02));
    seed_old_files(&indexes, &old);
    // A legacy plaintext file (no AEIX header) is not enumerated/rotated.
    let plain = indexes.join("legacy.idx");
    std::fs::write(&plain, b"\x00plaintext-not-encrypted").unwrap();

    let eng = engine(&indexes, &old, &new);
    let status_before = eng.status().unwrap();
    assert_eq!(
        status_before.plaintext, 0,
        "plaintext file is not enumerated"
    );
    eng.re_encrypt(&mut |_| true).unwrap();
    // The plaintext file is untouched.
    assert_eq!(
        std::fs::read(&plain).unwrap(),
        b"\x00plaintext-not-encrypted"
    );
}

// ── Issue #3618: manifest-/index-body decrypt probe ──────────────

#[test]
fn verify_decryptable_passes_with_correct_key() {
    // Files written and probed with the SAME key: every probed body
    // authenticates, nothing fails.
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let good = cipher_from_seed(0x11);

    write_enc(
        &indexes.join("manifest.idx"),
        &good,
        OLD_V,
        b"MANIFEST-body-0",
    );
    write_enc(
        &indexes.join("graph").join("adjacency.idx"),
        &good,
        OLD_V,
        b"graph-body-1",
    );

    let ring = IndexKeyring::single_versioned(good.clone(), OLD_V);
    let eng = IndexKeyRotation::new(&indexes, ring, OLD_V, good.clone(), OLD_V, good.clone());

    let report = eng.verify_decryptable().unwrap();
    assert!(
        report.decrypt_failed.is_empty(),
        "correct key must decrypt every probed body: {report:?}"
    );
    assert!(
        report.decrypted_ok > 0,
        "at least one body must be probed and decrypt: {report:?}"
    );
    assert!(report.all_decrypted());
}

#[test]
fn verify_decryptable_catches_same_version_wrong_key() {
    // THE core red test (Issue #3618): a wrong key that shares the SAME
    // key_version number passes header classification (status()) but MUST be
    // caught by the body decrypt probe.
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let good = cipher_from_seed(0x11); // key material X
    let wrong = cipher_from_seed(0x99); // DIFFERENT key material Y

    // Bodies written by the GOOD key at key_version 1.
    write_enc(
        &indexes.join("manifest.idx"),
        &good,
        OLD_V,
        b"MANIFEST-body",
    );
    write_enc(
        &indexes.join("graph").join("adjacency.idx"),
        &good,
        OLD_V,
        b"graph-body",
    );

    // Engine holds the WRONG key at the SAME version 1.
    let wrong_ring = IndexKeyring::single_versioned(wrong.clone(), OLD_V);
    let eng = IndexKeyRotation::new(
        &indexes,
        wrong_ring,
        OLD_V,
        wrong.clone(),
        OLD_V,
        wrong.clone(),
    );

    // (a) Header classification PASSES — this is the bug: the version number
    // matches, so status() sees only "current" files and nothing unknown.
    let status = eng.status().unwrap();
    assert!(
        status.at_current > 0,
        "header classification should see current-version files: {status:?}"
    );
    assert_eq!(
        status.unknown, 0,
        "header classification cannot detect the wrong key: {status:?}"
    );

    // (b) The body decrypt probe CATCHES it: nothing authenticates under the
    // wrong key.
    let report = eng.verify_decryptable().unwrap();
    assert!(
        !report.decrypt_failed.is_empty(),
        "decrypt probe must flag the wrong key: {report:?}"
    );
    assert_eq!(
        report.decrypted_ok, 0,
        "no body can decrypt under the wrong key: {report:?}"
    );
    assert!(!report.all_decrypted());
}

#[test]
fn verify_decryptable_ignores_plaintext_files() {
    // A legacy plaintext (non-AEIX) file is counted as plaintext, never as a
    // decrypt failure.
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let good = cipher_from_seed(0x11);

    write_enc(
        &indexes.join("manifest.idx"),
        &good,
        OLD_V,
        b"MANIFEST-body",
    );
    std::fs::create_dir_all(&indexes).unwrap();
    std::fs::write(indexes.join("legacy.idx"), b"\x00plaintext-not-encrypted").unwrap();

    let ring = IndexKeyring::single_versioned(good.clone(), OLD_V);
    let eng = IndexKeyRotation::new(&indexes, ring, OLD_V, good.clone(), OLD_V, good.clone());

    let report = eng.verify_decryptable().unwrap();
    assert_eq!(
        report.plaintext, 1,
        "the plaintext file must be counted as plaintext: {report:?}"
    );
    assert!(
        report.decrypt_failed.is_empty(),
        "a plaintext file is not a decrypt failure: {report:?}"
    );
    assert!(
        report.decrypted_ok >= 1,
        "the encrypted manifest must still be probed and decrypt: {report:?}"
    );
}

#[test]
fn verify_decryptable_catches_wrong_key_in_one_of_multiple_generations() {
    // Multi-generation coverage: bodies exist at BOTH key_version 1 and 2.
    // The keyring holds the CORRECT v1 cipher but a WRONG v2 cipher (same
    // version slot, different key bytes). The per-key-version dedup probes one
    // representative body per generation, so the v1 files decrypt while the v2
    // representative fails — exactly what would happen if a later generation's
    // configured key were wrong.
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let good_v1 = cipher_from_seed(0x11); // correct v1 key material
    let good_v2 = cipher_from_seed(0x22); // the key that actually wrote v2 files
    let wrong_v2 = cipher_from_seed(0x99); // different bytes, same version slot

    // v1 bodies (manifest + one file) written by the good v1 key.
    write_enc(
        &indexes.join("manifest.idx"),
        &good_v1,
        OLD_V,
        b"MANIFEST-v1",
    );
    write_enc(
        &indexes.join("graph").join("adjacency.idx"),
        &good_v1,
        OLD_V,
        b"graph-v1",
    );
    // v2 bodies written by the good v2 key (a later generation on disk).
    write_enc(
        &indexes.join("vector").join("emb").join("meta.idx"),
        &good_v2,
        NEW_V,
        b"vector-v2",
    );

    // Keyring: correct v1, WRONG v2.
    let ring = IndexKeyring::single_versioned(good_v1.clone(), OLD_V);
    ring.add_generation(NEW_V, wrong_v2.clone());
    let eng = IndexKeyRotation::new(
        &indexes,
        ring,
        OLD_V,
        good_v1.clone(),
        NEW_V,
        wrong_v2.clone(),
    );

    let report = eng.verify_decryptable().unwrap();
    assert!(
        !report.decrypt_failed.is_empty(),
        "the v2 representative under the wrong key must fail: {report:?}"
    );
    assert!(
        report.decrypted_ok >= 1,
        "the v1 files must still decrypt under the correct v1 key: {report:?}"
    );
}

#[test]
fn verify_decryptable_always_probes_manifest() {
    // Bounded-cost design: the manifest is ALWAYS probed, plus the first file
    // (sorted) of each distinct key_version. With three same-version files —
    // one sorting before `manifest.idx`, the manifest, one sorting after —
    // the probe hits exactly two: `aaa.idx` (first-of-version) and the
    // always-probed manifest; `zzz.idx` (a third same-version body) is
    // intentionally NOT probed.
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let good = cipher_from_seed(0x11);

    write_enc(&indexes.join("aaa.idx"), &good, OLD_V, b"aaa-body");
    write_enc(
        &indexes.join("manifest.idx"),
        &good,
        OLD_V,
        b"MANIFEST-body",
    );
    write_enc(&indexes.join("zzz.idx"), &good, OLD_V, b"zzz-body");

    let ring = IndexKeyring::single_versioned(good.clone(), OLD_V);
    let eng = IndexKeyRotation::new(&indexes, ring, OLD_V, good.clone(), OLD_V, good.clone());

    let report = eng.verify_decryptable().unwrap();
    assert_eq!(
        report.probed, 2,
        "expected manifest + aaa.idx probed, zzz.idx skipped: {report:?}"
    );
    assert!(
        report.all_decrypted(),
        "all probed bodies decrypt: {report:?}"
    );
}

#[test]
fn verify_decryptable_empty_or_missing_manifest_is_pass() {
    let good = cipher_from_seed(0x11);

    // (a) Non-existent indexes dir: the exists() guard means nothing is
    // walked; the probe returns a clean pass (no panic).
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("does-not-exist");
    let ring = IndexKeyring::single_versioned(good.clone(), OLD_V);
    let eng = IndexKeyRotation::new(&missing, ring, OLD_V, good.clone(), OLD_V, good.clone());
    let report = eng.verify_decryptable().unwrap();
    assert_eq!(
        report.probed, 0,
        "nothing to probe in a missing dir: {report:?}"
    );
    assert!(report.decrypt_failed.is_empty());
    assert!(report.all_decrypted());

    // (b) Encrypted non-manifest files but NO manifest.idx: still a pass — the
    // first-of-version representative is probed and decrypts.
    let dir2 = tempfile::tempdir().unwrap();
    let indexes = dir2.path().join("indexes");
    write_enc(
        &indexes.join("graph").join("adjacency.idx"),
        &good,
        OLD_V,
        b"graph-body",
    );
    let ring2 = IndexKeyring::single_versioned(good.clone(), OLD_V);
    let eng2 = IndexKeyRotation::new(&indexes, ring2, OLD_V, good.clone(), OLD_V, good.clone());
    let report2 = eng2.verify_decryptable().unwrap();
    assert!(
        report2.decrypt_failed.is_empty(),
        "no manifest present is not a failure: {report2:?}"
    );
    assert!(report2.all_decrypted());
}

#[test]
fn nonce_uniqueness_under_new_key() {
    // Re-encrypting many files under the new key must produce distinct
    // nonces (fresh per call); no nonce is copied from the old ciphertext.
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let (old, new) = (cipher_from_seed(0xC0), cipher_from_seed(0xC1));
    // Many files with identical plaintext (worst case for nonce reuse).
    let mut paths = Vec::new();
    for i in 0..25 {
        let p = indexes.join(format!("f{i}.idx"));
        write_enc(&p, &old, OLD_V, b"identical-plaintext");
        paths.push(p);
    }
    let eng = engine(&indexes, &old, &new);
    eng.re_encrypt(&mut |_| true).unwrap();

    // AES-256-GCM wire format after the 10-byte header is [nonce(12)]...
    use std::collections::HashSet;
    let mut nonces = HashSet::new();
    for p in &paths {
        let raw = std::fs::read(p).unwrap();
        let nonce = raw[ENC_HEADER_LEN..ENC_HEADER_LEN + 12].to_vec();
        assert!(
            nonces.insert(nonce),
            "duplicate nonce under new key for {p:?}"
        );
    }
    assert_eq!(nonces.len(), paths.len());
}

// ── #3616 PR4 disable: AEIX → plaintext unwrap (inverse of the enable wrap) ──

/// Lay down a realistic set of BARE (plaintext) index files under `indexes/`,
/// returning (path, plaintext) pairs — the plaintext-at-rest an enable wraps.
fn seed_plain_files(indexes: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let files = vec![
        (indexes.join("manifest.idx"), b"MANIFEST-payload-0".to_vec()),
        (
            indexes.join("strings").join("interner.idx"),
            b"interner-payload-1".to_vec(),
        ),
        (
            indexes.join("graph").join("adjacency.idx"),
            b"graph-payload-2".to_vec(),
        ),
        (
            indexes.join("temporal").join("versions.idx"),
            b"temporal-payload-3".to_vec(),
        ),
        (
            indexes.join("vector").join("emb").join("meta.idx"),
            b"vector-meta-4".to_vec(),
        ),
        (
            indexes.join("vector").join("emb").join("current.usearch"),
            b"native-usearch-bytes-5".to_vec(),
        ),
    ];
    for (p, pt) in &files {
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        atomic_write(p, pt).unwrap();
    }
    files
}

/// The exact enable→disable round-trip: wrap a bare index dir to `AEIX`, then
/// unwrap back to plaintext, and assert every file is byte-identical to the
/// original AND no longer carries the `AEIX` header.
#[test]
fn unwrap_restores_byte_identical_plaintext_after_wrap() {
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let cipher = cipher_from_seed(0x5A);
    let files = seed_plain_files(&indexes);

    // Forward: bare → AEIX (the enable wrap pass).
    let wrap = wrap_plaintext_index_dir(&indexes, &cipher, OLD_V).unwrap();
    assert_eq!(wrap.files_total, files.len());
    assert_eq!(wrap.files_wrapped, files.len());
    for (p, _) in &files {
        assert!(
            is_encrypted_index(&std::fs::read(p).unwrap()),
            "every file is AEIX after wrap: {p:?}"
        );
    }

    // Inverse: AEIX → bare (the disable unwrap pass).
    let unwrap = unwrap_encrypted_index_dir(&indexes, &cipher).unwrap();
    assert_eq!(unwrap.files_total, files.len());
    assert_eq!(
        unwrap.files_unwrapped,
        files.len(),
        "every AEIX file unwrapped"
    );
    assert_eq!(unwrap.files_skipped, 0);

    for (p, original) in &files {
        let after = std::fs::read(p).unwrap();
        assert!(
            !is_encrypted_index(&after),
            "AEIX header flips false after unwrap: {p:?}"
        );
        assert_eq!(
            &after, original,
            "byte-identical plaintext round-trip: {p:?}"
        );
    }
}

/// An empty / nonexistent indexes dir is a clean no-op (mirrors the wrap side).
#[test]
fn unwrap_empty_dir_is_noop() {
    let dir = tempfile::tempdir().unwrap();
    let cipher = cipher_from_seed(0x01);

    // Nonexistent dir.
    let missing = dir.path().join("does-not-exist");
    let prog = unwrap_encrypted_index_dir(&missing, &cipher).unwrap();
    assert_eq!(prog, UnwrapProgress::default());

    // Existent but empty dir.
    let empty = dir.path().join("indexes");
    std::fs::create_dir_all(&empty).unwrap();
    let prog = unwrap_encrypted_index_dir(&empty, &cipher).unwrap();
    assert_eq!(prog, UnwrapProgress::default());
}

/// A dir that is ALREADY plaintext: unwrap skips every file, rewrites nothing,
/// and leaves the bytes untouched (idempotent / already-disabled).
#[test]
fn unwrap_already_plaintext_is_noop() {
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let cipher = cipher_from_seed(0x02);
    let files = seed_plain_files(&indexes);

    let prog = unwrap_encrypted_index_dir(&indexes, &cipher).unwrap();
    assert_eq!(prog.files_total, files.len());
    assert_eq!(prog.files_unwrapped, 0, "nothing to unwrap");
    assert_eq!(prog.files_skipped, files.len(), "every bare file skipped");

    for (p, original) in &files {
        assert_eq!(
            &std::fs::read(p).unwrap(),
            original,
            "bytes untouched: {p:?}"
        );
    }
}

/// A genuine MIX of AEIX + bare files (a resumed / partial pass): unwrap
/// decrypts only the AEIX files, skips the already-bare ones, and every file
/// ends up plaintext.
#[test]
fn unwrap_mixed_only_touches_encrypted() {
    let dir = tempfile::tempdir().unwrap();
    let indexes = dir.path().join("indexes");
    let cipher = cipher_from_seed(0x03);
    let files = seed_plain_files(&indexes);

    // Wrap the WHOLE dir, then roll TWO files back to bare to fake a partial
    // (interrupted) unwrap — a genuine mix on disk.
    wrap_plaintext_index_dir(&indexes, &cipher, OLD_V).unwrap();
    let bare_again: Vec<&(PathBuf, Vec<u8>)> = files.iter().take(2).collect();
    for (p, original) in &bare_again {
        atomic_write(p, original).unwrap();
        assert!(!is_encrypted_index(&std::fs::read(p).unwrap()));
    }

    let prog = unwrap_encrypted_index_dir(&indexes, &cipher).unwrap();
    assert_eq!(prog.files_total, files.len());
    assert_eq!(
        prog.files_unwrapped,
        files.len() - 2,
        "only the still-AEIX files are unwrapped"
    );
    assert_eq!(
        prog.files_skipped, 2,
        "the two already-bare files are skipped"
    );

    for (p, original) in &files {
        let after = std::fs::read(p).unwrap();
        assert!(
            !is_encrypted_index(&after),
            "all plaintext after unwrap: {p:?}"
        );
        assert_eq!(&after, original, "byte-identical: {p:?}");
    }
}

/// Two sorted files, the manifest and one data file, under one key.
fn seed_sorted_files(indexes: &Path, cipher: &Arc<dyn Cipher>, key_version: u32) {
    use crate::storage::sorted_files::disk::RealDisk;
    use crate::storage::sorted_files::record::{Batch, Kind};
    use crate::storage::sorted_files::store::SortedStore;

    let disk = RealDisk::new(indexes.join("sorted")).unwrap();
    let ring = IndexKeyring::single_versioned(cipher.clone(), key_version);
    let store = SortedStore::open(Box::new(disk), Some(ring)).unwrap();
    let mut batch = Batch::default();
    batch.put_current(Kind::Node, 1, b"a record".to_vec());
    store.save(batch, 1).unwrap();
}

#[test]
fn sorted_files_count_in_the_status_and_stop_the_end_of_a_rotation() {
    let (old, new) = (cipher_from_seed(0x11), cipher_from_seed(0x22));
    let status = |key_version| {
        let dir = tempfile::tempdir().unwrap();
        seed_sorted_files(dir.path(), &old, key_version);
        let engine = engine(dir.path(), &old, &new);
        (engine.status().unwrap(), engine.verify_complete())
    };

    let (at_old, complete) = status(OLD_V);
    assert_eq!(
        (at_old.at_old, at_old.at_current, at_old.unknown),
        (2, 0, 0)
    );
    assert!(matches!(
        complete,
        Err(RotationError::OldKeyFilesRemain { remaining: 2 })
    ));
    let (at_new, complete) = status(NEW_V);
    assert_eq!(
        (at_new.at_old, at_new.at_current, at_new.unknown),
        (0, 2, 0)
    );
    complete.unwrap();
    let (other, complete) = status(9);
    assert_eq!((other.at_old, other.at_current, other.unknown), (0, 0, 2));
    assert!(complete.is_err());
}

#[test]
fn the_decrypt_probe_reads_one_sorted_file_of_each_key() {
    let (good, wrong) = (cipher_from_seed(0x11), cipher_from_seed(0x33));
    let dir = tempfile::tempdir().unwrap();
    seed_sorted_files(dir.path(), &good, OLD_V);
    let probe = |cipher: &Arc<dyn Cipher>| {
        engine(dir.path(), cipher, cipher)
            .verify_decryptable()
            .unwrap()
    };
    let right = probe(&good);
    assert_eq!((right.probed, right.decrypted_ok), (1, 1));
    assert!(right.all_decrypted());
    let report = probe(&wrong);
    assert_eq!((report.probed, report.decrypt_failed.len()), (1, 1));
}
