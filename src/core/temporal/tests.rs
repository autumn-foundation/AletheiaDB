use super::*;

#[test]
fn to_iso8601_handles_pre_epoch_without_panicking() {
    // A pre-1970 (negative wallclock) timestamp must not panic during formatting.
    let pre_epoch = HybridTimestamp::new_unchecked(-1_000_000, 0);
    let s = time::to_iso8601(pre_epoch);
    assert_eq!(s, "1969-12-31T23:59:59.000000Z");
    // Extreme negative must also be total.
    let extreme = HybridTimestamp::new_unchecked(i64::MIN, 0);
    assert_eq!(time::to_iso8601(extreme), format!("{}us", i64::MIN));
    // TIMESTAMP_MAX still renders as "current".
    assert_eq!(time::to_iso8601(TIMESTAMP_MAX), "current");
}

#[test]
fn test_time_range_creation() {
    let range = TimeRange::new(100.into(), 200.into()).unwrap();
    assert_eq!(range.start(), 100.into());
    assert_eq!(range.end(), 200.into());
    assert!(!range.is_current());
    assert!(range.is_closed());
}

#[test]
fn test_time_range_current() {
    let range = TimeRange::from(100.into());
    assert_eq!(range.start(), 100.into());
    assert_eq!(range.end(), TIMESTAMP_MAX);
    assert!(range.is_current());
    assert!(!range.is_closed());
}

#[test]
fn test_time_range_contains() {
    let range = TimeRange::new(100.into(), 200.into()).unwrap();
    assert!(!range.contains(99.into()));
    assert!(range.contains(100.into()));
    assert!(range.contains(150.into()));
    assert!(range.contains(199.into()));
    assert!(!range.contains(200.into())); // Exclusive end
}

#[test]
fn test_time_range_overlaps() {
    let r1 = TimeRange::new(100.into(), 200.into()).unwrap();
    let r2 = TimeRange::new(150.into(), 250.into()).unwrap();
    let r3 = TimeRange::new(200.into(), 300.into()).unwrap();
    let r4 = TimeRange::new(50.into(), 75.into()).unwrap();

    assert!(r1.overlaps(&r2));
    assert!(r2.overlaps(&r1));
    assert!(!r1.overlaps(&r3)); // Touching but not overlapping
    assert!(!r1.overlaps(&r4));
}

#[test]
fn test_time_range_overlaps_touching_repro() {
    let r1 = TimeRange::new(100.into(), 200.into()).unwrap();
    let r2 = TimeRange::new(200.into(), 300.into()).unwrap();

    // Ensure symmetry: neither should overlap the other
    // This prevents the mutant where "start < end" becomes "start <= end"
    // which would cause r2.overlaps(r1) to be true (200 <= 200)
    assert!(!r1.overlaps(&r2));
    assert!(!r2.overlaps(&r1));
}

#[test]
fn test_time_range_contains_range() {
    let outer = TimeRange::new(100.into(), 300.into()).unwrap();
    let inner = TimeRange::new(150.into(), 250.into()).unwrap();
    let overlapping = TimeRange::new(150.into(), 350.into()).unwrap();

    assert!(outer.contains_range(&inner));
    assert!(!inner.contains_range(&outer));
    assert!(!outer.contains_range(&overlapping));
}

#[test]
fn test_time_range_close_at() {
    let open = TimeRange::from(100.into());
    let closed = open.close_at(200.into()).unwrap();

    assert!(open.is_current());
    assert!(!closed.is_current());
    assert_eq!(closed.start(), 100.into());
    assert_eq!(closed.end(), 200.into());
}

#[test]
fn test_time_range_close_at_invalid() {
    let open = TimeRange::from(100.into());
    let result = open.close_at(50.into());
    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        TemporalError::InvalidTimeRange { .. }
    ));
}

#[test]
fn test_time_range_duration() {
    let range = TimeRange::new(100.into(), 500.into()).unwrap();
    assert_eq!(range.duration_micros(), Some(400.into()));

    let open = TimeRange::from(100.into());
    assert_eq!(open.duration_micros(), None);
}

#[test]
fn test_bitemporal_current() {
    let interval = BiTemporalInterval::current(1000.into());
    assert!(interval.is_currently_valid());
    assert!(interval.is_currently_recorded());
    assert!(interval.is_current());
}

