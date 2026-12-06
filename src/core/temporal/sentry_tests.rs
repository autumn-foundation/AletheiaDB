use super::*;

#[test]
fn test_sentry_bitemporal_is_current_mixed_state() {
    // 🛡️ Sentry Test: Verify BiTemporalInterval::is_current() correctly handles mixed states.
    // This test ensures that if only one dimension is open (current), is_current() returns false.
    // It specifically targets mutants that might replace `&&` with `||` in the implementation.

    let valid_start = 1000.into();
    let valid_end = 2000.into();
    let tx_start = 3000.into();

    let interval = BiTemporalInterval::new(
        TimeRange::new(valid_start, valid_end).unwrap(), // Closed (not current)
        TimeRange::from(tx_start),                       // Open (current)
    );

    assert!(!interval.is_currently_valid());
    assert!(interval.is_currently_recorded());

    // Assert that is_current() is false. If implementation used OR, this would be true.
    assert!(
        !interval.is_current(),
        "is_current() should be false if one dimension is closed"
    );
}

#[test]
fn test_sentry_iso8601_format_content() {
    // 🛡️ Sentry Test: Verify time::to_iso8601 produces expected content.
    // This targets arithmetic mutants (e.g., replacing / with %) that would produce
    // wildly incorrect second values in the output string.

    let secs = 1609459200; // 2021-01-01 00:00:00 UTC
    let ts = time::from_secs(secs);
    let output = time::to_iso8601(ts);

    if cfg!(windows) {
        // On Windows, SystemTime debug format is "SystemTime { intervals: <count> }"
        // intervals are 100ns ticks since 1601-01-01
        // 1609459200 seconds (Unix epoch to 2021) + 11644473600 seconds (1601 to 1970)
        // = 13253932800 seconds total
        // * 10,000,000 (ticks per second) = 132539328000000000
        let expected = "132539328000000000";
        assert!(
            output.contains(expected),
            "to_iso8601 output should contain expected intervals on Windows. Got: {}",
            output
        );
    } else {
        // On Unix-like systems, Debug format usually contains "tv_sec: <seconds>"
        assert!(
            output.contains(&secs.to_string()),
            "to_iso8601 output should contain the seconds timestamp. Got: {}",
            output
        );
    }
}

#[test]
fn test_sentry_time_range_display_format() {
    // 🛡️ Sentry Test: Verify Display implementation for TimeRange.
    // Ensures proper bracketing [ ) for ranges.

    let start = 100.into();
    let end = 200.into();

    // Closed range
    let closed = TimeRange::new(start, end).unwrap();
    let closed_str = format!("{}", closed);
    assert!(closed_str.starts_with("["));
    assert!(closed_str.ends_with(")"));
    assert!(closed_str.contains(", "));

    // Open range
    let open = TimeRange::from(start);
    let open_str = format!("{}", open);
    assert!(open_str.starts_with("["));
    assert!(open_str.ends_with(")"));
    assert!(open_str.contains("current"));
}

#[test]
fn test_sentry_overlaps_strict_inequality() {
    // 🛡️ Sentry Test: Verify strict inequality in overlaps().
    // Explicitly check the touching case from the other direction.

    let r1 = TimeRange::new(100.into(), 200.into()).unwrap();
    let r2 = TimeRange::new(200.into(), 300.into()).unwrap();

    // r2 overlaps r1? 200 < 200 is False.
    // If logic was <=, it would be True.
    assert!(
        !r2.overlaps(&r1),
        "Touching ranges should not overlap (checking symmetry)"
    );
}

#[test]
fn test_sentry_contains_range_strict_inequality() {
    // 🛡️ Sentry Test: Verify strict inequality in contains_range().
    // Specifically check exact end boundary match.

    let outer = TimeRange::new(100.into(), 300.into()).unwrap();
    let inner = TimeRange::new(200.into(), 300.into()).unwrap();

    // outer.end (300) == inner.end (300)
    // Logic requires inner.end <= outer.end.
    // If logic was <, this would fail.
    assert!(
        outer.contains_range(&inner),
        "Should contain range ending at exact same time"
    );
}

