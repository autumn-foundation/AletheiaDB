use super::*;

fn micros_of(rfc: &str) -> i64 {
    parse_boundary_micros(rfc).unwrap()
}

#[test]
fn parse_rfc3339_and_micros_agree() {
    // 2024-01-01T00:00:00Z == 1704067200 seconds == 1704067200_000_000 us.
    let a = parse_boundary_micros("2024-01-01T00:00:00Z").unwrap();
    let b = parse_boundary_micros("1704067200000000").unwrap();
    assert_eq!(a, b);
    assert_eq!(a, 1_704_067_200_000_000);
}

#[test]
fn parse_bare_date_is_utc_midnight() {
    let a = parse_boundary_micros("2024-01-01").unwrap();
    assert_eq!(a, 1_704_067_200_000_000);
}

#[test]
fn parse_rejects_garbage() {
    assert!(matches!(
        parse_boundary_micros("not-a-time"),
        Err(WindowError::BadTimestamp(_))
    ));
}

#[test]
fn format_round_trips_rfc3339() {
    let m = 1_704_067_200_000_000;
    assert_eq!(format_rfc3339(m), "2024-01-01T00:00:00.000000Z");
}

#[test]
fn fixed_day_windows_tile_exactly() {
    let start = micros_of("2024-01-01T00:00:00Z");
    let end = micros_of("2024-01-04T00:00:00Z");
    let gran = WindowGranularity {
        count: 1,
        unit: WindowUnit::Day,
    };
    let ws = generate_windows(start, end, gran).unwrap();
    assert_eq!(ws.len(), 3);
    assert_eq!(ws[0].start_micros, start);
    assert_eq!(ws[0].end_micros, micros_of("2024-01-02T00:00:00Z"));
    assert_eq!(ws[2].end_micros, end);
    // Union == [start, end): contiguous, no gap/overlap.
    for pair in ws.windows(2) {
        assert_eq!(pair[0].end_micros, pair[1].start_micros);
    }
}

#[test]
fn last_window_clamped_to_end() {
    // 2.5 days at 1-day granularity -> last window is a half day, clamped.
    let start = micros_of("2024-01-01T00:00:00Z");
    let end = micros_of("2024-01-03T12:00:00Z");
    let gran = WindowGranularity {
        count: 1,
        unit: WindowUnit::Day,
    };
    let ws = generate_windows(start, end, gran).unwrap();
    assert_eq!(ws.len(), 3);
    let last = ws.last().unwrap();
    assert_eq!(last.start_micros, micros_of("2024-01-03T00:00:00Z"));
    assert_eq!(last.end_micros, end);
    assert!(last.end_micros - last.start_micros < MICROS_PER_DAY);
}

#[test]
fn calendar_months_have_variable_length() {
    // Jan, Feb (leap 2024), Mar starts.
    let start = micros_of("2024-01-01T00:00:00Z");
    let end = micros_of("2024-04-01T00:00:00Z");
    let gran = WindowGranularity {
        count: 1,
        unit: WindowUnit::Month,
    };
    let ws = generate_windows(start, end, gran).unwrap();
    assert_eq!(ws.len(), 3);
    assert_eq!(ws[0].start_micros, micros_of("2024-01-01T00:00:00Z"));
    assert_eq!(ws[0].end_micros, micros_of("2024-02-01T00:00:00Z"));
    assert_eq!(ws[1].end_micros, micros_of("2024-03-01T00:00:00Z"));
    assert_eq!(ws[2].end_micros, end);
    // January has 31 days, February 2024 has 29 (leap).
    assert_eq!(ws[0].end_micros - ws[0].start_micros, 31 * MICROS_PER_DAY);
    assert_eq!(ws[1].end_micros - ws[1].start_micros, 29 * MICROS_PER_DAY);
}

#[test]
fn quarter_is_three_months() {
    let start = micros_of("2024-01-01T00:00:00Z");
    let end = micros_of("2024-07-01T00:00:00Z");
    let gran = WindowGranularity {
        count: 1,
        unit: WindowUnit::Quarter,
    };
    let ws = generate_windows(start, end, gran).unwrap();
    assert_eq!(ws.len(), 2);
    assert_eq!(ws[0].end_micros, micros_of("2024-04-01T00:00:00Z"));
}