#[test]
fn test_bitemporal_now() {
    let interval = BiTemporalInterval::now(1000.into(), 2000.into());
    assert_eq!(interval.valid_time().start(), 1000.into());
    assert_eq!(interval.transaction_time().start(), 2000.into());
    assert!(interval.is_currently_valid());
    assert!(interval.is_currently_recorded());
}

#[test]
fn test_bitemporal_visibility() {
    let interval = BiTemporalInterval::new(
        TimeRange::new(1000.into(), 2000.into()).unwrap(), // Valid from 1000 to 2000
        TimeRange::new(3000.into(), 4000.into()).unwrap(), // Recorded from 3000 to 4000
    );

    // Visible if both dimensions are in range
    assert!(interval.is_visible_at(1500.into(), 3500.into()));
    assert!(!interval.is_visible_at(500.into(), 3500.into())); // Before valid time
    assert!(!interval.is_visible_at(1500.into(), 2500.into())); // Before transaction time
    assert!(!interval.is_visible_at(2500.into(), 3500.into())); // After valid time
    assert!(!interval.is_visible_at(1500.into(), 4500.into())); // After transaction time

    // 🛡️ Sentry Test: Verify partial matches to kill mutant that changes && to ||
    // Valid time is in range, but transaction time is not
    assert!(!interval.is_visible_at(1500.into(), 2000.into()));
    // Transaction time is in range, but valid time is not
    assert!(!interval.is_visible_at(500.into(), 3500.into()));
}

#[test]
fn test_bitemporal_close() {
    let interval = BiTemporalInterval::now(1000.into(), 2000.into());

    let closed_valid = interval.close_valid_time(1500.into()).unwrap();
    assert!(!closed_valid.is_currently_valid());
    assert!(closed_valid.is_currently_recorded());
    assert_eq!(closed_valid.valid_time().end(), 1500.into());

    let closed_tx = interval.close_transaction_time(2500.into()).unwrap();
    assert!(closed_tx.is_currently_valid());
    assert!(!closed_tx.is_currently_recorded());
    assert_eq!(closed_tx.transaction_time().end(), 2500.into());

    let closed_both = interval.close_both(1500.into(), 2500.into()).unwrap();
    assert!(!closed_both.is_currently_valid());
    assert!(!closed_both.is_currently_recorded());
    assert_eq!(closed_both.valid_time().end(), 1500.into());
    assert_eq!(closed_both.transaction_time().end(), 2500.into());
}

#[test]
fn test_time_helpers() {
    let secs = 1234567890i64;
    let timestamp = time::from_secs(secs);
    assert_eq!(time::to_secs(timestamp), secs);

    let millis = 1234567890123i64;
    let timestamp = time::from_millis(millis);
    assert_eq!(time::to_millis(timestamp), millis);
}

#[test]
fn test_time_now() {
    let timestamp = time::now();
    // Should be after 2020-01-01 and before 2100-01-01
    assert!(timestamp > time::from_secs(1577836800));
    assert!(timestamp < time::from_secs(4102444800));
}

#[test]
fn test_time_range_invalid_returns_error() {
    // TimeRange::new should return an error for invalid ranges (start > end)
    let result = TimeRange::new(200.into(), 100.into());
    assert!(result.is_err());
    if let Err(crate::core::error::TemporalError::InvalidTimeRange { start, end }) = result {
        assert_eq!(start, 200.into());
        assert_eq!(end, 100.into());
    } else {
        panic!("Expected InvalidTimeRange error");
    }
}

#[test]
fn test_time_range_valid_returns_ok() {
    // TimeRange::new should return Ok for valid ranges
    let result = TimeRange::new(100.into(), 200.into());
    assert!(result.is_ok());
    let range = result.unwrap();
    assert_eq!(range.start(), 100.into());
    assert_eq!(range.end(), 200.into());
}

#[test]
fn test_time_range_equal_start_end_returns_ok() {
    // TimeRange::new should return Ok when start == end (point-in-time)
    let result = TimeRange::new(100.into(), 100.into());
    assert!(result.is_ok());
    let range = result.unwrap();
    assert_eq!(range.start(), 100.into());
    assert_eq!(range.end(), 100.into());
}

// Serialization tests