#[test]
fn test_sentry_iso8601_precision() {
    // 🛡️ Sentry Test: Verify sub-second precision in ISO 8601 output.
    // This targets mutants that break nanosecond calculation.

    let secs = 1609459200;
    let micros = 123456;
    let ts = HybridTimestamp::new_unchecked(secs * 1_000_000 + micros, 0);
    let output = time::to_iso8601(ts);

    // Expected nanoseconds: 123456000
    if cfg!(windows) {
        // On Windows, SystemTime debug format is "SystemTime { intervals: <count> }"
        // intervals are 100ns ticks since 1601-01-01.
        // Base seconds (1601 to 1970) = 11644473600.
        // Target seconds (1970 to 2021) = 1609459200.
        // Total seconds = 13253932800.
        // Total ticks from seconds = 13253932800 * 10_000_000 = 132539328000000000.
        // Ticks from microseconds = 123456 * 10 = 1234560.
        // Total ticks = 132539328001234560.
        // We check for the fractional part contribution or the exact tick count.
        // Since the output observed is "intervals: 132539328001234560", we check for that suffix.
        assert!(
            output.contains("1234560"),
            "Output should contain the fractional ticks (1234560): {}",
            output
        );
    } else {
        // On Unix-like systems, Debug format usually contains "tv_nsec: 123456000".
        assert!(
            output.contains("123456000"),
            "Output should contain nanoseconds (123456000): {}",
            output
        );
    }
}

#[test]
fn test_sentry_max_valid_timestamp_value() {
    // 🛡️ Sentry Test: Verify MAX_VALID_TIMESTAMP allows reasonably large values.
    // This targets mutants that drastically reduce MAX_VALID_TIMESTAMP (e.g. replace - with /).

    // i64::MAX is ~9e18. i64::MAX / 1000 is ~9e15.
    // We want to ensure we can store something larger than 9e15.
    // 9e15 micros is ~285 years.
    // Wait, i64::MAX micros is ~292,000 years.
    // If we mutate to i64::MAX / 1000, we limit to ~292 years.
    // Current time is ~1.7e15 micros (2024).
    // So i64::MAX / 1000 (9e15) is still future (year ~2250).
    // But we want to support timestamps far in the future (e.g. year 3000).

    // Let's just pick a value close to i64::MAX, e.g. i64::MAX - 2000.
    // If MAX_VALID_TIMESTAMP is i64::MAX / 1000, this will fail.

    let large_val = i64::MAX - 2000;
    let ts = HybridTimestamp::new_unchecked(large_val, 0);

    // This should be accepted by TimeRange::new if MAX_VALID_TIMESTAMP is correct.
    // But wait, TimeRange::new checks against MAX_VALID_TIMESTAMP.
    // If MAX_VALID_TIMESTAMP is correct (i64::MAX - 1000), then i64::MAX - 2000 < MAX_VALID_TIMESTAMP. OK.
    // If MAX_VALID_TIMESTAMP is mutated to (i64::MAX / 1000), then i64::MAX - 2000 > MAX_VALID_TIMESTAMP. Error.

    let result = TimeRange::new(ts, ts);
    assert!(
        result.is_ok(),
        "Should accept large timestamp close to i64::MAX"
    );
}

#[test]
fn test_sentry_contains_range_boundary_conditions() {
    // 🛡️ Sentry Test: Verify contains_range handles identical start/end points.
    // This targets mutants that replace <= with < in the implementation.

    // Outer: [100, 200)
    let outer = TimeRange::new(100.into(), 200.into()).unwrap();

    // Same start: [100, 150)
    let same_start = TimeRange::new(100.into(), 150.into()).unwrap();
    assert!(
        outer.contains_range(&same_start),
        "Should contain range with same start timestamp"
    );

    // Same end: [150, 200)
    let same_end = TimeRange::new(150.into(), 200.into()).unwrap();
    assert!(
        outer.contains_range(&same_end),
        "Should contain range with same end timestamp"
    );

    // Same range: [100, 200)
    let same_range = TimeRange::new(100.into(), 200.into()).unwrap();
    assert!(
        outer.contains_range(&same_range),
        "Should contain itself (reflexive)"
    );
}

