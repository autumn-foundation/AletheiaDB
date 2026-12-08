use super::*;

#[test]
fn disabled_is_always_unlimited_and_ignores_overrides() {
    let cfg = QueryLimitsConfig::disabled();
    assert_eq!(
        cfg.effective(None).unwrap(),
        EffectiveQueryLimits::unlimited()
    );
    let over = QueryLimitsOverride {
        timeout_ms: Some(1),
        max_result_rows: Some(1),
        max_response_bytes: Some(1),
    };
    // Even an over-restrictive/over-large override is ignored when disabled.
    assert_eq!(
        cfg.effective(Some(&over)).unwrap(),
        EffectiveQueryLimits::unlimited()
    );
}

#[test]
fn default_applies_server_defaults_with_no_override() {
    let cfg = QueryLimitsConfig::default();
    let eff = cfg.effective(None).unwrap();
    assert_eq!(eff.timeout_ms, DEFAULT_QUERY_TIMEOUT_MS);
    assert_eq!(eff.max_result_rows, DEFAULT_MAX_RESULT_ROWS);
    assert_eq!(eff.max_response_bytes, DEFAULT_MAX_RESPONSE_BYTES);
}

#[test]
fn empty_override_is_equivalent_to_none() {
    let cfg = QueryLimitsConfig::default();
    let empty = QueryLimitsOverride::default();
    assert!(empty.is_empty());
    assert_eq!(
        cfg.effective(Some(&empty)).unwrap(),
        cfg.effective(None).unwrap()
    );
}

#[test]
fn override_below_default_is_honored() {
    let cfg = QueryLimitsConfig::default();
    let over = QueryLimitsOverride {
        timeout_ms: Some(500),
        max_result_rows: Some(5),
        max_response_bytes: Some(1024),
    };
    let eff = cfg.effective(Some(&over)).unwrap();
    assert_eq!(eff.timeout_ms, 500);
    assert_eq!(eff.max_result_rows, 5);
    assert_eq!(eff.max_response_bytes, 1024);
}

#[test]
fn override_above_ceiling_is_rejected_per_dimension() {
    let cfg = QueryLimitsConfig::default();
    for (over, dim, ceiling) in [
        (
            QueryLimitsOverride {
                timeout_ms: Some(DEFAULT_MAX_QUERY_TIMEOUT_MS + 1),
                ..Default::default()
            },
            LimitDimension::WallClockTimeout,
            DEFAULT_MAX_QUERY_TIMEOUT_MS,
        ),
        (
            QueryLimitsOverride {
                max_result_rows: Some(DEFAULT_MAX_RESULT_ROWS_CEILING + 1),
                ..Default::default()
            },
            LimitDimension::ResultRows,
            DEFAULT_MAX_RESULT_ROWS_CEILING as u64,
        ),
        (
            QueryLimitsOverride {
                max_response_bytes: Some(DEFAULT_MAX_RESPONSE_BYTES_CEILING + 1),
                ..Default::default()
            },
            LimitDimension::ResultBytes,
            DEFAULT_MAX_RESPONSE_BYTES_CEILING as u64,
        ),
    ] {
        let err = cfg.effective(Some(&over)).unwrap_err();
        assert_eq!(err.dimension, dim);
        assert_eq!(err.ceiling, ceiling);
    }
}

#[test]
fn override_zero_under_finite_ceiling_is_rejected() {
    let cfg = QueryLimitsConfig::default();
    let over = QueryLimitsOverride {
        timeout_ms: Some(0),
        ..Default::default()
    };
    let err = cfg.effective(Some(&over)).unwrap_err();
    assert_eq!(err.dimension, LimitDimension::WallClockTimeout);
    assert_eq!(err.requested, 0);
}

#[test]
fn override_zero_under_no_ceiling_means_unlimited() {
    let cfg = QueryLimitsConfig {
        max_timeout_ms: 0, // no ceiling
        ..QueryLimitsConfig::default()
    };
    let over = QueryLimitsOverride {
        timeout_ms: Some(0),
        ..Default::default()
    };
    assert_eq!(cfg.effective(Some(&over)).unwrap().timeout_ms, 0);
}

#[test]
fn default_above_ceiling_is_clamped_to_ceiling() {
    let cfg = QueryLimitsConfig {
        default_timeout_ms: 1_000_000,
        max_timeout_ms: 500,
        ..QueryLimitsConfig::default()
    };
    assert_eq!(cfg.effective(None).unwrap().timeout_ms, 500);
}

#[test]
fn counters_record_per_dimension() {
    let c = LimitCounters::default();
    c.record_termination(LimitDimension::WallClockTimeout);
    c.record_termination(LimitDimension::ResultBytes);
    c.record_termination(LimitDimension::ResultBytes);
    c.record_termination(LimitDimension::ResultRows); // not counted
    c.record_termination(LimitDimension::Memory);
    c.record_override_rejected();
    let s = c.snapshot();
    assert_eq!(s.wall_clock_timeout, 1);
    assert_eq!(s.result_bytes, 2);
    assert_eq!(s.memory_bytes, 1);
    assert_eq!(s.override_rejected, 1);
}

#[test]
fn memory_dimension_token_is_stable() {
    assert_eq!(LimitDimension::Memory.as_str(), "memory_bytes");
}

#[test]
fn memory_budget_is_off_under_default_and_disabled() {
    // Default-off: even the (enabled) default config leaves the memory
    // dimension unlimited, so no existing behavior changes.
    assert_eq!(
        QueryLimitsConfig::default()
            .effective(None)
            .unwrap()
            .max_query_memory_bytes,
        0
    );
    assert_eq!(
        QueryLimitsConfig::disabled()
            .effective(None)
            .unwrap()
            .max_query_memory_bytes,
        0
    );
}

#[test]
fn memory_default_is_applied_when_opted_in() {
    let cfg = QueryLimitsConfig {
        default_max_query_memory_bytes: 4096,
        ..QueryLimitsConfig::default()
    };
    assert_eq!(cfg.effective(None).unwrap().max_query_memory_bytes, 4096);
}

#[test]
fn memory_default_above_ceiling_is_clamped_to_ceiling() {
    let cfg = QueryLimitsConfig {
        default_max_query_memory_bytes: 1_000_000,
        max_query_memory_bytes: 4096, // finite ceiling
        ..QueryLimitsConfig::default()
    };
    assert_eq!(cfg.effective(None).unwrap().max_query_memory_bytes, 4096);
}

/// Clone class `limits::merge_dimension`: this copy must give the result the
/// shared case table gives for every case, and name the dimension it was
/// called with when it rejects an override.
#[test]
fn merge_dimension_matches_shared_spec() {
    for case in crate::query::limits::test_merge_spec::MERGE_DIMENSION_SPEC {
        let got = merge_dimension(
            case.default_v,
            case.ceiling,
            case.override_v,
            LimitDimension::Memory,
        );
        if let Err(e) = &got {
            assert_eq!(e.dimension, LimitDimension::Memory, "{case:?}");
        }
        assert_eq!(
            got.map_err(|e| (e.requested, e.ceiling)),
            case.expected,
            "{case:?}"
        );
    }
}
