use super::*;

#[test]
fn test_default_config() {
    let config = ServerConfig::default();
    assert_eq!(config.port(), 1963);
    assert_eq!(config.host(), "0.0.0.0");
    assert!(!config.cors().is_permissive());
}

#[test]
fn test_new_with_port() {
    let config = ServerConfig::new(3000);
    assert_eq!(config.port(), 3000);
    assert_eq!(config.host(), "0.0.0.0");
}

#[test]
fn test_builder() {
    let config = ServerConfig::builder().port(9000).host("127.0.0.1").build();
    assert_eq!(config.port(), 9000);
    assert_eq!(config.host(), "127.0.0.1");
}

#[test]
fn test_bind_address() {
    let config = ServerConfig::builder().port(1963).host("localhost").build();
    assert_eq!(config.bind_address(), "localhost:1963");
}

#[test]
fn test_cors_permissive() {
    let cors = CorsConfig::permissive();
    assert!(cors.is_permissive());
    assert!(cors.allowed_origins().is_empty());
}

#[test]
fn test_cors_restrictive() {
    let cors = CorsConfig::restrictive();
    assert!(!cors.is_permissive());
    assert!(!cors.allowed_origins().is_empty());
}

#[test]
fn test_cors_allow_origin() {
    let cors = CorsConfig::restrictive().allow_origin("https://example.com");
    assert!(
        cors.allowed_origins()
            .contains(&"https://example.com".to_string())
    );
}

#[test]
fn test_builder_with_cors() {
    let config = ServerConfig::builder()
        .port(1963)
        .cors(CorsConfig::permissive())
        .build();
    assert!(config.cors().is_permissive());
}

#[test]
fn test_default_rate_limit() {
    let config = ServerConfig::default();
    assert_eq!(config.rate_limit().requests_per_second(), 10);
    assert_eq!(config.rate_limit().burst_size(), 20);
}

#[test]
fn rate_limiting_is_opt_in() {
    assert!(
        !ServerConfig::default().rate_limit().is_enabled(),
        "off by default"
    );
    assert!(!RateLimitConfig::disabled().is_enabled());
    let on = ServerConfig::builder()
        .rate_limit(RateLimitConfig::new(5, 9))
        .build();
    assert!(
        on.rate_limit().is_enabled(),
        "an explicit config turns it on"
    );
    assert_eq!(on.rate_limit().requests_per_second(), 5);
    assert_eq!(on.rate_limit().burst_size(), 9);
}

#[test]
fn test_custom_rate_limit() {
    let rate_limit = RateLimitConfig::new(100, 200);
    let config = ServerConfig::builder().rate_limit(rate_limit).build();
    assert_eq!(config.rate_limit().requests_per_second(), 100);
    assert_eq!(config.rate_limit().burst_size(), 200);
}

/// Auth defaults are conservative: Required mode, no bootstrap key,
/// no persist path (Issue #3350).
#[test]
fn test_default_auth_is_required() {
    let config = ServerConfig::default();
    assert_eq!(config.auth_mode(), AuthMode::Required);
    assert!(config.bootstrap_admin_key().is_none());
    assert!(config.auth_persist_path().is_none());
    assert!(config.resolved_auth_persist_path().is_none());

    // `new(port)` and the builder default the same way.
    assert_eq!(ServerConfig::new(3000).auth_mode(), AuthMode::Required);
    assert_eq!(
        ServerConfig::builder().build().auth_mode(),
        AuthMode::Required
    );
}

#[test]
fn test_auth_builder_settings() {
    let config = ServerConfig::builder()
        .auth_mode(AuthMode::Anonymous)
        .bootstrap_admin_key(SecretString::new("boot-key"))
        .auth_persist_path("/tmp/keys.json")
        .build();
    assert_eq!(config.auth_mode(), AuthMode::Anonymous);
    assert_eq!(
        config.bootstrap_admin_key().map(SecretString::expose),
        Some("boot-key")
    );
    assert_eq!(
        config.resolved_auth_persist_path(),
        Some(std::path::PathBuf::from("/tmp/keys.json"))
    );
}

#[test]
fn test_auth_persist_path_derives_from_data_dir() {
    let config = ServerConfig::builder().data_dir("/data/aletheia").build();
    assert_eq!(
        config.resolved_auth_persist_path(),
        Some(std::path::PathBuf::from("/data/aletheia/auth/keys.json"))
    );

    // Explicit path wins over the derivation.
    let config = ServerConfig::builder()
        .data_dir("/data/aletheia")
        .auth_persist_path("/elsewhere/keys.json")
        .build();
    assert_eq!(
        config.resolved_auth_persist_path(),
        Some(std::path::PathBuf::from("/elsewhere/keys.json"))
    );
}

