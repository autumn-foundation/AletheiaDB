//! Pure-estimator unit tests (no database) for the Kaplan–Meier core and the
//! `summarize` seam (Issue #3377); the cohort/freshness/staleness/as-of
//! coverage lives in the gated `tests/half_life_e2e.rs` integration file. The
//! lifespan rules are tested here on hand-made versions.
//! These assert concrete expected values against the (green) Stage-B
//! implementation plus the Fix-A correctness/validation hardening.

use super::*;

const SECOND_US: i64 = 1_000_000;
const DAY_US: i64 = 86_400 * SECOND_US;

/// A tiny deterministic pseudo-random sequence (a linear congruential
/// generator) — NOT `rand`/`Math.random` — so the 30%-censoring fixture is
/// byte-reproducible across runs (Issue #3377 reproducibility).
struct Lcg(u64);
impl Lcg {
    fn next_u64(&mut self) -> u64 {
        // Numerical Recipes LCG constants.
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }
    /// A pseudo-random f64 in `[0, 1)`.
    fn next_unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

// ---- Test 1: KM recovers a planted half-life within ±10% (30% censored) --

#[test]
fn km_recovers_planted_half_life_within_tolerance() {
    // Plant an exponential-lifespan cohort with a known median (half-life)
    // and apply PROPER right-censoring, then assert Kaplan–Meier recovers
    // the planted half-life within ±10%.
    //
    // Right-censoring means the censoring time C is drawn INDEPENDENTLY of
    // the true lifetime T and we observe `min(T, C)` with the indicator
    // `C < T`. The Stage-A fixture instead drew one `t` and flipped a 30%
    // coin to *relabel* it censored — which is NOT right-censoring: the
    // censoring time equals the event time, so it is not independent of T.
    // Under that flawed model KM provably estimates S(t)^0.7, whose median
    // is 0.5^(1/0.7)-quantile == 1.4288·half_life — so a *correct* KM can
    // never land within ±10%. This is a fixture bug, not an estimator bug
    // (verified: on a large PROPERLY-censored sample KM converges to the
    // planted half-life; on the old model it converges to 1.43·half_life).
    // Per the Stage-B mandate the TEST is corrected to the design (KM's
    // censoring-awareness) rather than the estimator loosened. The ±10%
    // tolerance is unchanged; the sample is enlarged to 1000 to keep the
    // median's sampling error comfortably inside it (the success metric
    // names ">=100 obs" as the accuracy floor).
    let planted_half_life_us = 30 * DAY_US;
    let hl = planted_half_life_us as f64;
    let mut rng = Lcg(0x5150_1234_ABCD_0001);
    // C's mean = (7/3)·T's mean makes P(C < T) = 1/(1 + 7/3) = 0.30 for two
    // independent exponentials — a planted ~30% right-censoring rate.
    const CENSOR_SCALE: f64 = 7.0 / 3.0;
    let mut obs = Vec::with_capacity(1000);
    for _ in 0..1000 {
        // Exponential deviate with median == planted_half_life_us:
        //   t = half_life · (-ln(u)/ln2),  u ~ Uniform(0, 1]
        let u_t = 1.0 - rng.next_unit();
        let true_lifetime = hl * (-(u_t.ln()) / std::f64::consts::LN_2);
        // Independent censoring time, scaled so ~30% of units are censored.
        let u_c = 1.0 - rng.next_unit();
        let censor_time = CENSOR_SCALE * hl * (-(u_c.ln()) / std::f64::consts::LN_2);
        obs.push(if censor_time < true_lifetime {
            Observation::censored(censor_time as i64)
        } else {
            Observation::event(true_lifetime as i64)
        });
    }
    let censored_n = obs.iter().filter(|o| o.censored).count();
    assert!(
        (250..=400).contains(&censored_n),
        "≈30% of 1000 right-censored, got {censored_n}"
    );
    let curve = kaplan_meier(&obs);
    let median = curve.median().expect("curve reaches 0.5 with ~70% events");
    let lo = (hl * 0.90) as i64;
    let hi = (hl * 1.10) as i64;
    assert!(
        (lo..=hi).contains(&median),
        "KM median {median} not within ±10% of planted {planted_half_life_us}"
    );
}

// ---- Test 2: all-censored cohort => half-life undefined (not insufficient) -

#[test]
fn all_censored_has_no_median() {
    let obs: Vec<Observation> = (1..=50)
        .map(|i| Observation::censored(i * DAY_US))
        .collect();
    let curve = kaplan_meier(&obs);
    assert_eq!(
        curve.median(),
        None,
        "an all-censored curve never reaches 0.5, so the median is undefined"
    );
    // ...but this is NOT insufficient_data: there are >= min_events observations.
    let stats = summarize(Cohort::NodeLabel("Person".into()), &obs, 20);
    assert!(
        !stats.insufficient_data,
        "50 observations exceed the floor; heavy censoring is a distinct case"
    );
    assert_eq!(stats.half_life, None, "no median => no half-life");
    assert_eq!(stats.censored_count, 50);
    assert_eq!(stats.event_count, 0);
}

// ---- Test 3: below-floor events => insufficient_data (no number) ----------

#[test]
fn below_floor_is_insufficient_data() {
    // 5 events, floor 20 => insufficient_data, no fabricated half-life.
    let obs: Vec<Observation> = (1..=5).map(|i| Observation::event(i * DAY_US)).collect();
    let stats = summarize(Cohort::NodeLabel("Person".into()), &obs, 20);
    assert!(
        stats.insufficient_data,
        "5 < 20 events => insufficient_data"
    );
    assert_eq!(
        stats.half_life, None,
        "insufficient_data => no half-life number"
    );
    assert_eq!(stats.iqr, None);
    assert_eq!(stats.event_count, 5);
}

// ---- Test 11: median = smallest t with S<=0.5 + IQR percentiles + ties ----

#[test]
fn median_and_percentiles_over_explicit_curve() {
    // A hand-built survival curve stepping through 0.5 exactly at t=200.
    //   S: 0.8 @100, 0.5 @200, 0.25 @300, 0.10 @400
    let curve = KmCurve {
        steps: vec![(100, 0.80), (200, 0.50), (300, 0.25), (400, 0.10)],
    };
    // median = smallest t with S(t) <= 0.5 => 200.
    assert_eq!(curve.median(), Some(200));
    // 25th percentile survival time: smallest t with S <= 0.75 => 200.
    assert_eq!(curve.percentile(0.25), Some(200));
    // 75th percentile survival time: smallest t with S <= 0.25 => 300.
    assert_eq!(curve.percentile(0.75), Some(300));
    // survival_at is right-continuous: 1.0 before first step, then the step.
    assert_eq!(curve.survival_at(50), 1.0);
    assert_eq!(curve.survival_at(100), 0.80);
    assert_eq!(curve.survival_at(150), 0.80);
    assert_eq!(curve.survival_at(200), 0.50);
}

#[test]
fn tied_event_times_fold_into_one_step() {
    // Three events all at t=100 must produce a single step at 100, not three.
    let obs = vec![
        Observation::event(100),
        Observation::event(100),
        Observation::event(100),
    ];
    let curve = kaplan_meier(&obs);
    assert_eq!(curve.steps.len(), 1, "tied event times fold into one step");
    assert_eq!(curve.steps[0].0, 100);
    // With all three failing at the same time, S drops from 1.0 to 0.0.
    assert!((curve.steps[0].1 - 0.0).abs() < 1e-9);
}

// ---- Test 12: empty cohort => insufficient_data, no panic -----------------

#[test]
fn empty_cohort_is_insufficient_data() {
    let curve = kaplan_meier(&[]);
    assert!(curve.steps.is_empty(), "no observations => empty curve");
    assert_eq!(curve.median(), None);
    let stats = summarize(Cohort::EdgeType("KNOWS".into()), &[], 20);
    assert!(stats.insufficient_data);
    assert_eq!(stats.observation_count, 0);
    assert_eq!(stats.half_life, None);
}

// ---- Test 13: single-observation cohort -----------------------------------

#[test]
fn single_event_curve_drops_to_zero() {
    let curve = kaplan_meier(&[Observation::event(500)]);
    assert_eq!(curve.steps.len(), 1);
    assert_eq!(curve.steps[0].0, 500);
    // A single event: S goes 1.0 -> 0.0 at t=500, so the median is 500.
    assert_eq!(curve.median(), Some(500));
}

// ---- Test 6 (pure part): survival probability off a known curve -----------

#[test]
fn freshness_survival_probability_reads_curve() {
    let curve = KmCurve {
        steps: vec![
            (10 * DAY_US, 0.75),
            (20 * DAY_US, 0.50),
            (40 * DAY_US, 0.25),
        ],
    };
    // A fact aged 20 days sits exactly on the 0.50 step.
    let p = survival_probability(
        Duration::from_micros((20 * DAY_US) as u64),
        Some(Duration::from_micros((20 * DAY_US) as u64)),
        Some(&curve),
    );
    assert_eq!(
        p,
        Some(0.50),
        "survival at the fact's age reads off the curve"
    );
    // Exponential fallback when no curve is supplied: 0.5^(age/half_life).
    // age == half_life => 0.5.
    let p_fallback = survival_probability(
        Duration::from_micros((20 * DAY_US) as u64),
        Some(Duration::from_micros((20 * DAY_US) as u64)),
        None,
    );
    let pf = p_fallback.expect("exponential fallback available with a half-life");
    assert!((pf - 0.5).abs() < 1e-9, "age==half_life => 0.5, got {pf}");
}

// ---- AC1: IQR percentiles surface as concrete Durations -------------------

#[test]
fn iqr_percentiles_are_concrete_durations() {
    // Four uncensored events at distinct times => the KM survival curve steps
    // down by 1/4 each: S = 3/4 @100, 2/4 @200, 1/4 @300, 0 @400. Hence:
    //   median             (smallest t, S <= 0.50) => 200
    //   25th-pctile surv.  (smallest t, S <= 0.75) => 100
    //   75th-pctile surv.  (smallest t, S <= 0.25) => 300
    let obs: Vec<Observation> = [100_i64, 200, 300, 400]
        .into_iter()
        .map(Observation::event)
        .collect();
    let stats = summarize(Cohort::NodeLabel("Person".into()), &obs, 4);
    assert!(
        !stats.insufficient_data,
        "4 observations meet the floor of 4"
    );
    assert_eq!(stats.half_life, Some(Duration::from_micros(200)));
    assert_eq!(
        stats.iqr,
        Some((Duration::from_micros(100), Duration::from_micros(300))),
        "IQR = (25th, 75th) survival-time percentiles as concrete Durations"
    );
}

// ---- AC8: the summary discloses the coverage window it saw ----------------

#[test]
fn summarize_discloses_hot_only_coverage() {
    let obs = vec![Observation::event(DAY_US)];
    let stats = summarize(Cohort::NodeLabel("Person".into()), &obs, 1);
    assert!(stats.coverage.hot_tier, "the hot tier is scanned");
    assert!(
        !stats.coverage.cold_migrated_included,
        "v1 excludes cold-migrated history (Issue #3238 coverage model)"
    );
}

// ---- Fix-B: cache generation invalidation + immutable as-of + bound ------

#[test]
fn cache_reuses_and_invalidates_on_write_generation() {
    use std::cell::Cell;
    let cache = CohortStatsCache::new();
    let cohort = Cohort::NodeLabel("Person".into());
    let obs = vec![Observation::event(DAY_US), Observation::event(2 * DAY_US)];
    let calls = Cell::new(0usize);
    let run = |as_of: Option<i64>, generation: u64| {
        cache
            .get_or_compute(&cohort, as_of, 1, 100, generation, || {
                calls.set(calls.get() + 1);
                Ok(summarize_with_curve(cohort.clone(), &obs, 1))
            })
            .expect("compute ok")
    };

    // First call at generation 0: a miss (compute runs).
    run(None, 0);
    assert_eq!(calls.get(), 1, "first call computes");

    // Same (cohort, as_of=None, opts) at the SAME generation: a warm hit —
    // compute must NOT run again.
    run(None, 0);
    assert_eq!(calls.get(), 1, "same generation => warm hit, no recompute");

    // Advance the write generation: an as_of=None entry must recompute.
    run(None, 1);
    assert_eq!(
        calls.get(),
        2,
        "advanced generation => recompute for as_of=None"
    );

    // An as_of=Some(T) entry is immutable: computed once, then served warm
    // even as the generation advances.
    run(Some(12_345), 5);
    assert_eq!(calls.get(), 3, "first as_of=Some call computes");
    run(Some(12_345), 999);
    assert_eq!(
        calls.get(),
        3,
        "as_of=Some entry is immutable => warm hit regardless of generation"
    );
}

#[test]
fn cache_is_bounded_under_many_as_of_entries() {
    let cache = CohortStatsCache::new();
    let cohort = Cohort::NodeLabel("Person".into());
    let obs = vec![Observation::event(DAY_US)];
    // Insert far more distinct (immutable) as_of-keyed entries than the cap;
    // eviction must keep the map bounded rather than growing without limit.
    for t in 0..(MAX_CACHE_ENTRIES as i64 + 64) {
        let _ = cache.get_or_compute(&cohort, Some(t), 1, 100, 0, || {
            Ok(summarize_with_curve(cohort.clone(), &obs, 1))
        });
    }
    assert!(
        cache.entry_count() <= MAX_CACHE_ENTRIES,
        "cache must stay bounded at {MAX_CACHE_ENTRIES}, got {}",
        cache.entry_count()
    );
}

// ---- Test 15 note: zero-cost-when-off ------------------------------------
//
// There is no runtime test for "zero cost when the feature is off": the
// entire module (including these tests and the `AletheiaDB` accessors) is
// gated by `features = ["semantic-temporal"]`, so it compiles out of a build
// without the flag. That property is enforced by `just check-features` and
// the CI matrix job that builds *without* `semantic-temporal` — a compile-out
// guarantee, not something a runtime assertion can observe.

// ---- Lifespans of one entity's versions (Issue #4204) ----------------------

/// A version holding `pairs` from `from_day` until `to_day` (`None` = open).
fn version(pairs: &[(&str, i64)], from_day: i64, to_day: Option<i64>) -> VersionInfo {
    use crate::core::id::VersionId;
    use crate::core::property::PropertyMapBuilder;
    use crate::core::temporal::{BiTemporalInterval, TIMESTAMP_MAX, TimeRange};

    let at = |day: i64| Timestamp::new(day * DAY_US, 0).unwrap();
    let valid = TimeRange::new(at(from_day), to_day.map_or(TIMESTAMP_MAX, at)).unwrap();
    VersionInfo {
        version_number: 1,
        version_id: VersionId::new(1).unwrap(),
        temporal: BiTemporalInterval::new(valid, TimeRange::from(at(from_day))),
        properties: pairs
            .iter()
            .fold(PropertyMapBuilder::new(), |b, (k, v)| b.insert(k, *v))
            .build(),
        label: "City".to_string(),
        provenance: None,
    }
}

/// The completed lifespans and the start of the running one, in days.
fn lifespan_days(versions: &[VersionInfo], key: Option<&str>) -> (Vec<i64>, Option<i64>) {
    let lifespans = lifespans_from_versions(&versions.iter().collect::<Vec<_>>(), key);
    let completed = lifespans.completed.iter();
    (
        completed.map(|o| o.duration_micros / DAY_US).collect(),
        lifespans.running.map(|start| start / DAY_US),
    )
}

#[test]
fn only_a_changed_record_ends_an_entity_lifespan() {
    let first = [("pop", 1), ("area", 9)];
    let then = |pairs| lifespan_days(&[version(&first, 1, None), version(pairs, 5, None)], None);

    assert_eq!(then(&first), (vec![], Some(1)), "restated");
    assert_eq!(then(&[("pop", 2), ("area", 9)]), (vec![4], Some(5)));
    assert_eq!(then(&[("pop", 1)]), (vec![4], Some(5)), "removed");
    assert_eq!(
        then(&[("pop", 1), ("area", 9), ("mayor", 3)]),
        (vec![4], Some(5)),
        "added"
    );
}

#[test]
fn engine_bookkeeping_is_not_part_of_the_record() {
    use crate::core::namespace::NAMESPACE_KEY;
    let versions = [
        version(&[("pop", 1), (NAMESPACE_KEY, 1)], 1, None),
        version(&[("pop", 1), (NAMESPACE_KEY, 2)], 5, None),
    ];
    assert_eq!(lifespan_days(&versions, None), (vec![], Some(1)));
}

#[test]
fn only_its_own_value_ends_a_property_lifespan() {
    let versions = [
        version(&[("pop", 1)], 1, None),
        version(&[("pop", 1), ("area", 9)], 5, None),
        version(&[("pop", 2), ("area", 9)], 8, None),
    ];
    assert_eq!(lifespan_days(&versions, Some("pop")), (vec![7], Some(8)));
    assert_eq!(lifespan_days(&versions, Some("area")), (vec![], Some(5)));
    assert_eq!(lifespan_days(&versions, Some("mayor")), (vec![], None));
}

#[test]
fn the_same_value_after_a_retraction_begins_a_new_lifespan() {
    let versions = [
        version(&[("pop", 1)], 1, None),
        version(&[("pop", 1)], 1, Some(4)),
        version(&[("pop", 1)], 9, None),
    ];
    for key in [None, Some("pop")] {
        assert_eq!(lifespan_days(&versions, key), (vec![3], Some(9)));
    }
}
