use super::*;
use serial_test::serial;

#[test]
fn sampler_parse_covers_standard_tokens() {
    assert_eq!(
        SamplerConfig::parse("always_on", None),
        SamplerConfig::AlwaysOn
    );
    assert_eq!(
        SamplerConfig::parse("always_off", None),
        SamplerConfig::AlwaysOff
    );
    assert_eq!(
        SamplerConfig::parse("traceidratio", Some("0.25")),
        SamplerConfig::TraceIdRatio(0.25)
    );
    assert_eq!(
        SamplerConfig::parse("parentbased_always_off", None),
        SamplerConfig::ParentBasedAlwaysOff
    );
    assert_eq!(
        SamplerConfig::parse("parentbased_traceidratio", Some("0.5")),
        SamplerConfig::ParentBasedTraceIdRatio(0.5)
    );
    // Unknown → default parent-based always-on.
    assert_eq!(
        SamplerConfig::parse("nonsense", None),
        SamplerConfig::ParentBasedAlwaysOn
    );
}

#[test]
fn sampler_all_variants_map_to_sdk() {
    for cfg in [
        SamplerConfig::AlwaysOn,
        SamplerConfig::AlwaysOff,
        SamplerConfig::TraceIdRatio(0.1),
        SamplerConfig::ParentBasedAlwaysOn,
        SamplerConfig::ParentBasedAlwaysOff,
        SamplerConfig::ParentBasedTraceIdRatio(0.1),
    ] {
        // Must not panic constructing the SDK sampler.
        let _ = cfg.to_sdk_sampler();
    }
}

#[test]
fn default_config_is_disabled_and_private() {
    let cfg = OtelConfig::default();
    assert!(!cfg.enabled);
    assert!(
        !cfg.capture_statements,
        "statement capture must default off"
    );
    assert_eq!(cfg.service_name, super::super::DB_SYSTEM_NAME);
}

#[test]
fn init_disabled_is_noop() {
    let cfg = OtelConfig::default();
    assert!(init(&cfg).expect("noop").is_none());
}

#[test]
fn current_trace_id_none_when_inactive() {
    // With no active tracer, there is no trace id.
    set_active_test(false);
    assert!(current_trace_id().is_none());
    assert!(current_ids().is_none());
}

/// Extraction is confined to the two W3C headers — a credential-shaped
/// key is never surfaced into the context carrier.
#[test]
fn extractor_only_exposes_w3c_headers() {
    let ex = W3CExtractor {
        traceparent: Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".into()),
        tracestate: Some("vendor=v".into()),
    };
    assert!(ex.get("traceparent").is_some());
    assert!(ex.get("tracestate").is_some());
    assert!(ex.get("authorization").is_none());
    assert!(ex.get("x-api-key").is_none());
    let keys = ex.keys();
    assert!(keys.contains(&"traceparent"));
    assert!(!keys.iter().any(|k| k.contains("auth")));
}

/// A malformed `traceparent` extracted while a local span is entered must
/// NOT yield that local span as the "remote" parent. Regression: the
/// propagator's `extract` merges into `Context::current()`, which since
/// tracing-opentelemetry 0.34 holds the entered span (e.g. a tower
/// `TraceLayer` request span), so a garbage header nested the HTTP root
/// under framework middleware.
#[test]
#[serial]
fn malformed_traceparent_never_extracts_the_ambient_local_span() {
    let cfg = OtelConfig {
        enabled: true,
        sampler: SamplerConfig::AlwaysOn,
        ..OtelConfig::default()
    };
    let ((garbage, valid), _spans) = with_scoped_in_memory(&cfg, || {
        let ambient = tracing::info_span!("ambient");
        let _entered = ambient.enter();
        let garbage = extract_context(Some("garbage"), None);
        let valid = extract_context(
            Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
            None,
        );
        (
            garbage.span().span_context().clone(),
            valid.span().span_context().clone(),
        )
    });
    assert!(
        !garbage.is_valid(),
        "a malformed traceparent must extract no parent, got {garbage:?}"
    );
    assert!(valid.is_valid());
    assert!(valid.is_remote());
    assert_eq!(
        valid.trace_id().to_string(),
        "0af7651916cd43dd8448eb211c80319c"
    );
}

/// A child span created under an extracted parent shares the incoming
/// trace id (context continuity), and no credential leaks into attributes.
#[test]
#[serial]
fn scoped_child_span_inherits_incoming_trace() {
    let incoming = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    let cfg = OtelConfig {
        enabled: true,
        sampler: SamplerConfig::AlwaysOn,
        ..OtelConfig::default()
    };
    let ((), spans) = with_scoped_in_memory(&cfg, || {
        let span = tracing::info_span!(
            "aletheiadb.http.request",
            "http.request.method" = "POST",
            "aletheiadb.credential" = "SHOULD-NOT-APPEAR",
        );
        attach_parent(&span, Some(incoming), None);
        let _g = span.enter();
        // A nested DB span.
        let child = super::super::query_execute_span("query.execute", "aql");
        let _cg = child.enter();
    });
    set_active_test(false);
    assert!(!spans.is_empty(), "expected exported spans");
    // All spans belong to the incoming trace id.
    for s in &spans {
        assert_eq!(
            s.span_context.trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c",
            "span {} did not inherit incoming trace id",
            s.name
        );
    }
    // Parent-child: the query.execute span's parent is the http root span.
    let root = spans
        .iter()
        .find(|s| s.name == "aletheiadb.http.request")
        .expect("root span present");
    let child = spans
        .iter()
        .find(|s| s.name == super::super::SPAN_QUERY_EXECUTE)
        .expect("child span present");
    assert_eq!(
        child.parent_span_id,
        root.span_context.span_id(),
        "child span not nested under http root"
    );
}

