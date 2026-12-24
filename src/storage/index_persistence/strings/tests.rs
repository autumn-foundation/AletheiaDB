use super::*;
use crc32fast::Hasher;
use std::fs;
use tempfile::tempdir;

#[test]
fn test_string_interner_round_trip() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("interner.idx");

    // Intern some strings
    let _idx1 = GLOBAL_INTERNER.intern("test_string_1").unwrap();
    let _idx2 = GLOBAL_INTERNER.intern("test_string_2").unwrap();
    let _idx3 = GLOBAL_INTERNER.intern("test_string_3").unwrap();

    // Save
    save_string_interner(&path).unwrap();

    // Load
    let loaded = load_string_interner(&path).unwrap();

    assert_eq!(loaded.magic, INTERNER_MAGIC);
    assert!(loaded.strings.contains(&"test_string_1".to_string()));
    assert!(loaded.strings.contains(&"test_string_2".to_string()));
    assert!(loaded.strings.contains(&"test_string_3".to_string()));
}

#[test]
fn test_string_interner_encrypted_round_trip() {
    use crate::encryption::Aes256GcmCipher;
    use zeroize::Zeroizing;

    let dir = tempdir().unwrap();
    let path = dir.path().join("interner.idx");
    let cipher: Arc<dyn Cipher> = {
        let mut key = Zeroizing::new([0u8; 32]);
        key[1] = 0x33;
        Arc::new(Aes256GcmCipher::new(&key))
    };

    let s = format!("enc_str_{}", std::process::id());
    GLOBAL_INTERNER.intern(&s).unwrap();

    save_string_interner_with_cipher(&path, Some(&cipher)).unwrap();
    assert!(super::super::common::is_encrypted_index(
        &fs::read(&path).unwrap()
    ));

    let loaded = load_string_interner_with_cipher(&path, Some(&cipher)).unwrap();
    assert!(loaded.strings.contains(&s));

    // Fails closed without a cipher.
    assert!(load_string_interner_with_cipher(&path, None).is_err());
}

#[test]
fn test_invalid_magic_rejected() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("bad.idx");

    // Write garbage with valid CRC32
    let bad_data = StringInternerData {
        magic: *b"BAAD",
        version: 1,
        string_count: 0,
        strings: vec![],
    };
    let encoded = bitcode::encode(&bad_data);

    // Calculate valid CRC32 for the bad data
    let mut hasher = Hasher::new();
    hasher.update(&encoded);
    let checksum = hasher.finalize();
    let mut data_with_checksum = encoded;
    data_with_checksum.extend_from_slice(&checksum.to_le_bytes());

    fs::write(&path, data_with_checksum).unwrap();

    // Should fail on magic validation
    let result = load_string_interner(&path);
    assert!(matches!(
        result,
        Err(IndexPersistenceError::InvalidMagic { .. })
    ));
}

#[test]
fn test_crc_corruption_detected() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("interner.idx");

    // Save valid data
    let _idx1 = GLOBAL_INTERNER.intern("corruption_test").unwrap();
    save_string_interner(&path).unwrap();

    // Corrupt the data (change a byte in the middle)
    let mut bytes = fs::read(&path).unwrap();
    bytes[10] ^= 0xFF; // Flip all bits in one byte
    fs::write(&path, bytes).unwrap();

    // Loading should fail with corruption error
    let result = load_string_interner(&path);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("Index file corrupted"));
}

#[test]
fn test_truncated_file_detected() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("interner.idx");

    // Write a file that's too small
    fs::write(&path, b"ab").unwrap();

    let result = load_string_interner(&path);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("Index file corrupted"));
}

#[test]
fn test_string_count_limit_dos_protection() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("interner.idx");

    // Create data with excessive string count
    let bad_data = StringInternerData {
        magic: INTERNER_MAGIC,
        version: MANIFEST_VERSION,
        string_count: super::super::MAX_STRING_COUNT + 1,
        strings: vec!["test".to_string()],
    };

    let encoded = bitcode::encode(&bad_data);

    // Calculate valid CRC32 for the bad data
    let mut hasher = Hasher::new();
    hasher.update(&encoded);
    let checksum = hasher.finalize();
    let mut data_with_checksum = encoded;
    data_with_checksum.extend_from_slice(&checksum.to_le_bytes());

    fs::write(&path, data_with_checksum).unwrap();

    // Loading should fail with size limit error
    let result = load_string_interner(&path);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("Size limit exceeded"));
    assert!(err.to_string().contains("String count"));
}