#[test]
fn test_config_debug_does_not_leak_bootstrap_key() {
    let config = ServerConfig::builder()
        .bootstrap_admin_key(SecretString::new("super-secret-bootstrap"))
        .build();
    let debug = format!("{config:?}");
    assert!(!debug.contains("super-secret-bootstrap"));
}

// ------------------------------------------------------------------
// Per-query resource limits (Issue #3368)
// ------------------------------------------------------------------

#[test]
fn query_limits_default_is_enabled_and_generous() {
    let limits = QueryLimitsConfig::default();
    assert!(limits.enabled);
    assert_eq!(limits.default_timeout_ms, DEFAULT_QUERY_TIMEOUT_MS);
    assert_eq!(limits.max_timeout_ms, DEFAULT_MAX_QUERY_TIMEOUT_MS);
    assert_eq!(limits.default_max_result_rows, DEFAULT_MAX_RESULT_ROWS);
    assert_eq!(limits.row_overflow, RowOverflowPolicy::Truncate);
    // The in-flight worker cap is bounded by default (Issue #3368 DoS guard).
    assert_eq!(limits.max_in_flight_queries, DEFAULT_MAX_IN_FLIGHT_QUERIES);

    // ServerConfig wires the default through.
    let config = ServerConfig::default();
    assert_eq!(config.query_limits(), &QueryLimitsConfig::default());
}

#[test]
fn disabled_limits_are_unbounded_in_flight() {
    // `disabled()` enforces nothing: the worker cap is unbounded (`0`). The
    // inline/unlimited path is used anyway when all timeouts are unlimited.
    assert_eq!(QueryLimitsConfig::disabled().max_in_flight_queries, 0);
}

#[test]
fn query_limits_builder_setter_overrides_default() {
    let limits = QueryLimitsConfig::disabled();
    let config = ServerConfig::builder().query_limits(limits.clone()).build();
    assert_eq!(config.query_limits(), &limits);
    assert!(!config.query_limits().enabled);
}

#[test]
fn disabled_limits_ignore_overrides_and_never_error() {
    let limits = QueryLimitsConfig::disabled();
    // Even a wildly-over-ceiling override yields unlimited, no error.
    let over = QueryLimitsOverride {
        timeout_ms: Some(u64::MAX),
        max_result_rows: Some(usize::MAX),
        max_response_bytes: Some(usize::MAX),
    };
    let eff = limits
        .effective(Some(&over))
        .expect("disabled never errors");
    assert_eq!(eff, EffectiveQueryLimits::unlimited());
}

#[test]
fn effective_uses_defaults_when_no_override() {
    let limits = QueryLimitsConfig::default();
    let eff = limits.effective(None).expect("defaults are valid");
    assert_eq!(eff.timeout_ms, DEFAULT_QUERY_TIMEOUT_MS);
    assert_eq!(eff.max_result_rows, DEFAULT_MAX_RESULT_ROWS);
    assert_eq!(eff.max_response_bytes, DEFAULT_MAX_RESPONSE_BYTES);
}

#[test]
fn effective_empty_override_is_treated_as_absent() {
    let limits = QueryLimitsConfig::default();
    let empty = QueryLimitsOverride::default();
    assert!(empty.is_empty());
    let eff = limits.effective(Some(&empty)).expect("empty override ok");
    assert_eq!(eff.timeout_ms, DEFAULT_QUERY_TIMEOUT_MS);
}

#[test]
fn override_within_ceiling_is_honored() {
    let limits = QueryLimitsConfig::default();
    let over = QueryLimitsOverride {
        timeout_ms: Some(5_000),
        max_result_rows: Some(50),
        max_response_bytes: Some(1024),
    };
    let eff = limits.effective(Some(&over)).expect("within ceiling");
    assert_eq!(eff.timeout_ms, 5_000);
    assert_eq!(eff.max_result_rows, 50);
    assert_eq!(eff.max_response_bytes, 1024);
}

#[test]
fn override_below_default_is_honored_tighter() {
    // Default rows is 10_000; a caller may self-limit to 5.
    let limits = QueryLimitsConfig::default();
    let over = QueryLimitsOverride {
        max_result_rows: Some(5),
        ..Default::default()
    };
    let eff = limits.effective(Some(&over)).expect("tighter self-limit");
    assert_eq!(eff.max_result_rows, 5);
    // Untouched dimensions keep their defaults.
    assert_eq!(eff.timeout_ms, DEFAULT_QUERY_TIMEOUT_MS);
}