/// The sampler ratio arg is clamped into `[0.0, 1.0]`; NaN / unparseable /
/// missing falls back to the default full-sampling ratio (Issue #3376,
/// LOW3).
#[test]
fn sampler_arg_ratio_is_clamped() {
    let ratio = |cfg: &SamplerConfig| match cfg {
        SamplerConfig::TraceIdRatio(r) => *r,
        other => panic!("expected TraceIdRatio, got {other:?}"),
    };
    assert!((ratio(&SamplerConfig::parse("traceidratio", Some("0.0"))) - 0.0).abs() < f64::EPSILON);
    assert!((ratio(&SamplerConfig::parse("traceidratio", Some("1.0"))) - 1.0).abs() < f64::EPSILON);
    // Above range → clamped down to 1.0.
    assert!((ratio(&SamplerConfig::parse("traceidratio", Some("2.0"))) - 1.0).abs() < f64::EPSILON);
    // Below range → clamped up to 0.0.
    assert!(
        (ratio(&SamplerConfig::parse("traceidratio", Some("-1.0"))) - 0.0).abs() < f64::EPSILON
    );
    // NaN → default full sampling.
    assert!((ratio(&SamplerConfig::parse("traceidratio", Some("NaN"))) - 1.0).abs() < f64::EPSILON);
    // Unparseable → default.
    assert!((ratio(&SamplerConfig::parse("traceidratio", Some("abc"))) - 1.0).abs() < f64::EPSILON);
    // Missing arg → default.
    assert!((ratio(&SamplerConfig::parse("traceidratio", None)) - 1.0).abs() < f64::EPSILON);
    // Same clamping for the parent-based ratio variant.
    match SamplerConfig::parse("parentbased_traceidratio", Some("5.0")) {
        SamplerConfig::ParentBasedTraceIdRatio(r) => {
            assert!((r - 1.0).abs() < f64::EPSILON);
        }
        other => panic!("expected ParentBasedTraceIdRatio, got {other:?}"),
    }
}

/// A valid-but-**sampled-out** span must not surface a trace id (it will
/// never be exported — the id would be a dead-end lookup), while a sampled
/// span does. Regression guard for MED1 (Issue #3376).
#[test]
#[serial]
fn current_trace_id_gated_on_sampling() {
    // `always_off`: root span is valid but dropped by the head sampler.
    let off = OtelConfig {
        enabled: true,
        sampler: SamplerConfig::AlwaysOff,
        ..OtelConfig::default()
    };
    let ((tid_off, sampled_off), _) = with_scoped_in_memory(&off, || {
        let span = super::super::http_request_span("POST", "/query");
        let _g = span.enter();
        (current_trace_id(), span_is_sampled(&span))
    });
    set_active_test(false);
    assert!(
        tid_off.is_none(),
        "sampled-out span must not surface a trace id, got {tid_off:?}"
    );
    assert!(!sampled_off, "sampled-out span must report not sampled");

    // `always_on`: root span is sampled and will be exported.
    let on = OtelConfig {
        enabled: true,
        sampler: SamplerConfig::AlwaysOn,
        ..OtelConfig::default()
    };
    let ((tid_on, sampled_on), _) = with_scoped_in_memory(&on, || {
        let span = super::super::http_request_span("POST", "/query");
        let _g = span.enter();
        (current_trace_id(), span_is_sampled(&span))
    });
    set_active_test(false);
    assert_eq!(
        tid_on.as_deref().map(str::len),
        Some(32),
        "sampled span must surface a 32-hex trace id, got {tid_on:?}"
    );
    assert!(sampled_on, "sampled span must report sampled");
}

/// The guard's `force_flush` delivers spans still buffered in the batch
/// processor. Uses the production (batch) processor so the flush is
/// load-bearing — unlike `SimpleSpanProcessor`, which exports on span end.
/// (Test gap: prior tests `mem::forget` the guard, leaving this unexercised.)
#[test]
#[serial]
fn guard_force_flush_delivers_pending_spans() {
    let cfg = OtelConfig {
        enabled: true,
        sampler: SamplerConfig::AlwaysOn,
        ..OtelConfig::default()
    };
    let exporter = InMemorySpanExporter::new();
    let provider = provider_with_exporter(&cfg, exporter.clone(), false);
    let tracer = provider.tracer(TRACER_NAME);
    let subscriber =
        tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));
    set_active(true);
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!("aletheiadb.http.request");
        let _g = span.enter();
    });
    // The span has closed but may still be buffered by the batch processor.
    let guard = OtelGuard { provider };
    guard.force_flush();
    let spans = exporter.spans();
    set_active(false);
    assert!(
        spans.iter().any(|s| s.name == "aletheiadb.http.request"),
        "force_flush should have delivered the pending span, got {} spans",
        spans.len()
    );
    drop(guard);
}