#[test]
fn test_timerange_serialize_roundtrip() {
    let ranges = [
        TimeRange::new(100.into(), 200.into()).unwrap(),
        TimeRange::from(1000.into()),
        TimeRange::at(500.into()),
        TimeRange::new(i64::MIN.into(), i64::MAX.into()).unwrap(),
        TimeRange::new(0.into(), 0.into()).unwrap(),
    ];
    for range in ranges {
        let bytes = range.serialize();
        assert_eq!(bytes.len(), 24); // Phase 2: 2 x 12-byte HybridTimestamp
        let (deserialized, consumed) = TimeRange::deserialize(&bytes).unwrap();
        assert_eq!(deserialized, range);
        assert_eq!(consumed, 24);
    }
}

#[test]
fn test_timerange_serialize_into() {
    let range = TimeRange::new(100.into(), 200.into()).unwrap();
    let mut buffer = Vec::new();
    range.serialize_into(&mut buffer);
    assert_eq!(buffer.len(), 24); // Phase 2: 2 x 12-byte HybridTimestamp
    let (deserialized, _) = TimeRange::deserialize(&buffer).unwrap();
    assert_eq!(deserialized, range);
}

#[test]
fn test_timerange_deserialize_truncated() {
    let result = TimeRange::deserialize(&[0; 23]); // Phase 2: 24 bytes needed
    assert!(result.is_err());
}

#[test]
fn test_bitemporal_serialize_roundtrip() {
    let intervals = [
        BiTemporalInterval::current(1000.into()),
        BiTemporalInterval::now(500.into(), 600.into()),
        BiTemporalInterval::new(
            TimeRange::new(100.into(), 200.into()).unwrap(),
            TimeRange::new(300.into(), 400.into()).unwrap(),
        ),
        BiTemporalInterval::new(TimeRange::from(0.into()), TimeRange::from(0.into())),
    ];
    for interval in intervals {
        let bytes = interval.serialize();
        assert_eq!(bytes.len(), 48); // Phase 2: 2 x 24-byte TimeRange
        let (deserialized, consumed) = BiTemporalInterval::deserialize(&bytes).unwrap();
        assert_eq!(deserialized, interval);
        assert_eq!(consumed, 48);
    }
}

#[test]
fn test_bitemporal_serialize_into() {
    let interval = BiTemporalInterval::new(
        TimeRange::new(100.into(), 200.into()).unwrap(),
        TimeRange::new(300.into(), 400.into()).unwrap(),
    );
    let mut buffer = Vec::new();
    interval.serialize_into(&mut buffer);
    assert_eq!(buffer.len(), 48); // Phase 2: 2 x 24-byte TimeRange
    let (deserialized, _) = BiTemporalInterval::deserialize(&buffer).unwrap();
    assert_eq!(deserialized, interval);
}

#[test]
fn test_bitemporal_deserialize_truncated() {
    let result = BiTemporalInterval::deserialize(&[0; 47]); // Phase 2: 48 bytes needed
    assert!(result.is_err());
}

#[test]
fn test_serialization_endianness() {
    // Phase 2: Verify HybridTimestamp little-endian format
    // Format: [start_wallclock:8][start_logical:4][end_wallclock:8][end_logical:4]
    let range = TimeRange::new(0x0102030405060708i64.into(), 0x1112131415161718i64.into()).unwrap();
    let bytes = range.serialize();

    assert_eq!(bytes.len(), 24); // Total size: 24 bytes

    // Start timestamp wallclock (bytes 0-7) - little-endian
    assert_eq!(bytes[0], 0x08, "start.wallclock LSB");
    assert_eq!(bytes[7], 0x01, "start.wallclock MSB");

    // Start timestamp logical (bytes 8-11) - should be 0
    assert_eq!(&bytes[8..12], &[0, 0, 0, 0], "start.logical should be 0");

    // End timestamp wallclock (bytes 12-19) - little-endian
    assert_eq!(bytes[12], 0x18, "end.wallclock LSB");
    assert_eq!(bytes[19], 0x11, "end.wallclock MSB");

    // End timestamp logical (bytes 20-23) - should be 0
    assert_eq!(&bytes[20..24], &[0, 0, 0, 0], "end.logical should be 0");
}

// =========================================================================
// Phase 2: HybridTimestamp Integration Tests
// =========================================================================

#[test]
fn test_timestamp_is_hybrid_timestamp() {
    // After Phase 2, Timestamp should be HybridTimestamp
    // time::now() should return HybridTimestamp
    let ts = time::now();

    // Should have wallclock component
    assert!(ts.wallclock() > 0);

    // Should have logical component (starts at 0)
    assert_eq!(ts.logical(), 0);
}

