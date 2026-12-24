use super::*;

#[test]
fn host_of_strips_the_port() {
    assert_eq!(host_of("primary:4460"), "primary");
    assert_eq!(host_of("127.0.0.1:4460"), "127.0.0.1");
    assert_eq!(host_of("[::1]:4460"), "::1");
    assert_eq!(host_of("primary"), "primary");
    assert_eq!(host_of("::1"), "::1");
}

#[test]
fn tls_off_builds_no_config() {
    let off = crate::config::ReplicationTlsConfig::default();
    let profile = crate::crypto_profile::CryptoProfile::Cnsa2;
    assert!(server_tls_from_config(&off, profile).unwrap().is_none());
    assert!(
        client_tls_from_config(&off, "p:1", profile)
            .unwrap()
            .is_none()
    );
}
use crate::core::hlc::HybridTimestamp;
use crate::core::id::NodeId;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::{PropertyMap, PropertyMapBuilder, PropertyValue};
use crate::storage::wal::{WalEntry, WalOperation};

fn big_entry(lsn: u64, payload_bytes: usize) -> WalEntry {
    let props = PropertyMapBuilder::new()
        .insert(
            "blob",
            PropertyValue::String("x".repeat(payload_bytes).into()),
        )
        .build();
    WalEntry {
        lsn: crate::storage::wal::LSN(lsn),
        timestamp: HybridTimestamp::new_unchecked(1, 0),
        operation: WalOperation::CreateNode {
            version_id: None,
            node_id: NodeId::new(lsn).unwrap(),
            label: GLOBAL_INTERNER.intern("TcpTest").unwrap(),
            properties: props,
            valid_from: HybridTimestamp::new_unchecked(1, 0),
            provenance: None,
        },
        checksum: 0,
        framed: true,
        segment_version: None,
    }
}

fn small_entry(lsn: u64) -> WalEntry {
    WalEntry {
        lsn: crate::storage::wal::LSN(lsn),
        timestamp: HybridTimestamp::new_unchecked(1, 0),
        operation: WalOperation::CreateNode {
            version_id: None,
            node_id: NodeId::new(lsn).unwrap(),
            label: GLOBAL_INTERNER.intern("TcpTest").unwrap(),
            properties: PropertyMap::new(),
            valid_from: HybridTimestamp::new_unchecked(1, 0),
            provenance: None,
        },
        checksum: 0,
        framed: true,
        segment_version: None,
    }
}

/// Review finding #6 (Issue #3355): a batch whose full encoding exceeds
/// MAX_FRAME_SIZE must be truncated to the prefix that fits (>= 1 entry)
/// and shipped, never errored -- erroring closed the connection and
/// neither side ever shrank the batch, stalling replication forever.
#[test]
fn oversize_batch_is_truncated_not_errored() {
    // Three ~28 MiB entries: any two fit a 64 MiB + headroom frame, all
    // three do not.
    let entries = vec![
        big_entry(1, 28 * 1024 * 1024),
        big_entry(2, 28 * 1024 * 1024),
        big_entry(3, 28 * 1024 * 1024),
    ];
    let payload =
        encode_entries_payload(3, 0, &entries, &[], PROTOCOL_VERSION).expect("must not error");
    assert!(payload.len() <= MAX_FRAME_SIZE as usize);

    let (header, decoded) = decode_entries_payload(&payload, PROTOCOL_VERSION).expect("decode");
    assert_eq!(header.count as usize, decoded.len());
    assert!(
        !decoded.is_empty() && decoded.len() < 3,
        "expected a truncated non-empty prefix, got {} of 3",
        decoded.len()
    );
    // Dense prefix from the first entry -- never a mid-batch selection.
    assert_eq!(decoded[0].lsn.0, 1);
    for (i, e) in decoded.iter().enumerate() {
        assert_eq!(e.lsn.0, 1 + i as u64);
    }
}

/// A small batch round-trips exactly (count preserved, all entries).
#[test]
fn small_batch_roundtrips_completely() {
    let entries = vec![small_entry(7), small_entry(8), small_entry(9)];
    let payload = encode_entries_payload(9, 123, &entries, &[], PROTOCOL_VERSION).expect("encode");
    let (header, decoded) = decode_entries_payload(&payload, PROTOCOL_VERSION).expect("decode");
    assert_eq!(header.count, 3);
    assert_eq!(header.primary_flushed_lsn, 9);
    assert_eq!(header.primary_wallclock_micros, 123);
    assert_eq!(decoded.len(), 3);
    assert_eq!(decoded[2].lsn.0, 9);
}

