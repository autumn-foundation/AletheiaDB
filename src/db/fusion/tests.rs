use super::*;

const MICROS_PER_SEC: i64 = 1_000_000;

fn policy() -> FusionPolicy {
    FusionPolicy::builder()
        .build()
        .expect("default policy is valid")
}

// ---- AC7: invalid parameters rejected -------------------------------

#[test]
fn invalid_negative_weight_rejected() {
    let err = FusionPolicy::builder()
        .w_confidence(-0.1)
        .build()
        .unwrap_err();
    assert_eq!(
        err,
        FusionPolicyError::InvalidWeight {
            field: "w_confidence",
            value: -0.1
        }
    );
}

#[test]
fn invalid_weight_sum_overflow_rejected() {
    // Each weight is finite (f64::MAX) but their sum overflows to +inf,
    // which would make every fused score NaN (LOW-1).
    let err = FusionPolicy::builder()
        .w_similarity(f64::MAX)
        .w_confidence(f64::MAX)
        .w_recency(f64::MAX)
        .build()
        .unwrap_err();
    assert!(
        matches!(err, FusionPolicyError::NonFiniteWeightSum { sum } if !sum.is_finite()),
        "expected NonFiniteWeightSum, got {err:?}"
    );
}

#[test]
fn invalid_all_zero_weights_rejected() {
    let err = FusionPolicy::builder()
        .w_similarity(0.0)
        .w_confidence(0.0)
        .w_recency(0.0)
        .build()
        .unwrap_err();
    assert_eq!(err, FusionPolicyError::AllZeroWeights);
}

#[test]
fn invalid_nan_weight_rejected() {
    let err = FusionPolicy::builder()
        .w_similarity(f64::NAN)
        .build()
        .unwrap_err();
    assert!(matches!(
        err,
        FusionPolicyError::InvalidWeight {
            field: "w_similarity",
            ..
        }
    ));
}

#[test]
fn invalid_infinite_weight_rejected() {
    let err = FusionPolicy::builder()
        .w_recency(f64::INFINITY)
        .build()
        .unwrap_err();
    assert!(matches!(
        err,
        FusionPolicyError::InvalidWeight {
            field: "w_recency",
            ..
        }
    ));
}

#[test]
fn invalid_neutral_confidence_rejected() {
    assert!(matches!(
        FusionPolicy::builder()
            .neutral_confidence(1.5)
            .build()
            .unwrap_err(),
        FusionPolicyError::InvalidNeutralConfidence { .. }
    ));
    assert!(matches!(
        FusionPolicy::builder()
            .neutral_confidence(-0.01)
            .build()
            .unwrap_err(),
        FusionPolicyError::InvalidNeutralConfidence { .. }
    ));
}

#[test]
fn invalid_half_life_rejected() {
    assert!(matches!(
        FusionPolicy::builder()
            .recency_half_life_secs(0.0)
            .build()
            .unwrap_err(),
        FusionPolicyError::InvalidHalfLife { .. }
    ));
    assert!(matches!(
        FusionPolicy::builder()
            .recency_half_life_secs(-5.0)
            .build()
            .unwrap_err(),
        FusionPolicyError::InvalidHalfLife { .. }
    ));
}

#[test]
fn valid_policy_builds_with_defaults() {
    let p = policy();
    assert_eq!(p.w_similarity(), 1.0);
    assert_eq!(p.w_confidence(), 1.0);
    assert_eq!(p.w_recency(), 1.0);
    assert_eq!(p.neutral_confidence(), DEFAULT_NEUTRAL_CONFIDENCE);
    assert_eq!(p.recency_half_life_secs(), DEFAULT_RECENCY_HALF_LIFE_SECS);
}

// ---- AC3: breakdown is complete and non-opaque ----------------------

#[test]
fn breakdown_is_complete_and_non_opaque() {
    let p = policy();
    let b = p.fuse(0.8, Some(0.6), 0.4);
    // Every component is exposed, not just the fused number.
    assert_eq!(b.similarity, 0.8);
    assert_eq!(b.confidence, 0.6);
    assert!(!b.confidence_defaulted);
    assert_eq!(b.recency, 0.4);
    // Fused equals the documented normalized weighted mean.
    let expected = (0.8 + 0.6 + 0.4) / 3.0;
    assert!((b.fused - expected).abs() < 1e-12);
}

#[test]
fn fused_respects_weights() {
    // Confidence-only weighting => fused == confidence regardless of s/r.
    let p = FusionPolicy::builder()
        .w_similarity(0.0)
        .w_confidence(1.0)
        .w_recency(0.0)
        .build()
        .unwrap();
    let b = p.fuse(0.1, Some(0.9), 0.2);
    assert!((b.fused - 0.9).abs() < 1e-12);
}

// ---- AC5: missing provenance => neutral confidence, never dropped ----

#[test]
fn missing_provenance_uses_neutral_not_dropped() {
    let p = FusionPolicy::builder()
        .neutral_confidence(0.42)
        .build()
        .unwrap();
    let b = p.fuse(0.5, None, 0.5);
    assert_eq!(b.confidence, 0.42);
    assert!(b.confidence_defaulted);
}

#[test]
fn nan_confidence_defaults_like_missing() {
    let p = policy();
    let b = p.fuse(0.5, Some(f64::NAN), 0.5);
    assert!(b.confidence_defaulted);
    assert_eq!(b.confidence, p.neutral_confidence());
}

// ---- Monotonicity (AC1) ---------------------------------------------

#[test]
fn monotonic_in_confidence() {
    let p = policy();
    let lo = p.fuse(0.5, Some(0.2), 0.5).fused;
    let hi = p.fuse(0.5, Some(0.9), 0.5).fused;
    assert!(hi >= lo, "raising confidence lowered fused: {hi} < {lo}");
}