#[test]
fn test_time_range_with_hybrid_timestamps() {
    use crate::core::hlc::HybridTimestamp;

    // Create timestamps with different wallclocks
    let ts1 = HybridTimestamp::new(1000, 0).unwrap();
    let ts2 = HybridTimestamp::new(2000, 0).unwrap();

    // TimeRange should work with HybridTimestamp
    let range = TimeRange::new(ts1, ts2).unwrap();

    assert_eq!(range.start(), ts1);
    assert_eq!(range.end(), ts2);
}

#[test]
fn test_time_range_ordering_with_logical_component() {
    use crate::core::hlc::HybridTimestamp;

    // Same wallclock, different logical counters
    let ts1 = HybridTimestamp::new(1000, 0).unwrap();
    let ts2 = HybridTimestamp::new(1000, 1).unwrap();
    let ts3 = HybridTimestamp::new(1000, 2).unwrap();

    // HybridTimestamp ordering is lexicographic: wallclock first, then logical
    assert!(ts1 < ts2);
    assert!(ts2 < ts3);

    // TimeRange should respect this ordering
    let range = TimeRange::new(ts1, ts3).unwrap();
    assert!(range.contains(ts1));
    assert!(range.contains(ts2));
    assert!(!range.contains(ts3)); // Exclusive end
}

#[test]
fn test_bitemporal_with_hybrid_timestamps() {
    use crate::core::hlc::HybridTimestamp;

    let valid_start = HybridTimestamp::new(1000, 0).unwrap();
    let tx_start = HybridTimestamp::new(2000, 0).unwrap();

    let interval = BiTemporalInterval::now(valid_start, tx_start);

    assert_eq!(interval.valid_time().start(), valid_start);
    assert_eq!(interval.transaction_time().start(), tx_start);
}

#[test]
fn test_hybrid_timestamp_serialization_size() {
    use crate::core::hlc::HybridTimestamp;

    // HybridTimestamp is 12 bytes (8 wallclock + 4 logical)
    let ts = HybridTimestamp::new(1000, 5).unwrap();
    let serialized = ts.serialize();
    assert_eq!(serialized.len(), 12);

    // TimeRange with HybridTimestamp should be 24 bytes (2 × 12)
    let range = TimeRange::new(
        HybridTimestamp::new(1000, 0).unwrap(),
        HybridTimestamp::new(2000, 0).unwrap(),
    )
    .unwrap();
    let serialized = range.serialize();
    assert_eq!(serialized.len(), 24);

    // BiTemporalInterval should be 48 bytes (4 × 12)
    let interval = BiTemporalInterval::now(
        HybridTimestamp::new(1000, 0).unwrap(),
        HybridTimestamp::new(2000, 0).unwrap(),
    );
    let serialized = interval.serialize();
    assert_eq!(serialized.len(), 48);
}

#[test]
fn test_timestamp_max_with_hybrid_timestamp() {
    // TIMESTAMP_MAX should be representable as HybridTimestamp
    // It represents "infinity" or "current"
    assert_eq!(TIMESTAMP_MAX.wallclock(), i64::MAX);
    assert_eq!(TIMESTAMP_MAX.logical(), 0);
}

#[test]
fn test_contains_or_after_behavior() {
    use crate::core::hlc::HybridTimestamp;
    let start = HybridTimestamp::new(100, 0).unwrap();
    let end = HybridTimestamp::new(200, 0).unwrap();
    let range = TimeRange::new(start, end).unwrap();

    // Verify contains_or_after works as expected
    assert!(range.contains_or_after(start));
    assert!(range.contains_or_after(HybridTimestamp::new(150, 0).unwrap()));
    assert!(range.contains_or_after(end)); // Should be true (after start)
    assert!(range.contains_or_after(HybridTimestamp::new(300, 0).unwrap())); // Should be true
    assert!(!range.contains_or_after(HybridTimestamp::new(99, 0).unwrap())); // Should be false
}

#[test]
fn test_close_at_start_time() {
    use crate::core::hlc::HybridTimestamp;
    let start = HybridTimestamp::new(100, 0).unwrap();
    let range = TimeRange::from(start);

    // Should be able to close at start time (creating empty range)
    let closed = range.close_at(start).unwrap();
    assert_eq!(closed.start(), start);
    assert_eq!(closed.end(), start);
    assert!(closed.is_closed());
}