#[test]
fn year_end_of_month_clamps() {
    // Jan 31 + 1 month clamps to Feb 29 (2024 leap year), chrono behavior.
    let start = micros_of("2024-01-31T00:00:00Z");
    let next = step(
        start,
        WindowGranularity {
            count: 1,
            unit: WindowUnit::Month,
        },
    )
    .unwrap();
    assert_eq!(next, micros_of("2024-02-29T00:00:00Z"));
}

#[test]
fn zero_count_and_empty_range_rejected() {
    let s = micros_of("2024-01-01T00:00:00Z");
    let e = micros_of("2024-02-01T00:00:00Z");
    assert_eq!(
        generate_windows(
            s,
            e,
            WindowGranularity {
                count: 0,
                unit: WindowUnit::Day
            }
        ),
        Err(WindowError::ZeroCount)
    );
    assert_eq!(
        generate_windows(
            e,
            s,
            WindowGranularity {
                count: 1,
                unit: WindowUnit::Day
            }
        ),
        Err(WindowError::EmptyRange)
    );
    assert_eq!(
        generate_windows(
            s,
            s,
            WindowGranularity {
                count: 1,
                unit: WindowUnit::Day
            }
        ),
        Err(WindowError::EmptyRange)
    );
}

#[test]
fn too_many_windows_rejected() {
    let s = 0i64;
    let e = MICROS_PER_DAY * (MAX_WINDOWS as i64 + 10);
    let err = generate_windows(
        s,
        e,
        WindowGranularity {
            count: 1,
            unit: WindowUnit::Day,
        },
    )
    .unwrap_err();
    assert!(matches!(err, WindowError::TooManyWindows(_)));
}

#[test]
fn multi_count_units() {
    let s = micros_of("2024-01-01T00:00:00Z");
    let e = micros_of("2024-01-01T06:00:00Z");
    let ws = generate_windows(
        s,
        e,
        WindowGranularity {
            count: 2,
            unit: WindowUnit::Hour,
        },
    )
    .unwrap();
    assert_eq!(ws.len(), 3);
    assert_eq!(ws[0].end_micros, micros_of("2024-01-01T02:00:00Z"));
}

#[test]
fn unit_parse_singular_plural_case_insensitive() {
    assert_eq!(WindowUnit::parse("Month"), Some(WindowUnit::Month));
    assert_eq!(WindowUnit::parse("months"), Some(WindowUnit::Month));
    assert_eq!(WindowUnit::parse("HOURS"), Some(WindowUnit::Hour));
    assert_eq!(WindowUnit::parse("fortnight"), None);
}

#[test]
fn parse_naive_datetime_forms_are_utc() {
    // Naive date-times (no explicit offset) are interpreted as UTC, in both
    // the `T`-separated and space-separated forms, and must agree with the
    // equivalent RFC 3339 `Z` instant.
    let expected = micros_of("2024-03-04T05:06:07Z");
    assert_eq!(
        parse_boundary_micros("2024-03-04T05:06:07").unwrap(),
        expected
    );
    assert_eq!(
        parse_boundary_micros("2024-03-04 05:06:07").unwrap(),
        expected
    );
    // Whitespace around the token is tolerated.
    assert_eq!(
        parse_boundary_micros("  2024-03-04T05:06:07  ").unwrap(),
        expected
    );
}

#[test]
fn format_rfc3339_falls_back_for_out_of_range_micros() {
    // `i64::MAX` microseconds is far outside chrono's representable range,
    // so formatting falls back to the `<micros>us` token rather than
    // panicking.
    assert_eq!(format_rfc3339(i64::MAX), format!("{}us", i64::MAX));
}

#[test]
fn window_start_timestamp_matches_start_micros() {
    let w = Window {
        start_micros: 1_704_067_200_000_000,
        end_micros: 1_704_070_800_000_000,
    };
    assert_eq!(
        window_start_timestamp(&w),
        Timestamp::from(1_704_067_200_000_000)
    );
}

#[test]
fn parse_naive_datetime_accepts_fraction() {
    let a = parse_boundary_micros("2024-01-01T00:00:00").unwrap();
    assert_eq!(parse_boundary_micros("2024-01-01 00:00:00").unwrap(), a);
    assert_eq!(
        parse_boundary_micros("2024-01-01T00:00:00.5").unwrap(),
        a + 500_000
    );
}
