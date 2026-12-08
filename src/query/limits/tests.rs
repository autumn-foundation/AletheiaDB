use super::*;
use crate::core::id::NodeId;
use crate::query::executor::{EntityResult, QueryRow};

fn node_row() -> QueryRow {
    let id = NodeId::new(1).expect("valid id");
    QueryRow::from_entity(EntityResult::NodeId(id))
}

// ---- estimate_row_bytes ----

#[test]
fn estimate_row_bytes_is_positive_for_a_node_row() {
    let row = node_row();
    assert!(estimate_row_bytes(&row) > 0);
}

#[test]
fn estimate_row_bytes_grows_with_columns() {
    let small = QueryRow::from_columns(vec![]);
    let big = QueryRow::from_columns(vec![(
        "name".to_string(),
        crate::core::property::PropertyValue::String("a fairly long string value".into()),
    )]);
    assert!(estimate_row_bytes(&big) > estimate_row_bytes(&small));
}

// ---- QueryResourceLimits ----

#[test]
fn unlimited_has_no_dimensions_set() {
    let l = QueryResourceLimits::unlimited();
    assert!(l.is_unlimited());
    assert!(l.deadline.is_none());
    assert!(l.max_rows.is_none());
    assert!(l.max_memory_bytes.is_none());
}

#[test]
fn any_dimension_set_is_not_unlimited() {
    let l = QueryResourceLimits {
        max_rows: Some(10),
        ..QueryResourceLimits::unlimited()
    };
    assert!(!l.is_unlimited());
}

// ---- EngineQueryLimitsConfig::effective ----

#[test]
fn disabled_is_always_unlimited_and_ignores_overrides() {
    let cfg = EngineQueryLimitsConfig::disabled();
    let eff = cfg.effective(None).expect("disabled never errors");
    assert!(eff.is_unlimited());

    let over = QueryLimitsOverride {
        timeout_ms: Some(1),
        max_result_rows: Some(1),
        max_memory_bytes: Some(1),
    };
    let eff = cfg
        .effective(Some(&over))
        .expect("disabled ignores overrides");
    assert!(eff.is_unlimited());
}

#[test]
fn default_applies_server_defaults_with_no_override() {
    let cfg = EngineQueryLimitsConfig::default();
    let eff = cfg.effective(None).expect("default config never errors");
    assert!(eff.deadline.is_some());
    assert_eq!(eff.max_rows, Some(cfg.default_max_result_rows));
    // Memory dimension is default-off.
    assert_eq!(eff.max_memory_bytes, None);
}

#[test]
fn override_within_ceiling_is_honored_even_when_tighter() {
    let cfg = EngineQueryLimitsConfig::default();
    let over = QueryLimitsOverride {
        timeout_ms: Some(500),
        max_result_rows: Some(5),
        max_memory_bytes: None,
    };
    let eff = cfg.effective(Some(&over)).expect("within ceiling");
    assert_eq!(eff.max_rows, Some(5));
    let remaining = eff
        .deadline
        .expect("timeout set")
        .saturating_duration_since(Instant::now());
    assert!(remaining <= Duration::from_millis(500));
}

#[test]
fn override_above_ceiling_is_rejected_with_dimension_and_values() {
    let cfg = EngineQueryLimitsConfig::default();
    let over = QueryLimitsOverride {
        timeout_ms: Some(cfg.max_timeout_ms + 1),
        max_result_rows: None,
        max_memory_bytes: None,
    };
    let err = cfg.effective(Some(&over)).unwrap_err();
    assert_eq!(err.dimension, LimitDimension::WallClockTimeout);
    assert_eq!(err.requested, cfg.max_timeout_ms + 1);
    assert_eq!(err.ceiling, cfg.max_timeout_ms);
}

#[test]
fn override_zero_under_finite_ceiling_is_rejected() {
    let cfg = EngineQueryLimitsConfig::default();
    let over = QueryLimitsOverride {
        timeout_ms: Some(0),
        max_result_rows: None,
        max_memory_bytes: None,
    };
    let err = cfg.effective(Some(&over)).unwrap_err();
    assert_eq!(err.dimension, LimitDimension::WallClockTimeout);
    assert_eq!(err.requested, 0);
}

#[test]
fn override_zero_under_no_ceiling_means_unlimited() {
    let cfg = EngineQueryLimitsConfig {
        max_timeout_ms: 0,
        ..EngineQueryLimitsConfig::default()
    };
    let over = QueryLimitsOverride {
        timeout_ms: Some(0),
        max_result_rows: None,
        max_memory_bytes: None,
    };
    let eff = cfg.effective(Some(&over)).expect("no ceiling, 0 accepted");
    assert!(eff.deadline.is_none());
}

#[test]
fn default_above_ceiling_is_clamped_to_ceiling() {
    let cfg = EngineQueryLimitsConfig {
        default_max_result_rows: 1_000_000,
        max_result_rows: 10,
        ..EngineQueryLimitsConfig::default()
    };
    let eff = cfg.effective(None).expect("no override");
    assert_eq!(eff.max_rows, Some(10));
}

// ---- LimitCounters ----

#[test]
fn counters_record_per_dimension() {
    let c = LimitCounters::default();
    c.record_termination(LimitDimension::WallClockTimeout);
    c.record_termination(LimitDimension::ResultRows);
    c.record_termination(LimitDimension::ResultRows);
    c.record_termination(LimitDimension::MemoryBytes);
    c.record_override_rejected();

    let s = c.snapshot();
    assert_eq!(s.wall_clock_timeout, 1);
    assert_eq!(s.result_rows, 2);
    assert_eq!(s.memory_bytes, 1);
    assert_eq!(s.override_rejected, 1);
}

#[test]
fn dimension_tokens_match_mcp_surface_tokens() {
    assert_eq!(
        LimitDimension::WallClockTimeout.as_str(),
        "wall_clock_timeout"
    );
    assert_eq!(LimitDimension::ResultRows.as_str(), "result_rows");
    assert_eq!(LimitDimension::MemoryBytes.as_str(), "memory_bytes");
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
            LimitDimension::MemoryBytes,
        );
        if let Err(e) = &got {
            assert_eq!(e.dimension, LimitDimension::MemoryBytes, "{case:?}");
        }
        assert_eq!(
            got.map_err(|e| (e.requested, e.ceiling)),
            case.expected,
            "{case:?}"
        );
    }
}
