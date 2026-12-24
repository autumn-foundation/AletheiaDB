use super::*;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::temporal::time;
use crate::storage::wal::serialization::serialize_entry_into;
use std::fs::File;
use std::io::Write;
use tempfile::TempDir;

#[test]
fn test_read_segment_exactly_max_size_allowed() {
    // 🛡️ Sentry Test: Verify read_segment allows file of exactly MAX_SEGMENT_SIZE.
    // This targets mutants that change `>` to `>=`.
    let dir = TempDir::new().unwrap();
    let segment_path = dir.path().join("max_size.log");

    let mut file = File::create(&segment_path).unwrap();

    // Write header
    file.write_all(&WAL_MAGIC).unwrap();
    file.write_all(&[WAL_VERSION]).unwrap();

    // Seek to exact MAX_SEGMENT_SIZE (sparse file)
    file.set_len(MAX_SEGMENT_SIZE).unwrap();

    drop(file);

    // Read segment - should succeed (return empty entries or corruption error, but NOT "too large").
    let result = read_segment(&segment_path, LSN(1));

    match result {
        Ok(_) => {
            // Success is fine (e.g. if sparse zeros are skipped or interpreted as empty)
        }
        Err(e) => {
            let msg = e.to_string();
            assert!(
                !msg.contains("too large"),
                "Should not reject max size file. Error was: {msg}"
            );
        }
    }
}

#[test]
fn test_read_segment_header_only() {
    // 🛡️ Sentry Test: Verify read_segment handles file with ONLY header (5 bytes).
    // This targets mutants that change `>=` to `>` in header size check.
    let dir = TempDir::new().unwrap();
    let segment_path = dir.path().join("header_only.log");

    let mut file = File::create(&segment_path).unwrap();
    file.write_all(&WAL_MAGIC).unwrap();
    file.write_all(&[WAL_VERSION]).unwrap();
    // Total size = 5 bytes.
    drop(file);

    let result = read_segment(&segment_path, LSN(1));

    assert!(result.is_ok(), "Should accept header-only segment");
    assert!(result.unwrap().is_empty());
}

#[test]
fn test_parse_entry_at_exact_header_size() {
    // 🛡️ Sentry Test: Verify parse_entry_at behavior with exactly 24 bytes (header size).
    // Targets `>` vs `>=` in `if current_offset.checked_add(24)? > buffer.len()`.

    // 24 bytes buffer
    let buffer = vec![0u8; 24];

    let result = parse_entry_at(&buffer, 0, WAL_VERSION);

    assert!(result.is_err());
    let msg = result.unwrap_err().to_string();
    // We expect it to pass the first check (24 !> 24) and fail the op-type check.
    assert!(
        msg.contains("operation type"),
        "Should fail at op type check, not header check. Got: {msg}"
    );
}

#[test]
fn test_parse_entry_at_exact_header_and_op_type() {
    // 🛡️ Sentry Test: Verify parse_entry_at behavior with exactly 25 bytes (header + op type).
    // Targets `>` vs `>=` in `if current_offset >= buffer.len()`.

    let mut buffer = vec![0u8; 25];
    // LSN=0, TS=0, Checksum=0.
    // OpType = 255 (Unknown) at index 24.
    buffer[24] = 255;

    let result = parse_entry_at(&buffer, 0, WAL_VERSION);

    assert!(result.is_err());
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("Unknown WAL operation type"),
        "Should read op type and fail validation. Got: {msg}"
    );
}

#[test]
fn test_bolt_pre_allocate_segment_capacity() {
    use std::io::Write;
    let dir = tempfile::TempDir::new().unwrap();
    let file_path = dir.path().join("1.log");
    let mut file = std::fs::File::create(&file_path).unwrap();

    // Write magic header and some dummy data to make buffer large enough
    let mut buffer = Vec::new();
    buffer.extend_from_slice(&super::WAL_MAGIC);
    buffer.push(super::WAL_VERSION); // Version

    // Add padding to make the file size larger (e.g., 1024 bytes)
    buffer.extend(vec![0; 1024 - buffer.len()]);
    file.write_all(&buffer).unwrap();
    file.sync_all().unwrap();

    let entries = read_segment(&file_path, crate::storage::LSN(1)).unwrap();

    // 1024 / 128 = 8. Since we expect capacity_hint = buffer.len() / 128
    assert!(
        entries.capacity() >= 8,
        "⚡ Bolt: Vector should be pre-allocated with capacity based on file size. Capacity was {}",
        entries.capacity()
    );
}

