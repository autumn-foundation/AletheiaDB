use super::*;
use std::hash::{Hash, Hasher};

#[test]
fn test_identity_hasher_u32() {
    let mut hasher = IdentityHasher::default();
    hasher.write_u32(42);
    assert_eq!(hasher.finish(), 42);
}

#[test]
fn test_identity_hasher_composite_writes() {
    let mut h = IdentityHasher::default();
    h.write_u64(1);
    h.write_u64(2);

    // Should NOT be 2 (overwrite)
    assert_ne!(h.finish(), 2, "Hasher should mix values, not overwrite");

    // Expected: (1 ^ 2) * FNV_PRIME
    // write(1): self.0 = 1.
    // write(2): self.0 = (1 ^ 2) * FNV_PRIME = 3 * FNV_PRIME.
    let expected = 3u64.wrapping_mul(FNV_PRIME);
    assert_eq!(h.finish(), expected);
}

#[test]
fn test_identity_hasher_bitwise_update_logic() {
    let mut h = IdentityHasher::default();
    h.update_state(42);
    assert_eq!(h.finish(), 42);

    h.update_state(7);
    // Correct is bitwise XOR: (42 ^ 7) * FNV_PRIME = 45 * FNV_PRIME
    let expected = 45u64.wrapping_mul(FNV_PRIME);
    assert_eq!(h.finish(), expected);

    let mut h2 = IdentityHasher::default();
    h2.update_state(1);
    assert_eq!(h2.finish(), 1);
}

#[test]
fn test_identity_hasher_write_length_variations() {
    // Assert exactly what happens for specific sized writes
    let mut h1 = IdentityHasher::default();
    h1.write(&[0x12]);
    assert_eq!(h1.finish(), 0x12);

    let mut h2 = IdentityHasher::default();
    h2.write(&[0x12, 0x34]);
    assert_eq!(h2.finish(), 0x3412);

    let mut h4 = IdentityHasher::default();
    h4.write(&[0x12, 0x34, 0x56, 0x78]);
    assert_eq!(h4.finish(), 0x78563412);

    let mut h8 = IdentityHasher::default();
    h8.write(&[0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0]);
    assert_eq!(h8.finish(), 0xF0DEBC9A78563412);

    let mut h16 = IdentityHasher::default();
    h16.write(&[
        0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
        0x00,
    ]);
    let low = 0x8877665544332211u64;
    let high = 0x00FFEEDDCCBBAA99u64;
    assert_eq!(h16.finish(), low ^ high);
}

#[test]
fn test_identity_hasher_empty_and_fallback_states() {
    let mut hasher = IdentityHasher::default();
    hasher.write(&[]);
    // Explicitly assert it doesn't default to 0
    assert_ne!(hasher.finish(), 0);

    // Fallback for an unhandled byte length (e.g. 3) does not collision
    let mut h3 = IdentityHasher::default();
    h3.write(&[0x01, 0x02, 0x03]);
    let h3_val = h3.finish();
    assert_ne!(h3_val, 0);

    // Dirty FNV chaining
    let mut h3_dirty = IdentityHasher::default();
    h3_dirty.update_state(0x42);
    h3_dirty.write(&[0x01, 0x02, 0x03]);
    assert_ne!(h3_dirty.finish(), h3_val);
}

#[test]
fn test_identity_hasher_exact_primitives() {
    let mut h8 = IdentityHasher::default();
    h8.write_u8(1);
    assert_eq!(h8.finish(), 1);

    let mut h16 = IdentityHasher::default();
    h16.write_u16(2);
    assert_eq!(h16.finish(), 2);

    let mut h32 = IdentityHasher::default();
    h32.write_u32(3);
    assert_eq!(h32.finish(), 3);

    let mut h64 = IdentityHasher::default();
    h64.write_u64(4);
    assert_eq!(h64.finish(), 4);

    let mut husize = IdentityHasher::default();
    husize.write_usize(5);
    assert_eq!(husize.finish(), 5);

    let mut h_empty = IdentityHasher::default();
    h_empty.write_u64(0);
    assert_eq!(h_empty.finish(), 0);
}

#[test]
fn test_identity_hasher_u64() {
    let mut hasher = IdentityHasher::default();
    hasher.write_u64(u64::MAX);
    assert_eq!(hasher.finish(), u64::MAX);
}

#[test]
fn test_identity_hasher_explicit_u16() {
    let mut hasher = IdentityHasher::default();
    hasher.write_u16(42);
    assert_eq!(hasher.finish(), 42);
}

#[test]
fn test_identity_hasher_explicit_usize() {
    let mut hasher = IdentityHasher::default();
    hasher.write_usize(42);
    assert_eq!(hasher.finish(), 42);
}

#[test]
fn test_identity_hasher_write_fallback_u8() {
    let mut hasher = IdentityHasher::default();
    let bytes = 123u8.to_le_bytes();
    hasher.write(&bytes);
    assert_eq!(hasher.finish(), 123);
}

#[test]
fn test_identity_hasher_write_fallback_u16() {
    let mut hasher = IdentityHasher::default();
    let bytes = 12345u16.to_le_bytes();
    hasher.write(&bytes);
    assert_eq!(hasher.finish(), 12345);
}

#[test]
fn test_identity_hasher_write_fallback_u32() {
    let mut hasher = IdentityHasher::default();
    let bytes = 12345u32.to_le_bytes();
    hasher.write(&bytes);
    assert_eq!(hasher.finish(), 12345);
}

#[test]
fn test_identity_hasher_write_fallback_u64() {
    let mut hasher = IdentityHasher::default();
    let val = 0x1234567890ABCDEFu64;
    let bytes = val.to_le_bytes();
    hasher.write(&bytes);
    assert_eq!(hasher.finish(), val);
}

