use super::*;

#[test]
fn test_logical_plan_creation() {
    let plan = LogicalPlan::new(LogicalOp::Scan(ScanOp::NodeLookup(vec![])));

    assert!(!plan.is_temporal());
    assert!(!plan.has_vector_ops());
    assert!(!plan.has_traversal());
}

#[test]
fn test_logical_plan_with_temporal() {
    let plan = LogicalPlan::new(LogicalOp::Scan(ScanOp::NodeLookup(vec![])))
        .with_temporal_context(TemporalContext::as_of(1000.into(), 1000.into()));

    assert!(plan.is_temporal());
}

#[test]
fn test_has_vector_ops() {
    let vector_scan = LogicalOp::Scan(ScanOp::VectorSearch {
        embedding: Arc::from([1.0f32; 384].as_slice()),
        k: 10,
        label_filter: None,
        metric: Some(DistanceMetric::Cosine),
        property_key: None,
    });

    assert!(vector_scan.has_vector_ops());

    let vector_rank = LogicalOp::unary(
        UnaryOp::VectorRank {
            embedding: Arc::from([1.0f32; 384].as_slice()),
            top_k: Some(10),
            property_key: None,
            metric: Some(crate::core::vector::DistanceMetric::Cosine),
            threshold: None,
            score_alias: None,
        },
        LogicalOp::Scan(ScanOp::NodeLookup(vec![])),
    );

    assert!(vector_rank.has_vector_ops());
}

#[test]
fn test_has_traversal() {
    let traverse = LogicalOp::unary(
        UnaryOp::Traverse {
            direction: Direction::Outgoing,
            labels: vec![],
            depth: TraversalDepth::Exact(1),
        },
        LogicalOp::Scan(ScanOp::NodeLookup(vec![])),
    );

    assert!(traverse.has_traversal());
}

#[test]
fn test_temporal_context_backward_compat() {
    let as_of = TemporalContext::as_of(1000.into(), 2000.into());
    assert_eq!(as_of.valid_time_as_of, Some(1000.into()));
    assert_eq!(as_of.transaction_time_as_of, Some(2000.into()));
    assert_eq!(as_of.valid_time_between, None);
    assert_eq!(as_of.transaction_time_between, None);

    #[allow(deprecated)]
    let between = TemporalContext::between(TimeRange::from(0.into()));
    assert_eq!(between.valid_time_as_of, None);
    assert_eq!(between.transaction_time_as_of, None);
    assert!(between.valid_time_between.is_some());
}

// =========================================================================
// Phase 6: Enhanced TemporalContext Tests
// =========================================================================

#[test]
fn test_temporal_context_as_of_valid_time_only() {
    use crate::core::temporal::time;

    let ts = time::now();
    let ctx = TemporalContext::as_of_valid_time(ts);

    assert_eq!(ctx.valid_time_as_of, Some(ts));
    assert_eq!(ctx.transaction_time_as_of, None);
    assert_eq!(ctx.valid_time_between, None);
    assert_eq!(ctx.transaction_time_between, None);
    assert!(!ctx.include_history);
}

#[test]
fn test_temporal_context_as_of_transaction_time_only() {
    use crate::core::temporal::time;

    let ts = time::now();
    let ctx = TemporalContext::as_of_transaction_time(ts);

    assert_eq!(ctx.transaction_time_as_of, Some(ts));
    assert_eq!(ctx.valid_time_as_of, None);
    assert_eq!(ctx.valid_time_between, None);
    assert_eq!(ctx.transaction_time_between, None);
    assert!(!ctx.include_history);
}

#[test]
fn test_temporal_context_as_of_both_dimensions() {
    use crate::core::temporal::time;

    let vt = time::now();
    let tt = time::now();
    let ctx = TemporalContext::as_of(vt, tt);

    assert_eq!(ctx.valid_time_as_of, Some(vt));
    assert_eq!(ctx.transaction_time_as_of, Some(tt));
    assert_eq!(ctx.valid_time_between, None);
    assert_eq!(ctx.transaction_time_between, None);
}