#[test]
fn override_above_ceiling_is_rejected_per_dimension() {
    let limits = QueryLimitsConfig::default();

    let too_slow = QueryLimitsOverride {
        timeout_ms: Some(DEFAULT_MAX_QUERY_TIMEOUT_MS + 1),
        ..Default::default()
    };
    let err = limits.effective(Some(&too_slow)).unwrap_err();
    assert_eq!(err.dimension, LimitDimension::WallClockTimeout);
    assert_eq!(err.requested, DEFAULT_MAX_QUERY_TIMEOUT_MS + 1);
    assert_eq!(err.ceiling, DEFAULT_MAX_QUERY_TIMEOUT_MS);

    let too_many_rows = QueryLimitsOverride {
        max_result_rows: Some(DEFAULT_MAX_RESULT_ROWS_CEILING + 1),
        ..Default::default()
    };
    let err = limits.effective(Some(&too_many_rows)).unwrap_err();
    assert_eq!(err.dimension, LimitDimension::ResultRows);

    let too_big = QueryLimitsOverride {
        max_response_bytes: Some(DEFAULT_MAX_RESPONSE_BYTES_CEILING + 1),
        ..Default::default()
    };
    let err = limits.effective(Some(&too_big)).unwrap_err();
    assert_eq!(err.dimension, LimitDimension::ResultBytes);
}

#[test]
fn override_requesting_unlimited_under_finite_ceiling_is_rejected() {
    let limits = QueryLimitsConfig::default();
    let unlimited = QueryLimitsOverride {
        timeout_ms: Some(0), // 0 = unlimited, but a finite ceiling exists
        ..Default::default()
    };
    let err = limits.effective(Some(&unlimited)).unwrap_err();
    assert_eq!(err.dimension, LimitDimension::WallClockTimeout);
    assert_eq!(err.requested, 0);
}

#[test]
fn absent_override_clamps_unlimited_default_to_ceiling() {
    // Default unlimited (0) but a finite ceiling → clamped down silently.
    let limits = QueryLimitsConfig {
        default_timeout_ms: 0,
        max_timeout_ms: 1_000,
        ..QueryLimitsConfig::default()
    };
    let eff = limits.effective(None).expect("clamped, not rejected");
    assert_eq!(eff.timeout_ms, 1_000);
}

#[test]
fn absent_override_clamps_default_above_ceiling() {
    let limits = QueryLimitsConfig {
        default_timeout_ms: 90_000,
        max_timeout_ms: 60_000,
        ..QueryLimitsConfig::default()
    };
    let eff = limits.effective(None).expect("clamped");
    assert_eq!(eff.timeout_ms, 60_000);
}

#[test]
fn no_ceiling_allows_any_override_including_unlimited() {
    let limits = QueryLimitsConfig {
        max_timeout_ms: 0, // no ceiling
        ..QueryLimitsConfig::default()
    };
    let over = QueryLimitsOverride {
        timeout_ms: Some(0), // unlimited, allowed when ceiling is 0
        ..Default::default()
    };
    let eff = limits.effective(Some(&over)).expect("no ceiling");
    assert_eq!(eff.timeout_ms, 0);
}

#[test]
fn limit_dimension_tokens_are_stable() {
    assert_eq!(
        LimitDimension::WallClockTimeout.as_str(),
        "wall_clock_timeout"
    );
    assert_eq!(LimitDimension::ResultRows.as_str(), "result_rows");
    assert_eq!(LimitDimension::ResultBytes.as_str(), "result_bytes");
}

#[test]
fn query_limits_override_deserializes_partial() {
    // Only one field present; the rest default to None.
    let ov: QueryLimitsOverride =
        serde_json::from_value(serde_json::json!({ "timeout_ms": 1234 })).unwrap();
    assert_eq!(ov.timeout_ms, Some(1234));
    assert_eq!(ov.max_result_rows, None);
    assert_eq!(ov.max_response_bytes, None);
}

#[test]
fn test_rate_limit_validation() {
    let valid = RateLimitConfig::new(10, 20);
    assert!(valid.validate().is_ok());

    let invalid_rps = RateLimitConfig::new(0, 20);
    assert!(invalid_rps.validate().is_err());

    let invalid_burst = RateLimitConfig::new(10, 0);
    assert!(invalid_burst.validate().is_err());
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
            LimitDimension::ResultBytes,
        );
        if let Err(e) = &got {
            assert_eq!(e.dimension, LimitDimension::ResultBytes, "{case:?}");
        }
        assert_eq!(
            got.map_err(|e| (e.requested, e.ceiling)),
            case.expected,
            "{case:?}"
        );
    }
}
