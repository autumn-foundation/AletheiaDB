use super::*;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;
use crate::storage::wal::segment_reader::parse_entry_at;
use crate::storage::wal::serialization::serialize_entry_into;

#[test]
fn test_wal_entry_round_trip_correctness() {
    // 🛡️ Sentry Test: Verify complete serialization round-trip fidelity
    // This test ensures that a complex WAL entry (with properties, vectors, etc.)
    // is preserved exactly bit-for-bit after serialization and deserialization.
    // It catches regression in serialization logic, property handling, and timestamp precision.

    let lsn = LSN(12345);
    let valid_from = crate::core::hlc::HybridTimestamp::new(1_000_000, 10).unwrap();

    // Create complex properties including vector
    let embedding = vec![0.1f32, 0.2, 0.3, 0.4];
    let properties = PropertyMapBuilder::new()
        .insert("name", "Complex Node")
        .insert("score", 99.5)
        .insert("active", true)
        .insert_vector("embedding", &embedding)
        .build();

    let op = WalOperation::CreateNode {
        version_id: None,
        node_id: crate::core::NodeId::new(42).unwrap(),
        label: GLOBAL_INTERNER.intern("TestLabel").unwrap(),
        properties,
        valid_from,
        provenance: None,
    };

    // Create the original entry
    // checksum is initially 0
    let mut original_entry = WalEntry::new(lsn, op);
    // Set the timestamp to something deterministic for the test
    original_entry.timestamp = crate::core::hlc::HybridTimestamp::new(2_000_000, 20).unwrap();

    // Serialize
    let mut buffer = Vec::new();
    serialize_entry_into(&original_entry, &mut buffer).expect("Serialization failed");

    // Deserialize. Serialization always writes the newest payload shape now
    // (string labels, Issue #3506), so parsing must use the matching
    // version to consume the same bytes that were written.
    let (parsed_entry, consumed) = parse_entry_at(
        &buffer,
        0,
        crate::storage::wal::segment_reader::WAL_VERSION_CREATE_VERSION_ID,
    )
    .expect("Deserialization failed");

    // Verify bytes consumed
    assert_eq!(consumed, buffer.len(), "Should consume entire buffer");

    // CRITICAL: The parsed entry has a valid checksum computed from the buffer.
    // The original entry has checksum=0.
    // We must update original entry's checksum to match before comparison.
    // This validates that the checksum in the buffer is indeed what we expect
    // for this data (since parse_entry_at verifies it).
    original_entry.checksum = parsed_entry.checksum;
    // Parsing at a framing-capable version (v13 >= v7) flags the entry
    // `framed`; the freshly-built original defaults to false. Normalize it
    // (like the checksum) so the comparison targets the payload fidelity.
    original_entry.framed = parsed_entry.framed;
    // Parsing also stamps the decoded segment/payload version (Issue #3746);
    // assert the stamp is the version we parsed at BEFORE normalizing it away,
    // so the pre-v13 guard's input (`WalEntry::segment_version`) is proven to
    // carry the decode version rather than silently staying `None`.
    assert_eq!(
        parsed_entry.segment_version,
        Some(crate::storage::wal::segment_reader::WAL_VERSION_CREATE_VERSION_ID),
        "parse_entry_at must stamp the decoded segment/payload version (Issue #3746)"
    );
    // Normalize it (like the checksum/framed) so the equality below targets
    // payload fidelity, not this in-memory metadata.
    original_entry.segment_version = parsed_entry.segment_version;

    // Now assert strict equality
    assert_eq!(
        original_entry, parsed_entry,
        "Round-trip failed: parsed entry does not match original"
    );
}

#[test]
fn test_verify_checksum_success() {
    let lsn = LSN(123);
    let fixed_timestamp = crate::core::hlc::HybridTimestamp::new_unchecked(1_000_000, 0);
    let op = WalOperation::Checkpoint {
        lsn: LSN(456),
        timestamp: fixed_timestamp,
    };
    let entry = WalEntry {
        lsn,
        timestamp: fixed_timestamp,
        operation: op,
        checksum: 0,
        framed: false,
        segment_version: None,
    };

    // Serialize
    let mut buffer = Vec::new();
    serialize_entry_into(&entry, &mut buffer).expect("Serialization failed");

    // Verify checksum
    // This is the CRITICAL missing test: positive verification
    assert!(
        entry.verify_checksum(&buffer),
        "Checksum verification failed for valid entry"
    );
}