// =====================================================================
// Issue #3506 — labels serialized as UTF-8 + re-interned on read (v13/v14)
// =====================================================================

/// T1: every label-bearing operation round-trips its label STRING through a
/// v13 serialize → parse. The parsed label must resolve to the original
/// string.
#[test]
fn v13_roundtrip_preserves_all_labels() {
    use crate::core::id::VersionId;
    use crate::core::property::PropertyMap;
    use crate::core::{EdgeId, NodeId};

    let node_label = GLOBAL_INTERNER.intern("PersonV13").unwrap();
    let edge_label = GLOBAL_INTERNER.intern("KNOWS_V13").unwrap();
    let c_label = GLOBAL_INTERNER.intern("CustomerV13").unwrap();
    let c_prop = GLOBAL_INTERNER.intern("emailV13").unwrap();

    let ops = vec![
        WalOperation::CreateNode {
            version_id: None,
            node_id: NodeId::new(1).unwrap(),
            label: node_label,
            properties: PropertyMap::new(),
            valid_from: time::now(),
            provenance: None,
        },
        WalOperation::CreateEdge {
            version_id: None,
            edge_id: EdgeId::new(1).unwrap(),
            source: NodeId::new(1).unwrap(),
            target: NodeId::new(2).unwrap(),
            label: edge_label,
            properties: PropertyMap::new(),
            valid_from: time::now(),
            provenance: None,
        },
        WalOperation::UpdateNode {
            node_id: NodeId::new(1).unwrap(),
            version_id: VersionId::new(1).unwrap(),
            label: node_label,
            properties: PropertyMap::new(),
            valid_from: time::now(),
            provenance: None,
        },
        WalOperation::UpdateEdge {
            edge_id: EdgeId::new(1).unwrap(),
            version_id: VersionId::new(1).unwrap(),
            label: edge_label,
            properties: PropertyMap::new(),
            valid_from: time::now(),
            provenance: None,
        },
        WalOperation::DeclareUniqueConstraint {
            label: c_label,
            property: c_prop,
        },
        WalOperation::DropUniqueConstraint {
            label: c_label,
            property: c_prop,
        },
    ];

    for op in ops {
        let entry = WalEntry::new(LSN(1), op.clone());
        let mut buffer = Vec::new();
        serialize_entry_into(&entry, &mut buffer).unwrap();
        let (parsed, consumed) = parse_entry_at(&buffer, 0, WAL_VERSION_CREATE_VERSION_ID).unwrap();
        assert_eq!(consumed, buffer.len(), "must consume whole entry: {op:?}");

        let (got_label, got_extra) = match parsed.operation {
            WalOperation::CreateNode { label, .. } | WalOperation::UpdateNode { label, .. } => {
                (label, None)
            }
            WalOperation::CreateEdge { label, .. } | WalOperation::UpdateEdge { label, .. } => {
                (label, None)
            }
            WalOperation::DeclareUniqueConstraint { label, property }
            | WalOperation::DropUniqueConstraint { label, property } => (label, Some(property)),
            other => panic!("unexpected parsed op: {other:?}"),
        };
        let expected_label = match &op {
            WalOperation::CreateNode { label, .. }
            | WalOperation::UpdateNode { label, .. }
            | WalOperation::CreateEdge { label, .. }
            | WalOperation::UpdateEdge { label, .. }
            | WalOperation::DeclareUniqueConstraint { label, .. }
            | WalOperation::DropUniqueConstraint { label, .. } => *label,
            other => panic!("unexpected op: {other:?}"),
        };
        // The re-interned label resolves to the same string, hence the same
        // id in this append-only process interner.
        let resolve = |s| GLOBAL_INTERNER.resolve_with(s, |v| v.to_owned());
        assert_eq!(
            resolve(got_label),
            resolve(expected_label),
            "label string must round-trip for {op:?}"
        );
        if let Some(p) = got_extra {
            assert_eq!(
                resolve(p),
                resolve(c_prop),
                "constraint property string must round-trip"
            );
        }
    }
}