#[test]
fn monotonic_in_similarity() {
    let p = policy();
    let lo = p.fuse(0.1, Some(0.5), 0.5).fused;
    let hi = p.fuse(0.9, Some(0.5), 0.5).fused;
    assert!(hi >= lo);
}

#[test]
fn monotonic_in_recency() {
    let p = policy();
    let lo = p.fuse(0.5, Some(0.5), 0.1).fused;
    let hi = p.fuse(0.5, Some(0.5), 0.9).fused;
    assert!(hi >= lo);
}

// ---- Determinism + total-order safety --------------------------------

#[test]
fn fuse_is_deterministic() {
    let p = policy();
    assert_eq!(p.fuse(0.3, Some(0.7), 0.5), p.fuse(0.3, Some(0.7), 0.5));
}

#[test]
fn nan_similarity_clamped_to_zero() {
    let p = policy();
    let b = p.fuse(f64::NAN, Some(0.5), 0.5);
    assert_eq!(b.similarity, 0.0);
    assert!(b.fused.is_finite());
}

#[test]
fn components_clamped_into_unit_interval() {
    let p = policy();
    let b = p.fuse(2.0, Some(3.0), -1.0);
    assert_eq!(b.similarity, 1.0);
    assert_eq!(b.confidence, 1.0);
    assert_eq!(b.recency, 0.0);
    assert!((0.0..=1.0).contains(&b.fused));
}

// ---- Recency semantics (AC6 core + risk cases) -----------------------

#[test]
fn recency_uses_supplied_reference_now() {
    let p = FusionPolicy::builder()
        .recency_half_life_secs(10.0)
        .build()
        .unwrap();
    let valid_from = 0_i64;
    // At the exact instant of validity, recency == 1.
    assert!((p.recency(0, valid_from) - 1.0).abs() < 1e-12);
    // One half-life later, recency == 0.5 — deterministic in the supplied now.
    let r = p.recency(10 * MICROS_PER_SEC, valid_from);
    assert!((r - 0.5).abs() < 1e-9, "expected ~0.5, got {r}");
    // Repeated evaluation is identical (determinism / replayability, AC6).
    assert_eq!(r, p.recency(10 * MICROS_PER_SEC, valid_from));
}

#[test]
fn recency_decreases_with_age() {
    let p = policy();
    let now = 1_000_000_000 * MICROS_PER_SEC;
    let recent = p.recency(now, now - MICROS_PER_SEC);
    let old = p.recency(now, now - 100 * 24 * 3600 * MICROS_PER_SEC);
    assert!(recent > old);
    assert!(old > 0.0 && recent <= 1.0);
}

#[test]
fn future_dated_validity_clamps_recency_to_one() {
    let p = policy();
    let now = 1_000 * MICROS_PER_SEC;
    // valid_from in the future => age clamped to 0 => recency == 1.
    let r = p.recency(now, now + 10_000 * MICROS_PER_SEC);
    assert!((r - 1.0).abs() < 1e-12);
}

// ---- HIGH-1: over-fetch horizon scales with k -----------------------

#[test]
fn fused_horizon_scales_with_k() {
    // Small k: floored at FUSION_OVERFETCH_HORIZON.
    assert_eq!(fused_horizon(1), FUSION_OVERFETCH_HORIZON);
    assert_eq!(fused_horizon(0), FUSION_OVERFETCH_HORIZON);
    // Once 3k exceeds the floor, the horizon scales with k (this is what a
    // plain `k.max(FUSION_OVERFETCH_HORIZON)` fails to do — it would still
    // return 1000 for k=500, degenerating fusion into a post-hoc re-sort).
    assert!(fused_horizon(500) >= 1500);
    assert_eq!(fused_horizon(500), 1500);
    // Just past the floor crossover.
    assert_eq!(fused_horizon(334), 1002);
    // Capped at FUSION_MAX_HORIZON, overflow-safe for pathological k.
    assert_eq!(fused_horizon(usize::MAX), FUSION_MAX_HORIZON);
    assert_eq!(fused_horizon(FUSION_MAX_HORIZON), FUSION_MAX_HORIZON);
}

// ---- LOW-2: unloadable metadata gets NEUTRAL, not MAX, recency ------

#[test]
fn unloadable_metadata_gets_neutral_recency_not_max() {
    let p = policy();
    let now = 1_000_000 * MICROS_PER_SEC;
    // A candidate whose version metadata could not be loaded.
    let defaulted = CandidateMetadata {
        confidence: None,
        valid_from_micros: 0,
        recency_defaulted: true,
    };
    let (r, flag) = resolve_recency(&p, now, &defaulted);
    assert!(flag, "recency_defaulted must be propagated");
    assert_eq!(r, DEFAULT_NEUTRAL_RECENCY);
    assert!(
        r < 1.0,
        "unloadable metadata must NOT be awarded maximum recency (was the old bug)"
    );
}

#[test]
fn loadable_metadata_uses_computed_recency() {
    let p = FusionPolicy::builder()
        .recency_half_life_secs(10.0)
        .build()
        .unwrap();
    let now = 100 * MICROS_PER_SEC;
    // valid_from one half-life ago => recency ~0.5 (computed, not defaulted).
    let loadable = CandidateMetadata {
        confidence: Some(0.7),
        valid_from_micros: now - 10 * MICROS_PER_SEC,
        recency_defaulted: false,
    };
    let (r, flag) = resolve_recency(&p, now, &loadable);
    assert!(!flag);
    assert!((r - 0.5).abs() < 1e-9, "expected computed ~0.5, got {r}");
}