#[test]
fn test_identity_hasher_write_fallback_u128() {
    let mut hasher = IdentityHasher::default();
    // u128: 0xAAAA... ^ 0x5555...
    // Low: 0x5555555555555555
    // High: 0xAAAAAAAAAAAAAAAA
    let low = 0x5555555555555555u64;
    let high = 0xAAAAAAAAAAAAAAAAu64;
    let val = (high as u128) << 64 | (low as u128);

    let bytes = val.to_le_bytes();
    hasher.write(&bytes);

    assert_eq!(hasher.finish(), low ^ high);
}

#[test]
fn test_identity_hasher_fallback_strings() {
    // Test that different strings produce different hashes (no collision)
    let mut h1 = IdentityHasher::default();
    h1.write(b"foo");

    let mut h2 = IdentityHasher::default();
    h2.write(b"bar");

    assert_ne!(h1.finish(), h2.finish());

    // Ensure not just length
    let mut h3 = IdentityHasher::default();
    h3.write(b"123"); // len 3

    // "foo" and "123" are len 3, but should hash differently
    assert_ne!(h1.finish(), h3.finish());
}

#[test]
fn test_string_hashing_no_marker_collision() {
    // This test replicates how Rust's Hash trait works for str:
    // it calls write(bytes) then write_u8(0xff).
    // Previous implementation of write_u8 overwrote the hash, causing all strings to hash to 255.

    let s1 = "hello";
    let s2 = "world";

    let mut h1 = IdentityHasher::default();
    s1.hash(&mut h1); // Uses standard Hash impl for str

    let mut h2 = IdentityHasher::default();
    s2.hash(&mut h2);

    assert_ne!(
        h1.finish(),
        h2.finish(),
        "Different strings must produce different hashes"
    );
    assert_ne!(
        h1.finish(),
        255,
        "String hash should not collapse to the 0xff marker"
    );
}

#[test]
fn test_identity_hasher_update_state_mutants() {
    let mut hasher = IdentityHasher::default();

    // Test first branch (self.0 == 0)
    hasher.update_state(42);
    assert_eq!(hasher.finish(), 42);

    // Test else branch (self.0 != 0)
    hasher.update_state(10);
    let expected = 42u64 ^ 10u64;
    let expected = expected.wrapping_mul(FNV_PRIME);
    assert_eq!(hasher.finish(), expected);
}

#[test]
fn test_identity_hasher_write_len_1() {
    let mut hasher = IdentityHasher::default();
    hasher.write(&[42u8]);
    assert_eq!(hasher.finish(), 42);
}

#[test]
fn test_identity_hasher_write_len_2() {
    let mut hasher = IdentityHasher::default();
    let bytes = 12345u16.to_le_bytes();
    hasher.write(&bytes);
    assert_eq!(hasher.finish(), 12345);
}

#[test]
fn test_identity_hasher_write_len_4() {
    let mut hasher = IdentityHasher::default();
    let bytes = 123456789u32.to_le_bytes();
    hasher.write(&bytes);
    assert_eq!(hasher.finish(), 123456789);
}

#[test]
fn test_identity_hasher_write_len_8() {
    let mut hasher = IdentityHasher::default();
    let bytes = 123456789012345u64.to_le_bytes();
    hasher.write(&bytes);
    assert_eq!(hasher.finish(), 123456789012345);
}

#[test]
fn test_identity_hasher_write_len_16() {
    let mut hasher = IdentityHasher::default();
    let low = 0x1111111111111111u64;
    let high = 0x2222222222222222u64;
    let mut bytes = [0u8; 16];
    bytes[0..8].copy_from_slice(&low.to_le_bytes());
    bytes[8..16].copy_from_slice(&high.to_le_bytes());
    hasher.write(&bytes);
    assert_eq!(hasher.finish(), low ^ high);
}

/// A reference FNV-1a implementation for comparison in tests.
fn reference_fnv1a(bytes: &[u8], initial_state: u64) -> u64 {
    let mut hash = initial_state;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

#[test]
fn test_identity_hasher_write_fallback_fnv() {
    let mut hasher = IdentityHasher::default();
    // length 3 falls into the _ arm
    let bytes = [1u8, 2u8, 3u8];
    hasher.write(&bytes);

    let expected = reference_fnv1a(&bytes, FNV_OFFSET_BASIS);

    assert_eq!(hasher.finish(), expected);
}

#[test]
fn test_identity_hasher_write_fallback_fnv_dirty() {
    let mut hasher = IdentityHasher::default();
    hasher.update_state(42); // make it dirty

    let bytes = [1u8, 2u8, 3u8];
    hasher.write(&bytes);

    let expected = reference_fnv1a(&bytes, 42u64);

    assert_eq!(hasher.finish(), expected);
}

#[test]
fn test_identity_hasher_write_u8() {
    let mut hasher = IdentityHasher::default();
    hasher.write_u8(42);
    assert_eq!(hasher.finish(), 42);
}

#[test]
fn test_identity_hasher_write_u16() {
    let mut hasher = IdentityHasher::default();
    hasher.write_u16(42);
    assert_eq!(hasher.finish(), 42);
}

#[test]
fn test_identity_hasher_write_u32() {
    let mut hasher = IdentityHasher::default();
    hasher.write_u32(42);
    assert_eq!(hasher.finish(), 42);
}

#[test]
fn test_identity_hasher_write_u64() {
    let mut hasher = IdentityHasher::default();
    hasher.write_u64(42);
    assert_eq!(hasher.finish(), 42);
}

#[test]
fn test_identity_hasher_write_usize() {
    let mut hasher = IdentityHasher::default();
    hasher.write_usize(42);
    assert_eq!(hasher.finish(), 42);
}