/// A v13 buffer (variable-width UTF-8 label) must NOT parse at a ≤v12
/// version: the old raw-id decoder reads the label's 4-byte length prefix
/// as an id and misaligns the rest, so the entry checksum fails. This
/// proves the on-disk format genuinely changed at v13 (not a silent
/// same-bytes overlap).
#[test]
fn v13_buffer_rejected_at_v12() {
    use crate::core::NodeId;
    use crate::core::property::PropertyMap;

    // A label whose UTF-8 length is large enough that the raw-id
    // misinterpretation shifts the parse.
    let op = WalOperation::CreateNode {
        version_id: None,
        node_id: NodeId::new(7).unwrap(),
        label: GLOBAL_INTERNER.intern("SufficientlyLongLabel3506").unwrap(),
        properties: PropertyMap::new(),
        valid_from: time::now(),
        provenance: None,
    };
    let entry = WalEntry::new(LSN(3), op);
    let mut buffer = Vec::new();
    serialize_entry_into(&entry, &mut buffer).unwrap();

    // Correct at v13.
    assert!(parse_entry_at(&buffer, 0, WAL_VERSION_CREATE_VERSION_ID).is_ok());
    // Misparsed / checksum failure at v12 (encrypted-container payload maps
    // to v11 raw-id decode).
    assert!(
        parse_entry_at(&buffer, 0, WAL_VERSION_DESTRUCTIVE_PROVENANCE).is_err(),
        "a v13 string-label buffer must not silently parse at v11 (raw id)"
    );
}

/// T2: a hand-built ≤v12 (v11) CreateNode with a RAW 4-byte interner-id
/// label must still parse via the `from_raw` path — the identity-layout
/// backward-compat contract. Bytes are fully consumed, no over-read.
#[test]
fn v11_raw_id_label_still_parses() {
    use crate::core::NodeId;
    use crate::core::property::PropertyMap;
    use crate::storage::wal::serialization::OP_CREATE_NODE;

    let label = GLOBAL_INTERNER.intern("LegacyRawLabel3506").unwrap();
    let node_id = NodeId::new(11).unwrap();
    let valid_from = time::now();

    // Assemble a v11-shaped entry by hand: the label is a raw 4-byte id
    // (the pre-#3506 encoding), everything else identical to the current
    // create-node payload (props, valid_from, absent-provenance byte).
    let mut buffer = Vec::new();
    buffer.extend_from_slice(&LSN(9).0.to_le_bytes()); // LSN (8)
    valid_from.serialize_into(&mut buffer); // entry timestamp (12)
    let checksum_offset = buffer.len();
    buffer.extend_from_slice(&[0u8; 4]); // checksum placeholder (4)

    // Payload:
    buffer.push(OP_CREATE_NODE);
    buffer.extend_from_slice(&node_id.as_u64().to_le_bytes());
    buffer.extend_from_slice(&label.as_u32().to_le_bytes()); // RAW id label
    PropertyMap::new().serialize_into(&mut buffer).unwrap();
    valid_from.serialize_into(&mut buffer);
    buffer.push(0u8); // provenance: absent (v11 blob)

    // CRC over LSN+timestamp (bytes 0..20) + payload (bytes 24..).
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&buffer[0..20]);
    hasher.update(&buffer[checksum_offset + 4..]);
    let checksum = hasher.finalize();
    buffer[checksum_offset..checksum_offset + 4].copy_from_slice(&checksum.to_le_bytes());

    let (parsed, consumed) =
        parse_entry_at(&buffer, 0, WAL_VERSION_DESTRUCTIVE_PROVENANCE).unwrap();
    assert_eq!(
        consumed,
        buffer.len(),
        "v11 buffer fully consumed, no over-read"
    );
    match parsed.operation {
        WalOperation::CreateNode { label: got, .. } => {
            // raw-id path: the decoded label is the same raw id, which in
            // this identity-layout process resolves to the original string.
            assert_eq!(got.as_u32(), label.as_u32());
            assert_eq!(
                GLOBAL_INTERNER.resolve_with(got, |v| v.to_owned()),
                GLOBAL_INTERNER.resolve_with(label, |v| v.to_owned())
            );
        }
        other => panic!("expected CreateNode, got {other:?}"),
    }
}