#[test]
fn test_temporal_context_valid_time_between() {
    use crate::core::hlc::HybridTimestamp;

    let start = HybridTimestamp::new(1000, 0).unwrap();
    let end = HybridTimestamp::new(2000, 0).unwrap();
    let range = TimeRange::new(start, end).unwrap();

    let ctx = TemporalContext::valid_time_between(range);

    assert_eq!(ctx.valid_time_between, Some(range));
    assert_eq!(ctx.transaction_time_between, None);
    assert_eq!(ctx.valid_time_as_of, None);
    assert_eq!(ctx.transaction_time_as_of, None);
}

#[test]
fn test_temporal_context_transaction_time_between() {
    use crate::core::hlc::HybridTimestamp;

    let start = HybridTimestamp::new(1000, 0).unwrap();
    let end = HybridTimestamp::new(2000, 0).unwrap();
    let range = TimeRange::new(start, end).unwrap();

    let ctx = TemporalContext::transaction_time_between(range);

    assert_eq!(ctx.transaction_time_between, Some(range));
    assert_eq!(ctx.valid_time_between, None);
    assert_eq!(ctx.valid_time_as_of, None);
    assert_eq!(ctx.transaction_time_as_of, None);
}

#[test]
fn test_temporal_context_resolve_now_fills_missing() {
    use crate::core::hlc::HybridTimestamp;

    let ts = HybridTimestamp::new(1000, 0).unwrap();
    let ctx = TemporalContext::as_of_valid_time(ts);

    let resolved = ctx.resolve_now();

    // Valid time should be preserved
    assert_eq!(resolved.0, ts);

    // Transaction time should be approximately now
    assert!(resolved.1.wallclock() > ts.wallclock());
}

#[test]
fn test_temporal_context_resolve_now_preserves_both() {
    use crate::core::hlc::HybridTimestamp;

    let vt = HybridTimestamp::new(1000, 0).unwrap();
    let tt = HybridTimestamp::new(2000, 0).unwrap();
    let ctx = TemporalContext::as_of(vt, tt);

    let resolved = ctx.resolve_now();

    // Both should be preserved
    assert_eq!(resolved.0, vt);
    assert_eq!(resolved.1, tt);
}

#[test]
fn test_temporal_context_with_history() {
    use crate::core::temporal::time;

    let ts = time::now();
    let ctx = TemporalContext::as_of_valid_time(ts).with_history(true);

    assert!(ctx.include_history);
    assert_eq!(ctx.valid_time_as_of, Some(ts));
}

#[test]
fn test_temporal_context_default_is_empty() {
    let ctx = TemporalContext::default();

    assert_eq!(ctx.valid_time_as_of, None);
    assert_eq!(ctx.transaction_time_as_of, None);
    assert_eq!(ctx.valid_time_between, None);
    assert_eq!(ctx.transaction_time_between, None);
    assert!(!ctx.include_history);
}

/// A cursor scan is pinned at the times the query names, but never at a
/// transaction time later than `now` (Issue #4225).
#[test]
fn snapshot_point_lowers_a_transaction_time_ahead_of_now() {
    let (past, now_vt, now_tt, ahead) = (100.into(), 201.into(), 200.into(), 300.into());
    let now = (now_vt, now_tt);
    let point = |ctx: TemporalContext| ctx.snapshot_point(now);

    assert_eq!(point(TemporalContext::default()), Some(now));
    assert_eq!(
        point(TemporalContext::as_of(past, past)),
        Some((past, past))
    );
    assert_eq!(
        point(TemporalContext::as_of(ahead, ahead)),
        Some((ahead, now_tt))
    );
    assert_eq!(
        point(TemporalContext::as_of_valid_time(ahead)),
        Some((ahead, now_tt))
    );
    assert_eq!(
        point(TemporalContext::as_of_transaction_time(ahead)),
        Some((now_vt, now_tt))
    );
    let range = TimeRange::new(past, ahead).expect("range");
    assert_eq!(point(TemporalContext::valid_time_between(range)), None);
}