/// Any single legal WAL entry (up to MAX_WAL_ENTRY_SIZE) must fit one
/// frame: MAX_FRAME_SIZE carries headroom for the framing overhead.
#[test]
fn single_near_max_entry_ships() {
    // ~63.9 MiB payload: within the WAL's own 64 MiB entry cap.
    let entries = vec![big_entry(1, 63 * 1024 * 1024 + 900 * 1024)];
    let payload = encode_entries_payload(1, 0, &entries, &[], PROTOCOL_VERSION).expect("must fit");
    assert!(payload.len() <= MAX_FRAME_SIZE as usize);
    let (header, decoded) = decode_entries_payload(&payload, PROTOCOL_VERSION).expect("decode");
    assert_eq!(header.count, 1);
    assert_eq!(decoded.len(), 1);
}

/// Issue #3897: skipped LSN ranges cross the wire.
#[test]
fn skipped_ranges_roundtrip() {
    let entries = vec![small_entry(7), small_entry(9), small_entry(12)];
    let skipped = [
        LsnRange { start: 8, end: 9 },
        LsnRange { start: 10, end: 12 },
    ];
    let payload =
        encode_entries_payload(12, 0, &entries, &skipped, PROTOCOL_VERSION).expect("encode");
    let (header, decoded) = decode_entries_payload(&payload, PROTOCOL_VERSION).expect("decode");
    assert_eq!(header.skipped, skipped.to_vec());
    assert_eq!(decoded.len(), 3);
}

/// When the frame cap truncates the batch, no skip stays after the last
/// packed entry.
#[test]
fn truncated_batch_drops_trailing_skips() {
    let entries = vec![
        big_entry(1, 28 * 1024 * 1024),
        big_entry(2, 28 * 1024 * 1024),
        big_entry(4, 28 * 1024 * 1024),
    ];
    let skipped = [LsnRange { start: 3, end: 4 }];
    let payload =
        encode_entries_payload(4, 0, &entries, &skipped, PROTOCOL_VERSION).expect("encode");
    let (header, decoded) = decode_entries_payload(&payload, PROTOCOL_VERSION).expect("decode");
    assert_eq!(decoded.len(), 2, "the third entry does not fit");
    assert!(header.skipped.is_empty(), "{:?}", header.skipped);
}

/// A header from a peer without Issue #3897 has no `skipped` key.
#[test]
fn header_without_skipped_decodes_as_dense() {
    let v = json!({"primary_flushed_lsn": 3, "primary_wallclock_micros": 0, "count": 0});
    let header = EntriesHeaderMsg::from_value(&v).expect("decode");
    assert!(header.skipped.is_empty());
    // A dense batch sends no `skipped` key, so an old peer sees no change.
    let dense = EntriesHeaderMsg {
        skipped: Vec::new(),
        ..header
    };
    assert!(dense.to_value().get("skipped").is_none());
}

/// A malformed `skipped` value is a protocol error, not a dense batch.
#[test]
fn malformed_skipped_is_rejected() {
    for bad in [
        json!("x"),
        json!([[1]]),
        json!([[1, "2"]]),
        json!([[-1, 2]]),
    ] {
        let v = json!({
            "primary_flushed_lsn": 3,
            "primary_wallclock_micros": 0,
            "count": 0,
            "skipped": bad,
        });
        assert!(EntriesHeaderMsg::from_value(&v).is_none(), "{v}");
    }
}

/// The header budget counts only the skips sent with the packed entries.
/// Many skips later in the batch never stop the first entry from
/// shipping (Issue #3897 review).
#[test]
fn far_skips_do_not_block_a_near_max_first_entry() {
    let mut entries = vec![big_entry(1, 63 * 1024 * 1024 + 900 * 1024)];
    let mut skipped = Vec::new();
    for i in 0..5_000u64 {
        let lsn = 3 + i * 2;
        skipped.push(LsnRange {
            start: lsn - 1,
            end: lsn,
        });
        entries.push(small_entry(lsn));
    }
    let payload =
        encode_entries_payload(1, 0, &entries, &skipped, PROTOCOL_VERSION).expect("must ship");
    assert!(payload.len() <= MAX_FRAME_SIZE as usize);
    let (header, decoded) = decode_entries_payload(&payload, PROTOCOL_VERSION).expect("decode");
    assert_eq!(decoded[0].lsn.0, 1);
    assert!(decoded.len() < entries.len(), "the frame cap truncates");
    // One skip before each packed entry after the first, none after.
    assert_eq!(header.skipped.len(), decoded.len() - 1);
    let last = decoded.last().map(|e| e.lsn.0).unwrap();
    assert!(header.skipped.iter().all(|r| r.end <= last));
}

