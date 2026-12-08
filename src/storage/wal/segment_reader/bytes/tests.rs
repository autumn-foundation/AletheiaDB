use super::*;
use crate::core::error::{Error, StorageError};
use proptest::prelude::*;

/// Return the `CorruptedData` message of `err`, or fail the test.
fn corrupted_msg(err: Error) -> String {
    match err {
        Error::Storage(StorageError::CorruptedData(msg)) => msg,
        other => panic!("expected CorruptedData, got {other:?}"),
    }
}

#[test]
fn read_u8_reads_byte_and_advances() {
    let buffer = [0x11, 0x22];
    let mut offset = 1;
    assert_eq!(read_u8(&buffer, &mut offset, "byte").unwrap(), 0x22);
    assert_eq!(offset, 2);
}

#[test]
fn read_u32_reads_little_endian_and_advances() {
    let buffer = [0xFF, 0x78, 0x56, 0x34, 0x12, 0xEE];
    let mut offset = 1;
    assert_eq!(read_u32(&buffer, &mut offset, "u32").unwrap(), 0x1234_5678);
    assert_eq!(offset, 5);
}

#[test]
fn read_u64_reads_little_endian_and_advances() {
    let value = 0x0102_0304_0506_0708_u64;
    let mut buffer = vec![0xAA];
    buffer.extend_from_slice(&value.to_le_bytes());
    let mut offset = 1;
    assert_eq!(read_u64(&buffer, &mut offset, "u64").unwrap(), value);
    assert_eq!(offset, 9);
}

#[test]
fn read_f64_reads_little_endian_and_advances() {
    let buffer = 0.875_f64.to_le_bytes();
    let mut offset = 0;
    let value = read_f64(&buffer, &mut offset, "f64").unwrap();
    assert_eq!(value.to_bits(), 0.875_f64.to_bits());
    assert_eq!(offset, 8);
}

/// A short read names the context and keeps `offset`.
#[test]
fn short_read_fails_with_context_and_keeps_offset() {
    let buffer = [1, 2, 3];
    let mut offset = 1;
    let msg = corrupted_msg(read_u32(&buffer, &mut offset, "CommitTx header").unwrap_err());
    assert_eq!(msg, "Insufficient buffer size for CommitTx header");
    assert_eq!(offset, 1);
}

/// An `offset` past the end is an error, not a panic.
#[test]
fn offset_past_end_fails_without_panic() {
    let buffer = [0u8; 8];
    let mut offset = 8;
    assert!(read_u8(&buffer, &mut offset, "at end").is_err());
    assert_eq!(offset, 8);
    let mut offset = 9;
    assert!(read_u8(&buffer, &mut offset, "past end").is_err());
    assert!(read_u64(&buffer, &mut offset, "past end").is_err());
    assert_eq!(offset, 9);
}

/// `offset + N` overflow is an error, not a panic.
#[test]
fn offset_overflow_fails_without_panic() {
    let buffer = [0u8; 8];
    for start in [usize::MAX, usize::MAX - 3, usize::MAX - 7] {
        let mut offset = start;
        assert!(read_u32(&buffer, &mut offset, "overflow").is_err());
        assert!(read_u64(&buffer, &mut offset, "overflow").is_err());
        assert!(read_f64(&buffer, &mut offset, "overflow").is_err());
        assert_eq!(offset, start);
    }
}

#[test]
fn read_id_u64_names_kind_and_context() {
    let buffer = [0u8; 4];
    let mut offset = 0;
    let msg = corrupted_msg(read_id_u64(&buffer, &mut offset, "NodeId", "CreateNode").unwrap_err());
    assert_eq!(msg, "Insufficient buffer size for NodeId in CreateNode");
    assert_eq!(offset, 0);

    let buffer = 42_u64.to_le_bytes();
    assert_eq!(
        read_id_u64(&buffer, &mut offset, "NodeId", "CreateNode").unwrap(),
        42
    );
    assert_eq!(offset, 8);
}

#[test]
fn read_len_prefixed_returns_bytes_and_advances() {
    let mut buffer = 3_u32.to_le_bytes().to_vec();
    buffer.extend_from_slice(b"abc");
    buffer.push(0xEE);
    let mut offset = 0;
    assert_eq!(
        read_len_prefixed(&buffer, &mut offset, "field").unwrap(),
        b"abc"
    );
    assert_eq!(offset, 7);
}