/// T4: a mixed-version WAL directory (one v11 raw-id segment + one v13
/// string-label segment) replays correctly together — each segment header
/// carries its own version, threaded independently into every parse.
#[test]
fn mixed_version_segments_replay_together() {
    use crate::core::NodeId;
    use crate::core::property::PropertyMap;

    let dir = TempDir::new().unwrap();

    // --- Segment 1: v13 (string labels), written via the real serializer. ---
    let op_new = WalOperation::CreateNode {
        version_id: None,
        node_id: NodeId::new(100).unwrap(),
        label: GLOBAL_INTERNER.intern("NewSegLabel3506").unwrap(),
        properties: PropertyMap::new(),
        valid_from: time::now(),
        provenance: None,
    };
    let mut seg1 = Vec::new();
    seg1.extend_from_slice(&WAL_MAGIC);
    seg1.push(WAL_VERSION_CREATE_VERSION_ID);
    let entry_new = WalEntry::new(LSN(2), op_new);
    let mut body = Vec::new();
    serialize_entry_into(&entry_new, &mut body).unwrap();
    seg1.extend_from_slice(&body);
    let mut f1 = std::fs::File::create(dir.path().join("000001.log")).unwrap();
    f1.write_all(&seg1).unwrap();
    f1.sync_all().unwrap();

    // --- Segment 2: v11 (raw id label), hand-built. ---
    let label_old = GLOBAL_INTERNER.intern("OldSegLabel3506").unwrap();
    let node_old = NodeId::new(50).unwrap();
    let valid_from = time::now();
    let mut seg2 = Vec::new();
    seg2.extend_from_slice(&WAL_MAGIC);
    seg2.push(WAL_VERSION_DESTRUCTIVE_PROVENANCE);
    let mut entry = Vec::new();
    entry.extend_from_slice(&LSN(1).0.to_le_bytes());
    valid_from.serialize_into(&mut entry);
    let cs_off = entry.len();
    entry.extend_from_slice(&[0u8; 4]);
    entry.push(crate::storage::wal::serialization::OP_CREATE_NODE);
    entry.extend_from_slice(&node_old.as_u64().to_le_bytes());
    entry.extend_from_slice(&label_old.as_u32().to_le_bytes());
    PropertyMap::new().serialize_into(&mut entry).unwrap();
    valid_from.serialize_into(&mut entry);
    entry.push(0u8);
    let mut h = crc32fast::Hasher::new();
    h.update(&entry[0..20]);
    h.update(&entry[cs_off + 4..]);
    entry[cs_off..cs_off + 4].copy_from_slice(&h.finalize().to_le_bytes());
    seg2.extend_from_slice(&entry);
    let mut f2 = std::fs::File::create(dir.path().join("000002.log")).unwrap();
    f2.write_all(&seg2).unwrap();
    f2.sync_all().unwrap();

    let entries = read_entries_from_dir(dir.path(), LSN(0)).unwrap();
    assert_eq!(entries.len(), 2, "both segments must replay");

    let mut labels: Vec<String> = entries
        .iter()
        .map(|e| match &e.operation {
            WalOperation::CreateNode { label, .. } => GLOBAL_INTERNER
                .resolve_with(*label, |v| v.to_string())
                .unwrap(),
            other => panic!("unexpected op: {other:?}"),
        })
        .collect();
    labels.sort();
    assert_eq!(labels, vec!["NewSegLabel3506", "OldSegLabel3506"]);
}