/// Regression (configurable interner cap, finding 5): the load validator's
/// effective cap is `max(MAX_STRING_COUNT, GLOBAL_INTERNER.max_capacity())`,
/// so a persisted interner whose COUNT exceeds the 10M `MAX_STRING_COUNT`
/// floor must be REJECTED at the default cap and LOAD only after the runtime
/// cap is raised above it. This DISCRIMINATES the `max(...)` change (the old
/// test used a 200K count, which is below the 10M floor and would pass on
/// trunk, proving nothing).
///
/// It mutates the process-global interner cap, so it runs in a SUBPROCESS to
/// isolate the mutation from concurrent tests (mirrors the reopen test).
#[test]
fn string_count_above_floor_rejected_then_loads_under_raised_cap_via_subprocess() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let exe = std::env::current_exe().expect("failed to locate current test binary");
    let mut child = Command::new(exe)
        .args([
            "--ignored",
            "--exact",
            "storage::index_persistence::strings::tests::\
                 string_count_above_floor_rejected_then_loads_under_raised_cap_helper",
        ])
        .spawn()
        .expect("failed to spawn subprocess for load-cap discrimination test");

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(status.success(), "load-cap discrimination helper failed");
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("load-cap discrimination helper did not complete");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("failed while polling subprocess: {e}"),
        }
    }
}

#[test]
#[ignore]
fn string_count_above_floor_rejected_then_loads_under_raised_cap_helper() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("interner.idx");

    // Header claims 15_000_000 strings — ABOVE the 10M MAX_STRING_COUNT floor.
    // The body carries a single string; validation rejects on the COUNT header
    // vs the effective cap, so the body size is irrelevant.
    let over_floor = super::super::MAX_STRING_COUNT + 5_000_000; // 15M
    assert!(over_floor > super::super::MAX_STRING_COUNT);
    let data = StringInternerData {
        magic: INTERNER_MAGIC,
        version: MANIFEST_VERSION,
        string_count: over_floor,
        strings: vec!["loads_ok".to_string()],
    };
    let encoded = bitcode::encode(&data);
    let mut hasher = Hasher::new();
    hasher.update(&encoded);
    let checksum = hasher.finalize();
    let mut bytes = encoded;
    bytes.extend_from_slice(&checksum.to_le_bytes());
    fs::write(&path, bytes).unwrap();

    // At the default 10M floor: the 15M count is REJECTED (proves the load cap
    // is honored, not silently ignored).
    GLOBAL_INTERNER.set_max_capacity(super::super::MAX_STRING_COUNT as usize);
    let rejected = load_string_interner(&path);
    assert!(
        matches!(
            rejected,
            Err(IndexPersistenceError::SizeLimitExceeded { .. })
        ),
        "a count above the 10M floor must be rejected at the default cap, got: {rejected:?}"
    );

    // Raise the runtime cap ABOVE the persisted count: now it LOADS — proving
    // `validate_string_interner` uses `max(floor, configured cap)`, not just
    // the constant.
    GLOBAL_INTERNER.set_max_capacity(over_floor as usize + 1);
    let loaded =
        load_string_interner(&path).expect("count within the raised cap must load cleanly");
    assert_eq!(loaded.string_count, over_floor);
}

#[test]
fn test_string_length_limit_dos_protection() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("interner.idx");

    // Create data with excessively long string
    // Use MAX_STRING_LENGTH + 1 to exceed the limit
    // Test file size limit is 20MB to allow this test to work
    let oversized_string = "x".repeat(super::super::MAX_STRING_LENGTH + 1);

    // Verify this exceeds the limit but is within file size bounds for test
    assert!(
        oversized_string.len() > super::super::MAX_STRING_LENGTH,
        "String should exceed MAX_STRING_LENGTH"
    );
    assert!(
        oversized_string.len() < super::super::MAX_STRING_INTERNER_FILE_SIZE as usize,
        "String should be within file size limit to test string length check"
    );

    let bad_data = StringInternerData {
        magic: INTERNER_MAGIC,
        version: MANIFEST_VERSION,
        string_count: 1,
        strings: vec![oversized_string],
    };

    let encoded = bitcode::encode(&bad_data);

    // Calculate valid CRC32 for the bad data
    let mut hasher = Hasher::new();
    hasher.update(&encoded);
    let checksum = hasher.finalize();
    let mut data_with_checksum = encoded;
    data_with_checksum.extend_from_slice(&checksum.to_le_bytes());

    fs::write(&path, data_with_checksum).unwrap();

    // Loading should fail with size limit error
    let result = load_string_interner(&path);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("Size limit exceeded"));
    assert!(err.to_string().contains("String length"));
}