/// A length that overruns the buffer fails and keeps `offset`.
#[test]
fn read_len_prefixed_overrun_fails_and_keeps_offset() {
    for len in [4_u32, u32::MAX] {
        let mut buffer = len.to_le_bytes().to_vec();
        buffer.extend_from_slice(b"abc");
        let mut offset = 0;
        let msg = corrupted_msg(read_len_prefixed(&buffer, &mut offset, "label").unwrap_err());
        assert_eq!(msg, "Insufficient buffer size for label");
        assert_eq!(offset, 0);
    }
}

#[test]
fn read_len_prefixed_truncated_prefix_fails() {
    let mut offset = 0;
    assert!(read_len_prefixed(&[1, 0], &mut offset, "label").is_err());
    assert_eq!(offset, 0);
}

#[test]
fn peek_u32_reads_without_advance() {
    let buffer = [0, 7, 0, 0, 0];
    assert_eq!(peek_u32(&buffer, 1), Some(7));
    assert_eq!(peek_u32(&buffer, 2), None);
    assert_eq!(peek_u32(&buffer, usize::MAX), None);
}

#[test]
fn slice_at_checks_bounds_and_overflow() {
    let buffer = [1, 2, 3, 4];
    assert_eq!(slice_at(&buffer, 1, 2), Some(&buffer[1..3]));
    assert_eq!(slice_at(&buffer, 4, 0), Some(&[][..]));
    assert_eq!(slice_at(&buffer, 3, 2), None);
    assert_eq!(slice_at(&buffer, 1, usize::MAX), None);
}

#[test]
fn rest_is_empty_past_end() {
    let buffer = [1, 2, 3];
    assert_eq!(rest(&buffer, 1), &[2, 3]);
    assert!(rest(&buffer, 3).is_empty());
    assert!(rest(&buffer, usize::MAX).is_empty());
}

proptest! {
    /// `read_u64` succeeds if and only if 8 bytes are at `offset`. On success
    /// it returns the LE value and advances by 8. On failure `offset` stays.
    #[test]
    fn read_u64_matches_bounds_model(
        buffer in prop::collection::vec(any::<u8>(), 0..32),
        start in prop_oneof![0..40usize, (usize::MAX - 16)..=usize::MAX],
    ) {
        let mut offset = start;
        let result = read_u64(&buffer, &mut offset, "prop");
        let fits = start.checked_add(8).is_some_and(|end| end <= buffer.len());
        prop_assert_eq!(result.is_ok(), fits);
        if let Ok(value) = result {
            let expected = u64::from_le_bytes(buffer[start..start + 8].try_into().unwrap());
            prop_assert_eq!(value, expected);
            prop_assert_eq!(offset, start + 8);
        } else {
            prop_assert_eq!(offset, start);
        }
    }

    /// `read_len_prefixed` succeeds if and only if `len` bytes follow the
    /// prefix. On success it returns them and advances past them.
    #[test]
    fn read_len_prefixed_matches_bounds_model(
        len in 0u32..40,
        payload in prop::collection::vec(any::<u8>(), 0..32),
    ) {
        let mut buffer = len.to_le_bytes().to_vec();
        buffer.extend_from_slice(&payload);
        let len = len as usize;
        let mut offset = 0;
        let result = read_len_prefixed(&buffer, &mut offset, "prop");
        prop_assert_eq!(result.is_ok(), len <= payload.len());
        match result {
            Ok(bytes) => {
                prop_assert_eq!(bytes, &payload[..len]);
                prop_assert_eq!(offset, 4 + len);
            }
            Err(_) => prop_assert_eq!(offset, 0),
        }
    }

    /// `read_len_prefixed` never panics on any bytes at any offset.
    #[test]
    fn read_len_prefixed_never_panics(
        buffer in prop::collection::vec(any::<u8>(), 0..32),
        start in prop_oneof![0..40usize, (usize::MAX - 8)..=usize::MAX],
    ) {
        let mut offset = start;
        match read_len_prefixed(&buffer, &mut offset, "prop") {
            Ok(bytes) => prop_assert_eq!(offset, start + 4 + bytes.len()),
            Err(_) => prop_assert_eq!(offset, start),
        }
    }
}