#[test]
fn test_sentry_max_valid_timestamp_constant() {
    // 🛡️ Sentry Test: Verify MAX_VALID_TIMESTAMP is exactly i64::MAX - 1000.
    // This pins the reserved range size to prevent accidental drift.
    assert_eq!(
        MAX_VALID_TIMESTAMP,
        i64::MAX - 1000,
        "MAX_VALID_TIMESTAMP must be exactly i64::MAX - 1000 to preserve sentinel space"
    );
}

#[test]
fn test_sentry_point_range_is_empty() {
    // 🛡️ Sentry Test: Verify point range behavior.
    // A point range [T, T) is empty and contains nothing.
    let point = TimeRange::at(100.into());
    assert!(point.is_empty());
    assert!(!point.contains(100.into()));
    assert_eq!(point.duration_micros(), Some(0));
}

#[test]
fn test_sentry_point_range_no_overlap() {
    // 🛡️ Sentry Test: Verify empty range overlap logic.
    // An empty range cannot overlap any other range (intersection is empty).
    // Before Elenchus fix, this would return true.
    let point = TimeRange::at(100.into());
    let wide = TimeRange::new(0.into(), 200.into()).unwrap();

    assert!(
        !point.overlaps(&wide),
        "Empty range should not overlap anything"
    );
    assert!(
        !wide.overlaps(&point),
        "Range should not overlap empty range"
    );
    assert!(
        !point.overlaps(&point),
        "Empty range should not overlap itself"
    );
}

#[test]
fn test_sentry_duration_micros_overflow() {
    // 🛡️ Sentry Test: Verify duration_micros saturates instead of panicking on overflow.
    // This targets mutants that replace checked_sub with sub.

    let start = HybridTimestamp::new_unchecked(i64::MIN, 0);
    let end = HybridTimestamp::new_unchecked(MAX_VALID_TIMESTAMP, 0);

    let range = TimeRange::new(start, end).expect("Should create valid range with extreme start");

    assert_eq!(
        range.duration_micros(),
        Some(i64::MAX),
        "Duration should saturate at i64::MAX on overflow"
    );
}

#[test]
fn test_sentry_range_is_not_empty_for_valid_interval() {
    // 🛡️ Sentry Test: Verify is_empty() returns false for non-empty ranges.
    // This targets mutants that make is_empty() always return true.

    let range = TimeRange::new(100.into(), 200.into()).unwrap();
    assert!(!range.is_empty(), "Range [100, 200) should not be empty");
}

#[test]
fn test_sentry_timerange_at_timestamp_max() {
    // 🛡️ Sentry Test: Verify TimeRange::at() accepts TIMESTAMP_MAX.
    // This targets the mutant `if ... timestamp != TIMESTAMP_MAX` -> `if ... timestamp == TIMESTAMP_MAX`.
    // If the check logic is inverted, this call will panic because TIMESTAMP_MAX > MAX_VALID_TIMESTAMP.
    let range = TimeRange::at(TIMESTAMP_MAX);
    assert_eq!(range.start(), TIMESTAMP_MAX);
    assert_eq!(range.end(), TIMESTAMP_MAX);
    assert!(range.is_empty());
}

#[test]
fn test_sentry_timerange_new_timestamp_max() {
    // 🛡️ Sentry Test: Verify TimeRange::new() accepts TIMESTAMP_MAX for start/end.
    // This targets the mutants in TimeRange::new() that invert the sentinel check logic.
    let range = TimeRange::new(TIMESTAMP_MAX, TIMESTAMP_MAX).unwrap();
    assert_eq!(range.start(), TIMESTAMP_MAX);
    assert_eq!(range.end(), TIMESTAMP_MAX);
}