#[test]
fn test_max_valid_timestamp_boundary() {
    use crate::core::hlc::HybridTimestamp;
    let max_valid = HybridTimestamp::new(MAX_VALID_TIMESTAMP, 0).unwrap();

    // Should be able to create range with MAX_VALID_TIMESTAMP as start and end
    let range = TimeRange::new(max_valid, max_valid).unwrap();
    assert_eq!(range.start(), max_valid);

    let range2 = TimeRange::from(max_valid);
    assert_eq!(range2.start(), max_valid);

    // Should be able to create range ending at MAX_VALID_TIMESTAMP
    let almost_max = HybridTimestamp::new(MAX_VALID_TIMESTAMP - 100, 0).unwrap();
    let range3 = TimeRange::new(almost_max, max_valid).unwrap();
    assert_eq!(range3.end(), max_valid);
}

// =========================================================================
// Phase 1: True Bi-Temporal Support Tests (with_valid_time)
// =========================================================================

#[test]
fn test_with_valid_time_creates_separate_dimensions() {
    use crate::core::hlc::HybridTimestamp;

    let valid_from = HybridTimestamp::new(1000, 0).unwrap();
    let tx_time = HybridTimestamp::new(2000, 0).unwrap();

    let interval = BiTemporalInterval::with_valid_time(valid_from, tx_time);

    assert_eq!(interval.valid_time().start(), valid_from);
    assert_eq!(interval.transaction_time().start(), tx_time);
    assert_ne!(
        interval.valid_time().start(),
        interval.transaction_time().start()
    );
}

#[test]
fn test_with_valid_time_creates_open_ended_ranges() {
    use crate::core::hlc::HybridTimestamp;

    let valid_from = HybridTimestamp::new(1000, 0).unwrap();
    let tx_time = HybridTimestamp::new(2000, 0).unwrap();

    let interval = BiTemporalInterval::with_valid_time(valid_from, tx_time);

    // Both should be open-ended (end = TIMESTAMP_MAX)
    assert!(interval.valid_time().is_current());
    assert!(interval.transaction_time().is_current());
}

#[test]
fn test_with_valid_time_backdated_visibility() {
    use crate::core::hlc::HybridTimestamp;

    // Create interval: valid from Jan 1, recorded on Feb 1
    let jan_1 = HybridTimestamp::new(1_704_067_200_000_000, 0).unwrap(); // 2024-01-01
    let feb_1 = HybridTimestamp::new(1_706_745_600_000_000, 0).unwrap(); // 2024-02-01
    let jan_15 = HybridTimestamp::new(1_705_276_800_000_000, 0).unwrap(); // 2024-01-15

    let interval = BiTemporalInterval::with_valid_time(jan_1, feb_1);

    // Visible at valid_time=Jan 15, tx_time=Feb 1 (after recording)
    assert!(interval.is_visible_at(jan_15, feb_1));

    // NOT visible at valid_time=Jan 15, tx_time=Jan 15 (before recording)
    assert!(!interval.is_visible_at(jan_15, jan_15));
}

#[test]
fn test_contains_range_excludes_partial_overlap_start() {
    // Outer: [100, 200)
    let start = HybridTimestamp::new(100, 0).unwrap();
    let end = HybridTimestamp::new(200, 0).unwrap();
    let outer = TimeRange::new(start, end).unwrap();

    // Inner: [50, 150) - Starts before outer
    // This targets the potential missing `self.start <= other.start` check
    let inner_start = HybridTimestamp::new(50, 0).unwrap();
    let inner_end = HybridTimestamp::new(150, 0).unwrap();
    let inner = TimeRange::new(inner_start, inner_end).unwrap();

    // Should return false because inner.start < outer.start
    assert!(
        !outer.contains_range(&inner),
        "Range starting before outer should not be contained"
    );
}

#[test]
fn test_time_range_rejects_timestamps_exceeding_max_valid() {
    use crate::core::hlc::HybridTimestamp;

    // Test with MAX_VALID_TIMESTAMP + 1
    let invalid_ts = HybridTimestamp::new_unchecked(MAX_VALID_TIMESTAMP + 1, 0);
    let valid_ts = HybridTimestamp::new(100, 0).unwrap();

    // Test start timestamp validation
    // Use invalid_ts for both start and end to avoid InvalidTimeRange (start > end)
    let result = TimeRange::new(invalid_ts, invalid_ts);
    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        TemporalError::InvalidTimestamp { .. }
    ));

    // Test end timestamp validation
    let result = TimeRange::new(valid_ts, invalid_ts);
    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err(),
        TemporalError::InvalidTimestamp { .. }
    ));
}