/// A client before protocol version 2 gets the dense prefix and no skips.
#[test]
fn old_client_gets_the_dense_prefix() {
    let mut entries = vec![small_entry(5), small_entry(6), small_entry(8)];
    let mut skipped = vec![LsnRange { start: 7, end: 8 }];
    dense_prefix_for_old_client(&mut entries, &mut skipped);
    assert_eq!(
        entries.iter().map(|e| e.lsn.0).collect::<Vec<_>>(),
        vec![5, 6]
    );
    assert!(skipped.is_empty());

    let mut dense = vec![small_entry(5)];
    let mut none = Vec::new();
    dense_prefix_for_old_client(&mut dense, &mut none);
    assert_eq!(dense.len(), 1);
}

/// End to end: a version-1 client (before Issue #3897) gets the dense
/// prefix up to the hole, never a batch with a gap that it would reject.
#[test]
fn version_1_client_gets_the_dense_prefix_over_the_wire() {
    use crate::storage::replication::hole_tests::{
        commit_past_a_hole, create, tiny_primary_config,
    };

    let dir = tempfile::tempdir().unwrap();
    let primary =
        Arc::new(crate::AletheiaDB::with_unified_config(tiny_primary_config(dir.path())).unwrap());
    create(&primary, "before").unwrap();
    let hole = commit_past_a_hole(&primary, "after");
    let server = ReplicationServer::start(Arc::clone(&primary), "127.0.0.1:0", "tok".into())
        .expect("start server");

    let fetch = |version: u32| {
        let mut stream = TcpStream::connect(server.local_addr()).unwrap();
        let hello = HelloMsg {
            token: "tok".into(),
            protocol_version: version,
        };
        write_frame(&mut stream, MSG_HELLO, &to_json(&hello).unwrap()).unwrap();
        let (msg_type, payload) = read_frame(&mut stream).unwrap();
        assert_eq!(msg_type, MSG_HELLO_ACK);
        let ack: HelloAckMsg = from_json(&payload).unwrap();
        assert_eq!(ack.protocol_version, version.min(PROTOCOL_VERSION));
        let req = FetchEntriesMsg {
            from_lsn: 1,
            max_entries: 100,
        };
        write_frame(&mut stream, MSG_FETCH_ENTRIES, &to_json(&req).unwrap()).unwrap();
        let (msg_type, payload) = read_frame(&mut stream).unwrap();
        assert_eq!(msg_type, MSG_ENTRIES);
        decode_entries_payload(&payload, version).unwrap()
    };

    let (header, entries) = fetch(1);
    assert!(header.skipped.is_empty());
    assert_eq!(
        entries.iter().map(|e| e.lsn.0).collect::<Vec<_>>(),
        (1..hole).collect::<Vec<_>>()
    );

    let (header, entries) = fetch(2);
    assert_eq!(
        header.skipped,
        vec![LsnRange {
            start: hole,
            end: hole + 1
        }]
    );
    assert!(entries.last().is_some_and(|e| e.lsn.0 > hole));
    assert!(create_version_ids(&entries).iter().all(Option::is_none));

    // Version 3 adds the version id of each create (Issue #4143).
    let (_, entries) = fetch(3);
    let ids = create_version_ids(&entries);
    assert!(!ids.is_empty() && ids.iter().all(Option::is_some));
}

/// The version id of each node create in `entries`.
fn create_version_ids(entries: &[WalEntry]) -> Vec<Option<crate::core::id::VersionId>> {
    entries
        .iter()
        .filter_map(|e| match e.operation {
            WalOperation::CreateNode { version_id, .. } => Some(version_id),
            _ => None,
        })
        .collect()
}

/// A replica that talks to a primary of protocol version 2 (0.4.0) reads its
/// entries, which have no version id on a create (Issue #4143).
#[test]
fn replica_reads_the_entries_of_a_version_2_primary() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let primary = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut stream = Conn::Plain(stream);
        let (_, payload) = read_frame(&mut stream).unwrap();
        let hello: HelloMsg = from_json(&payload).unwrap();
        let ack = HelloAckMsg {
            protocol_version: hello.protocol_version.min(2),
        };
        write_frame(&mut stream, MSG_HELLO_ACK, &to_json(&ack).unwrap()).unwrap();
        let _ = read_frame(&mut stream).unwrap();
        let payload =
            encode_entries_payload(2, 0, &[small_entry(1), small_entry(2)], &[], 2).unwrap();
        write_frame(&mut stream, MSG_ENTRIES, &payload).unwrap();
    });

    let outcome = TcpSource::new(addr, "tok").fetch_entries(1, 10).unwrap();
    primary.join().unwrap();
    let FetchOutcome::Entries { entries, .. } = outcome else {
        panic!("expected entries");
    };
    assert_eq!(
        entries.iter().map(|e| e.lsn.0).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(create_version_ids(&entries), vec![None, None]);
}