#[test]
fn test_sentry_timerange_close_at_timestamp_max() {
    // 🛡️ Sentry Test: Verify TimeRange::close_at() accepts TIMESTAMP_MAX.
    // This targets the mutant in TimeRange::close_at() that inverts the sentinel check logic.
    let range = TimeRange::from(100.into());
    let closed = range.close_at(TIMESTAMP_MAX).unwrap();
    assert_eq!(closed.end(), TIMESTAMP_MAX);
    assert!(closed.is_current());
}

#[test]
fn test_sentry_deserialize_rejects_inverted_range() {
    // 🛡️ Sentry Test: Verify TimeRange::deserialize rejects inverted ranges (start > end).
    // This targets mutants that remove or weaken the validation check in deserialize.
    // HybridTimestamp is 12 bytes: 8 bytes wallclock (i64 le), 4 bytes logical (u32 le).

    let mut bytes = Vec::new();

    // Start: 200
    bytes.extend_from_slice(&200i64.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());

    // End: 100
    bytes.extend_from_slice(&100i64.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());

    let result = TimeRange::deserialize(&bytes);

    assert!(result.is_err(), "Should reject range where start > end");

    // Check error message
    let err = result.unwrap_err();
    assert!(format!("{}", err).contains("Deserialized TimeRange invalid"));
}

#[test]
#[should_panic(expected = "exceeds MAX_VALID_TIMESTAMP")]
fn test_sentry_timerange_from_exceeds_max_valid() {
    // 🛡️ Sentry Test: Verify TimeRange::from panics if start > MAX_VALID_TIMESTAMP
    let ts = HybridTimestamp::new_unchecked(MAX_VALID_TIMESTAMP + 1, 0);
    let _ = TimeRange::from(ts);
}

#[test]
#[should_panic(expected = "exceeds MAX_VALID_TIMESTAMP")]
fn test_sentry_timerange_at_exceeds_max_valid() {
    // 🛡️ Sentry Test: Verify TimeRange::at panics if timestamp > MAX_VALID_TIMESTAMP
    let ts = HybridTimestamp::new_unchecked(MAX_VALID_TIMESTAMP + 1, 0);
    let _ = TimeRange::at(ts);
}

#[test]
fn test_sentry_timerange_close_at_exceeds_max_valid() {
    // 🛡️ Sentry Test: Verify TimeRange::close_at returns error if end > MAX_VALID_TIMESTAMP
    let open = TimeRange::from(100.into());
    let ts = HybridTimestamp::new_unchecked(MAX_VALID_TIMESTAMP + 1, 0);
    let result = open.close_at(ts);
    assert!(result.is_err());
}

#[test]
fn test_sentry_overlaps_empty_range_inside_non_empty() {
    // 🛡️ Sentry Test: Verify overlaps() returns false when one range is empty, even if inside the other
    // This targets the || mutant in is_empty() checks
    let wide = TimeRange::new(100.into(), 200.into()).unwrap();
    let point = TimeRange::at(150.into());

    assert!(
        !wide.overlaps(&point),
        "Non-empty range should not overlap an empty range inside it"
    );
    assert!(
        !point.overlaps(&wide),
        "Empty range should not overlap a non-empty range"
    );
}

#[test]
fn test_sentry_bitemporal_deserialize_excess_bytes() {
    // 🛡️ Sentry Test: Verify BiTemporalInterval::deserialize returns correct consumed length
    // even if given a buffer larger than required (kills < vs == mutant)
    let interval = BiTemporalInterval::now(100.into(), 200.into());
    let mut bytes = interval.serialize();
    bytes.push(0xFF); // length is now 49

    let (parsed, consumed) = BiTemporalInterval::deserialize(&bytes).unwrap();
    assert_eq!(parsed, interval);
    assert_eq!(consumed, 48, "Should consume exactly 48 bytes");
}