#[test]
fn test_restore_string_interner_remaps_position_to_live_id() {
    // Issue #3490: the interner is a process-global pre-warmed singleton, so
    // a persisted string at file position 0 (e.g. "type", which warms to a
    // NON-zero COMMON_STRINGS id) does NOT re-intern back to id 0. The old
    // code failed this with `InternerMismatch`; the fix instead RETURNS a
    // remap translating file position -> live id, without error.
    let data = StringInternerData {
        magic: INTERNER_MAGIC,
        version: MANIFEST_VERSION,
        string_count: 1,
        strings: vec!["type".to_string()],
    };

    let remap = restore_string_interner(&data).expect("remap restore must not error");

    // Position 0 must resolve to the LIVE id of "type" (a warmed common
    // string, id != 0), proving the remap decouples file ids from live ids.
    let live = GLOBAL_INTERNER
        .get_id("type")
        .expect("'type' is pre-warmed");
    assert_eq!(
        remap.resolve(0),
        Some(live),
        "file position 0 must remap to the live id of \"type\""
    );
    assert_ne!(
        live.as_u32(),
        0,
        "precondition: pre-warmed \"type\" is not live id 0"
    );
}

#[test]
fn test_restore_string_interner_remaps_new_string_to_live_id() {
    // A completely new (unique) string at file position 0 gets some live id
    // > 0 (the interner is pre-warmed). The remap must translate position 0
    // to that live id and it must resolve back to the same string.
    let unique_string = format!(
        "unique_string_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );

    let data = StringInternerData {
        magic: INTERNER_MAGIC,
        version: MANIFEST_VERSION,
        string_count: 1,
        strings: vec![unique_string.clone()],
    };

    let remap = restore_string_interner(&data).expect("remap restore must not error");

    let live = remap
        .resolve(0)
        .expect("file position 0 must map to a live id");
    assert!(
        live.as_u32() > 0,
        "new string must land at a live id > 0 (interner pre-warmed)"
    );
    assert_eq!(
        GLOBAL_INTERNER.resolve_with(live, |s| s.to_string()),
        Some(unique_string),
        "remapped live id must resolve back to the original string"
    );
}

#[test]
fn test_interner_remap_identity_passthrough() {
    // An identity remap must pass every id through verbatim (legacy behavior
    // for the no-interner-file path).
    let remap = InternerRemap::identity();
    assert_eq!(remap.resolve(0), Some(InternedString::from_raw(0)));
    assert_eq!(remap.resolve(12345), Some(InternedString::from_raw(12345)));
}

#[test]
fn test_interner_remap_out_of_range_is_unmappable() {
    // A referenced file id past the end of the saved interner file has no
    // mapping -> `resolve` returns None. This is genuine corruption and must
    // NOT silently resolve to some unrelated live string; downstream the id
    // is stamped UNMAPPABLE and the entity is skipped/errored.
    let data = StringInternerData {
        magic: INTERNER_MAGIC,
        version: MANIFEST_VERSION,
        string_count: 2,
        strings: vec!["remap_a".to_string(), "remap_b".to_string()],
    };
    let remap = restore_string_interner(&data).expect("remap restore must not error");

    assert!(remap.resolve(0).is_some());
    assert!(remap.resolve(1).is_some());
    assert_eq!(
        remap.resolve(2),
        None,
        "an out-of-range (corrupt) file id must not map to any live id"
    );
    assert_eq!(remap.resolve(u32::MAX), None);
}

#[test]
fn test_remap_graph_index_data_translates_polluted_order() {
    use crate::storage::index_persistence::graph::{new_graph_index_data, restore_property_map};

    // Simulate save order: intern label + keys + a string value, capture the
    // FILE ids in that order, then build a persisted node referencing them.
    let suffix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let label = format!("RemapLabel_{suffix}");
    let key_a = format!("remap_key_a_{suffix}");
    let key_b = format!("remap_key_b_{suffix}");
    let val = format!("remap_val_{suffix}");

    let file_label = GLOBAL_INTERNER.intern(&label).unwrap().as_u32();
    let file_key_a = GLOBAL_INTERNER.intern(&key_a).unwrap().as_u32();
    let file_key_b = GLOBAL_INTERNER.intern(&key_b).unwrap().as_u32();
    let file_val = GLOBAL_INTERNER.intern(&val).unwrap().as_u32();

    let mut graph = new_graph_index_data();
    graph.nodes.push(super::super::formats::PersistedNode {
        id: 1,
        label_idx: file_label,
        version_id: 1,
        properties: PersistedPropertyMap {
            entries: vec![
                (file_key_a, PersistedPropertyValue::String(file_val)),
                (file_key_b, PersistedPropertyValue::Int(7)),
            ],
        },
    });

    // Build a remap whose file positions map to DIFFERENT live ids than the
    // file ids above (mimicking WAL-replay pollution having shifted them).
    // The saved interner file lists strings in the id order captured above.
    // We can't easily control absolute live ids, so we assert behavior:
    // after remapping, the node's ids resolve to the ORIGINAL strings.
    let mut ordered = vec![String::new(); (file_val + 1) as usize];
    // Fill positions that our node references so `from_positions`-style
    // resolution is well-defined for them. Positions we don't reference are
    // left empty (harmless).
    ordered[file_label as usize] = label.clone();
    ordered[file_key_a as usize] = key_a.clone();
    ordered[file_key_b as usize] = key_b.clone();
    ordered[file_val as usize] = val.clone();
    let data = StringInternerData {
        magic: INTERNER_MAGIC,
        version: MANIFEST_VERSION,
        string_count: ordered.len() as u64,
        strings: ordered,
    };
    let remap = restore_string_interner(&data).unwrap();

    remap.remap_graph_index_data(&mut graph);

    // After remapping, the persisted ids are LIVE ids; restore must yield
    // the original strings intact.
    let node = &graph.nodes[0];
    assert_eq!(
        GLOBAL_INTERNER.resolve_with(InternedString::from_raw(node.label_idx), |s| s.to_string()),
        Some(label)
    );
    let props = restore_property_map(&node.properties).unwrap();
    assert_eq!(
        props.get(key_a.as_str()).and_then(|v| v.as_str()),
        Some(val.as_str())
    );
    assert!(matches!(
        props.get(key_b.as_str()),
        Some(crate::core::property::PropertyValue::Int(7))
    ));
}

/// Issue #4021: a save keeps each file string at its position and appends
/// the live strings that the table lacks.
#[test]
fn file_space_keeps_positions_and_appends_live_strings() {
    let first = "file-space-test first";
    let second = "file-space-test second";
    let later = "file-space-test later";
    let mut space = FileSpace::default();
    assert!(!space.is_seeded());
    space.seed([first, second]);
    assert!(space.is_seeded());

    GLOBAL_INTERNER.intern(later).expect("intern");
    GLOBAL_INTERNER.intern(second).expect("intern");
    assert!(space.extend_from_live());
    let data = space.data();
    assert_eq!(data.strings[0], first);
    assert_eq!(data.strings[1], second);
    assert!(data.strings[2..].contains(&later));
    assert_eq!(data.string_count, data.strings.len() as u64);

    let to_file = space.live_to_file();
    let live_second = GLOBAL_INTERNER.get_id(second).expect("live id");
    assert_eq!(
        to_file
            .resolve(live_second.as_u32())
            .map(InternedString::as_u32),
        Some(1)
    );
    let live_later = GLOBAL_INTERNER.get_id(later).expect("live id");
    let later_file = to_file
        .resolve(live_later.as_u32())
        .expect("a file id")
        .as_u32();
    assert_eq!(data.strings[later_file as usize], later);
}

/// A table seeded with strings of the live interner shares their text.
#[test]
fn file_space_shares_the_text_of_the_live_interner() {
    let text = "file-space-test shared text";
    GLOBAL_INTERNER.intern(text).expect("intern");
    let mut space = FileSpace::default();
    space.seed([text]);

    let live = GLOBAL_INTERNER.shared(text).expect("interned");
    assert!(Arc::ptr_eq(&space.strings[0], &live));

    let later = "file-space-test shared later";
    GLOBAL_INTERNER.intern(later).expect("intern");
    assert!(space.extend_from_live());
    let live = GLOBAL_INTERNER.shared(later).expect("interned");
    assert!(space.strings.iter().any(|s| Arc::ptr_eq(s, &live)));
}

/// The borrowed table writes the bytes of [`StringInternerData`], so every
/// reader of an interner file reads it.
#[test]
fn a_borrowed_string_table_encodes_as_the_owned_one() {
    let mut space = FileSpace::default();
    space.seed(["", "a", "file-space-test ünïcode", "a"]);
    let table = space.data();
    let owned = StringInternerData {
        magic: INTERNER_MAGIC,
        version: MANIFEST_VERSION,
        string_count: 4,
        strings: table.strings.iter().map(ToString::to_string).collect(),
    };
    assert_eq!(bitcode::encode(&table), bitcode::encode(&owned));
}

/// A live id that the table does not hold maps to the unmappable id, so a
/// later load fails on it instead of reading another string.
#[test]
fn file_space_maps_a_missing_live_id_to_the_unmappable_id() {
    let mut space = FileSpace::default();
    space.seed(["file-space-test only"]);
    GLOBAL_INTERNER
        .intern("file-space-test only")
        .expect("intern");
    let absent = GLOBAL_INTERNER
        .intern("file-space-test absent")
        .expect("intern");
    let to_file = space.live_to_file();
    let mapped = to_file.resolve(absent.as_u32()).map(InternedString::as_u32);
    assert!(
        matches!(mapped, None | Some(UNMAPPABLE_FILE_ID)),
        "got {mapped:?}"
    );
}

/// One step of the [`FileSpace`] differential below.
#[derive(Debug, Clone)]
enum SpaceOp {
    /// Interns string `n` of a small pool (may hit the capacity cap).
    Intern(u8),
    /// Extends the table from the interner.
    Extend,
    /// Clears the interner (a fresh id space, as tests do to the global one).
    Clear,
}

fn space_op() -> impl proptest::strategy::Strategy<Value = SpaceOp> {
    use proptest::prelude::*;
    prop_oneof![
        6 => (0u8..24).prop_map(SpaceOp::Intern),
        3 => Just(SpaceOp::Extend),
        1 => Just(SpaceOp::Clear),
    ]
}

proptest::proptest! {
    /// `FileSpace::extend_from` appends exactly what a full rescan of the
    /// interner would append: each live string it lacks, in live id order,
    /// across capacity rollbacks and interner clears. The reference rescans
    /// `get_all_strings` on every extend.
    #[test]
    fn file_space_extend_matches_a_full_rescan(
        seed in proptest::collection::vec("[a-c]{1,2}", 0..4),
        cap in 4usize..20,
        ops in proptest::collection::vec(space_op(), 1..80),
    ) {
        let interner = StringInterner::with_max_capacity(cap);
        let mut space = FileSpace::default();
        space.seed(seed.iter().map(|s| Arc::from(s.as_str())));
        let mut reference: Vec<String> = seed.clone();
        for op in ops {
            match op {
                SpaceOp::Intern(n) => {
                    let _ = interner.intern(format!("pool-{n}"));
                }
                SpaceOp::Clear => interner.clear(),
                SpaceOp::Extend => {
                    let before = reference.len();
                    for string in interner.get_all_strings() {
                        if !reference.contains(&string) {
                            reference.push(string);
                        }
                    }
                    let grew = space.extend_from(&interner);
                    proptest::prop_assert_eq!(grew, reference.len() != before);
                    proptest::prop_assert_eq!(&space.data().strings, &reference);
                }
            }
        }
    }
}

/// Strings interned on other threads while a table extends are all in the
/// table after a final extend, each once.
#[test]
fn file_space_extend_keeps_every_string_interned_during_it() {
    let interner = Arc::new(StringInterner::new());
    let mut space = FileSpace::default();
    space.seed(std::iter::empty::<&str>());
    let writers: Vec<_> = (0..4)
        .map(|t| {
            let interner = Arc::clone(&interner);
            std::thread::spawn(move || {
                for i in 0..500 {
                    interner.intern(format!("w{t}-{i}")).expect("intern");
                }
            })
        })
        .collect();
    for _ in 0..50 {
        space.extend_from(&interner);
    }
    for writer in writers {
        writer.join().expect("writer");
    }
    space.extend_from(&interner);
    let strings = space.data().strings;
    assert_eq!(strings.len(), 2000);
    let unique: std::collections::HashSet<&str> = strings.iter().copied().collect();
    assert_eq!(unique.len(), 2000);
}
