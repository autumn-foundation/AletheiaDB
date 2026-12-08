use super::*;

#[test]
fn test_repro_fuzz_update_edge_panic() {
    // Failing input from fuzzer:
    // [71, 87, 65, 76, 1, 190, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 40, 1, 1, 1, 1, 1, 71, 87, 65, 76, 0, 4, 0, 0, 0, 1, 40, 1, 1, 1, 1, 1, 71, 87, 65, 76, 76, 0, 0, 0]
    let data = vec![
        71, 87, 65, 76, 1, // Header: GWAL, Ver 1
        190, 0, 0, 0, 0, 0, 0, 0, // LSN: 190
        0, 1, 1, 1, 1, 40, 1, 1, 1, 1, 1, 71, // Timestamp (12 bytes)
        87, 65, 76, 0, // Checksum (4 bytes)
        4, // OpType: 4 (UpdateEdge)
        0, 0, 0, 1, 40, 1, 1, 1, // EdgeId (8 bytes)
        1, 1, 71, 87, 65, 76, 76,
        0, // VersionId (8 bytes)
           // Total length: 48 bytes
           // Missing LabelId (4 bytes) required for Ver 1
    ];

    // Offset 5 to skip header
    let result = parse_entry_at(&data, 5, 1);

    // Before fix: Panics with index out of bounds
    // After fix: Returns Error
    assert!(
        result.is_err(),
        "Should return error for truncated buffer, got {:?}",
        result
    );
}

/// Issue #3963: an ID read near `usize::MAX` is an error, not an overflow
/// panic. The error names the ID kind and the context.
#[test]
fn id_reader_offset_overflow_is_error_not_panic() {
    let buffer = [0u8; 16];
    for start in [usize::MAX, usize::MAX - 3, usize::MAX - 7] {
        let mut offset = start;
        let err = read_node_id(&buffer, &mut offset, "CreateNode").unwrap_err();
        assert!(err.to_string().contains("NodeId in CreateNode"), "{err}");
        let err = read_edge_id(&buffer, &mut offset, "CreateEdge").unwrap_err();
        assert!(err.to_string().contains("EdgeId in CreateEdge"), "{err}");
        let err = read_version_id(&buffer, &mut offset, "UpdateNode").unwrap_err();
        assert!(err.to_string().contains("VersionId in UpdateNode"), "{err}");
        assert_eq!(offset, start);
    }
}

/// Issue #3963: ID readers decode, validate, and advance by 8.
#[test]
fn id_readers_decode_validate_and_advance() {
    let mut buffer = 7_u64.to_le_bytes().to_vec();
    buffer.extend_from_slice(&u64::MAX.to_le_bytes());
    let mut offset = 0;
    assert_eq!(
        read_node_id(&buffer, &mut offset, "CreateNode").unwrap(),
        NodeId::new(7).unwrap()
    );
    assert_eq!(offset, 8);
    let err = read_edge_id(&buffer, &mut offset, "CreateEdge").unwrap_err();
    assert!(err.to_string().contains("Invalid edge ID"), "{err}");
    assert_eq!(offset, 8, "a rejected ID must not advance offset");
    let err = read_node_id(&buffer, &mut offset, "CreateNode").unwrap_err();
    assert!(err.to_string().contains("Invalid node ID"), "{err}");
    let err = read_version_id(&buffer, &mut offset, "UpdateNode").unwrap_err();
    assert!(err.to_string().contains("Invalid version ID"), "{err}");
    assert_eq!(offset, 8, "a rejected ID must not advance offset");
}

/// Issue #3963: a keyversioned header cut before its `key_version` is
/// `CorruptedData`, not a panic.
#[test]
fn truncated_keyversioned_header_is_error() {
    let mut buffer = WAL_MAGIC.to_vec();
    buffer.push(WAL_VERSION_ENCRYPTED_KEYVERSIONED);
    buffer.extend_from_slice(&[1, 2, 3]);
    let err = decode_header_layout(WAL_VERSION_ENCRYPTED_KEYVERSIONED, &buffer).unwrap_err();
    assert!(
        err.to_string().contains("truncated before key_version"),
        "{err}"
    );

    buffer.push(4);
    let (len, kv) = decode_header_layout(WAL_VERSION_ENCRYPTED_KEYVERSIONED, &buffer).unwrap();
    assert_eq!((len, kv), (WAL_KEYVERSIONED_HEADER_SIZE, Some(0x0403_0201)));
}
