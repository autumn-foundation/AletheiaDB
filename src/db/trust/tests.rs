use super::*;
use crate::api::transaction::{WriteOps, WriteRequestOptions};
use crate::core::property::PropertyMap;
use crate::experimental::reasoning::trust_propagation::TrustCombinator;

fn approx(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-9, "expected {b}, got {a}");
}

fn prov(confidence: f64) -> Provenance {
    Provenance::builder()
        .confidence(confidence)
        .build()
        .unwrap()
}

fn opts(confidence: Option<f64>) -> WriteRequestOptions {
    match confidence {
        Some(c) => WriteRequestOptions::new().with_provenance(prov(c)),
        None => WriteRequestOptions::new(),
    }
}

/// Create a node with the given label + optional confidence, derived from
/// `sources`, returning its version-pinned reference.
fn mk(db: &AletheiaDB, label: &str, confidence: Option<f64>, sources: &[LineageRef]) -> LineageRef {
    let (node_id, version) = db
        .create_node_with_options_and_lineage(label, PropertyMap::new(), opts(confidence), sources)
        .expect("create node with lineage");
    LineageRef::new(node_id, version)
}

// ---- C-4 / C-5: 3-level trees, hand-computed both combinators ----

#[test]
fn c4_three_level_weakest_link() {
    let db = AletheiaDB::new().unwrap();
    // default policy = weakest-link + Zero.
    let r1 = mk(&db, "Doc", Some(0.9), &[]);
    let r2 = mk(&db, "Doc", Some(0.8), &[]);
    let r3 = mk(&db, "Doc", Some(0.3), &[]);
    let m1 = mk(&db, "Merge", None, &[r1, r2]); // min(0.9,0.8)=0.8
    let m2 = mk(&db, "Merge", None, &[r3]); // pass-through 0.3
    let top = mk(&db, "Merge", None, &[m1, m2]); // min(0.8,0.3)=0.3

    let cc = db.computed_confidence(top).unwrap();
    approx(cc.computed, 0.3);
    assert!(cc.has_lineage);
    assert_eq!(cc.combinator, Some(TrustCombinator::WeakestLink));
    assert!(!cc.has_missing_inputs);
    assert!(!cc.has_retracted_inputs);
}

#[test]
fn c5_three_level_noisy_or() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
    let r1 = mk(&db, "Doc", Some(0.9), &[]);
    let r2 = mk(&db, "Doc", Some(0.8), &[]);
    let r3 = mk(&db, "Doc", Some(0.3), &[]);
    let m1 = mk(&db, "Merge", None, &[r1, r2]); // 1-(0.1)(0.2)=0.98
    let m2 = mk(&db, "Merge", None, &[r3]); // 0.3
    let top = mk(&db, "Merge", None, &[m1, m2]); // 1-(0.02)(0.7)=0.986

    let cc = db.computed_confidence(top).unwrap();
    approx(cc.computed, 0.986);
    assert_eq!(cc.combinator, Some(TrustCombinator::NoisyOr));
}

// ---- C-3: single upstream passes through ----

#[test]
fn c3_single_upstream_pass_through() {
    for policy in [
        TrustPolicy::weakest_link(MissingConfidencePolicy::Zero),
        TrustPolicy::noisy_or(MissingConfidencePolicy::Zero),
    ] {
        let db = AletheiaDB::new().unwrap();
        db.set_trust_policy(policy).unwrap();
        let r = mk(&db, "Doc", Some(0.42), &[]);
        let d = mk(&db, "Merge", None, &[r]);
        approx(db.computed_confidence(d).unwrap().computed, 0.42);
    }
}

// ---- C-6: 5-level chain, both combinators, hand-computed ----

#[test]
fn c6_five_level_chain() {
    // roots 0.9,0.8,0.7,0.6,0.5,0.4 nested one level at a time.
    for (policy, expected) in [
        (
            TrustPolicy::weakest_link(MissingConfidencePolicy::Zero),
            0.4,
        ),
        (
            TrustPolicy::noisy_or(MissingConfidencePolicy::Zero),
            0.99928,
        ),
    ] {
        let db = AletheiaDB::new().unwrap();
        db.set_trust_policy(policy).unwrap();
        let r0 = mk(&db, "Doc", Some(0.9), &[]);
        let a1 = mk(&db, "Doc", Some(0.8), &[]);
        let l1 = mk(&db, "L", None, &[r0, a1]);
        let a2 = mk(&db, "Doc", Some(0.7), &[]);
        let l2 = mk(&db, "L", None, &[l1, a2]);
        let a3 = mk(&db, "Doc", Some(0.6), &[]);
        let l3 = mk(&db, "L", None, &[l2, a3]);
        let a4 = mk(&db, "Doc", Some(0.5), &[]);
        let l4 = mk(&db, "L", None, &[l3, a4]);
        let a5 = mk(&db, "Doc", Some(0.4), &[]);
        let l5 = mk(&db, "L", None, &[l4, a5]);
        approx(db.computed_confidence(l5).unwrap().computed, expected);
    }
}

// ---- C-7: diamond DAG ----
//
// NOTE: memoization computes the shared ancestor's value once, but that is
// NOT de-duplication of its influence: noisy-OR treats the two parents `b`
// and `c` as independent evidence and counts the shared ancestor's 0.6 in
// EACH, so `d = noisy_or{b=0.6, c=0.6} = 1-(0.4)(0.4) = 0.84`, higher than
// the ancestor's own 0.6. This is the documented independence approximation
// (§2.3 / Out-of-Scope probabilistic caveat), not a bug. Under weakest-link
// the same diamond is `min = 0.6` (min is idempotent under repetition).
#[test]
fn c7_diamond_dag() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
    let r = mk(&db, "Doc", Some(0.6), &[]);
    let b = mk(&db, "Merge", None, &[r]);
    let c = mk(&db, "Merge", None, &[r]);
    let d = mk(&db, "Merge", None, &[b, c]); // 1-(0.4)(0.4)=0.84 (each parent counts r)
    approx(db.computed_confidence(d).unwrap().computed, 0.84);

    // Weakest-link over the same diamond -> 0.6.
    let db = AletheiaDB::new().unwrap();
    let r = mk(&db, "Doc", Some(0.6), &[]);
    let b = mk(&db, "Merge", None, &[r]);
    let c = mk(&db, "Merge", None, &[r]);
    let d = mk(&db, "Merge", None, &[b, c]);
    approx(db.computed_confidence(d).unwrap().computed, 0.6);
}

// ---- C-8: per-label override resolved per fact ----

#[test]
fn c8_per_label_override() {
    let db = AletheiaDB::new().unwrap();
    // default weakest-link; override "OrNode" to noisy-OR.
    db.set_trust_policy_for_label(
        "OrNode",
        TrustPolicy::noisy_or(MissingConfidencePolicy::Zero),
    )
    .unwrap();
    let r1 = mk(&db, "Doc", Some(0.6), &[]);
    let r2 = mk(&db, "Doc", Some(0.6), &[]);
    // Weakest-link label.
    let wl = mk(&db, "MinNode", None, &[r1, r2]);
    approx(db.computed_confidence(wl).unwrap().computed, 0.6);
    // Noisy-OR label over the SAME roots.
    let or = mk(&db, "OrNode", None, &[r1, r2]);
    approx(db.computed_confidence(or).unwrap().computed, 0.84);
}

// ---- C-9 / C-10: no-lineage & declared-vs-computed distinct ----

#[test]
fn c9_no_lineage_fact_computed_equals_declared() {
    let db = AletheiaDB::new().unwrap();
    let r = mk(&db, "Doc", Some(0.7), &[]);
    let cc = db.computed_confidence(r).unwrap();
    approx(cc.computed, 0.7);
    assert_eq!(cc.declared, Some(0.7));
    assert!(!cc.has_lineage);
    assert_eq!(cc.combinator, None);
}

#[test]
fn c10_declared_vs_computed_distinct() {
    let db = AletheiaDB::new().unwrap();
    let r = mk(&db, "Doc", Some(0.9), &[]);
    // The derived fact's writer *typed* 0.2, but it is derived from 0.9.
    let d = mk(&db, "Merge", Some(0.2), &[r]);
    let cc = db.computed_confidence(d).unwrap();
    assert_eq!(cc.declared, Some(0.2), "declared is untouched");
    approx(cc.computed, 0.9);
    assert!(cc.has_lineage);
}

// ---- M-1 / M-2 / M-3: missing-confidence policies ----

#[test]
fn m1_missing_zero_flagged() {
    let db = AletheiaDB::new().unwrap(); // default missing = Zero
    let r = mk(&db, "Doc", None, &[]); // root without confidence
    let cc = db.computed_confidence(r).unwrap();
    approx(cc.computed, 0.0);
    assert_eq!(cc.declared, None);
    assert!(cc.has_missing_inputs, "missing must be flagged");
}

#[test]
fn m2_missing_neutral_flagged() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::weakest_link(MissingConfidencePolicy::Neutral))
        .unwrap();
    let r = mk(&db, "Doc", None, &[]);
    let cc = db.computed_confidence(r).unwrap();
    approx(cc.computed, 0.5);
    assert!(cc.has_missing_inputs);
}

#[test]
fn m3_missing_ignore_dropped_flagged() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::weakest_link(MissingConfidencePolicy::Ignore))
        .unwrap();
    let r_missing = mk(&db, "Doc", None, &[]);
    let r_ok = mk(&db, "Doc", Some(0.8), &[]);
    // Ignore drops the missing input; weakest-link over the rest = 0.8.
    let d = mk(&db, "Merge", None, &[r_missing, r_ok]);
    let cc = db.computed_confidence(d).unwrap();
    approx(cc.computed, 0.8);
    assert!(cc.has_missing_inputs);
}

// ---- R-1 / R-2 / R-3: retracted & absent dominate ----

#[test]
fn r1_retracted_weakest_link_dominates() {
    let db = AletheiaDB::new().unwrap();
    let r = mk(&db, "Doc", Some(0.9), &[]);
    let r2 = mk(&db, "Doc", Some(0.8), &[]);
    let d = mk(&db, "Merge", None, &[r, r2]);
    // Retract r effective-now: a non-empty valid interval that has ENDED as
    // of now, so it is terminal (Group 2 valid-time-aware terminality).
    if let EntityId::Node(nid) = r.entity {
        db.retract_node(nid, time::now()).unwrap();
    }
    let cc = db.computed_confidence(d).unwrap();
    approx(cc.computed, 0.0); // min(0.0 retracted, 0.8) = 0.0
    assert!(cc.has_retracted_inputs);
}

#[test]
fn r2_retracted_noisy_or_caps_node() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
    let r = mk(&db, "Doc", Some(0.9), &[]);
    let d = mk(&db, "Merge", None, &[r]); // single retracted source
    if let EntityId::Node(nid) = r.entity {
        db.retract_node(nid, time::now()).unwrap();
    }
    let cc = db.computed_confidence(d).unwrap();
    approx(cc.computed, 0.0); // 1-(1-0)=0 : retracted does not vanish
    assert!(cc.has_retracted_inputs);
}

// R-2b: a retracted contributor dominates a MULTI-source noisy-OR node — the
// 0.0 must NOT be absorbed as the noisy-OR identity term by a live sibling.
#[test]
fn r2b_retracted_noisy_or_multisource_dominates() {
    let db = AletheiaDB::new().unwrap();
    db.set_trust_policy(TrustPolicy::noisy_or(MissingConfidencePolicy::Zero))
        .unwrap();
    let r = mk(&db, "Doc", Some(0.9), &[]);
    let live = mk(&db, "Doc", Some(0.9), &[]);
    let d = mk(&db, "Merge", None, &[r, live]);
    // Retract r effective-now: a non-empty closed interval ending at now.
    if let EntityId::Node(nid) = r.entity {
        db.retract_node(nid, time::now()).unwrap();
    }
    let cc = db.computed_confidence(d).unwrap();
    // WITHOUT the terminal-child short-circuit this would be
    // noisy_or{0.0, 0.9} = 0.9 (the retraction silently absorbed).
    approx(cc.computed, 0.0);
    assert!(cc.has_retracted_inputs);
}

#[test]
fn r3_absent_deleted_upstream_dominates() {
    let db = AletheiaDB::new().unwrap();
    let r = mk(&db, "Doc", Some(0.9), &[]);
    let r2 = mk(&db, "Doc", Some(0.8), &[]);
    let d = mk(&db, "Merge", None, &[r, r2]);
    // Delete r: an empty-valid tombstone -> Absent (distinct from Retracted).
    if let EntityId::Node(nid) = r.entity {
        db.write(|tx| tx.delete_node(nid)).unwrap();
    }
    let cc = db.computed_confidence(d).unwrap();
    approx(cc.computed, 0.0);
    assert!(cc.has_retracted_inputs);
}

// ---- Group 2: valid-time-aware terminality ----

// The classifier keys terminality on the eval instant, not merely on
// is_closed(): empty -> Absent, ended-as-of-now -> Retracted, an interval
// containing (or ahead of) now -> live.
#[test]
fn classify_valid_interval_is_valid_time_aware() {
    let now = time::now();
    let past = Timestamp::new_unchecked(now.wallclock() - 1_000_000, 0);
    let future = Timestamp::new_unchecked(now.wallclock() + 86_400_000_000, 0);
    let far_future = Timestamp::new_unchecked(i64::MAX / 2, 0);
    // Empty interval -> delete tombstone (Absent).
    assert_eq!(
        classify_valid_interval(past, past, now),
        Some(ConfidenceSource::Absent)
    );
    // Interval ended as of now -> Retracted.
    assert_eq!(
        classify_valid_interval(past, now, now),
        Some(ConfidenceSource::Retracted)
    );
    // (b) Bounded interval [past, future) currently CONTAINING now -> live.
    assert_eq!(classify_valid_interval(past, future, now), None);
    // (a) Effective-future retraction [~now, future) -> live.
    assert_eq!(classify_valid_interval(now, future, now), None);
    // Open-ended (effectively unbounded) interval -> live.
    assert_eq!(classify_valid_interval(past, far_future, now), None);
}

// (a) A fact retracted effective-FUTURE is still valid now, so it
// contributes its confidence (provenance re-stamped so the live version
// keeps it) — NOT scored 0.0.
#[test]
fn future_effective_retraction_still_contributes() {
    let db = AletheiaDB::new().unwrap();
    let r = mk(&db, "Doc", Some(0.9), &[]);
    let r2 = mk(&db, "Doc", Some(0.8), &[]);
    let d = mk(&db, "Merge", None, &[r, r2]);
    // Close the valid interval ~1 day out (still valid now); preserve the
    // 0.9 confidence on the live version by re-stamping provenance.
    if let EntityId::Node(nid) = r.entity {
        let valid_to = Timestamp::new_unchecked(time::now().wallclock() + 86_400_000_000, 0);
        db.retract_node_with_provenance(nid, valid_to, Some(prov(0.9)))
            .unwrap();
    }
    let cc = db.computed_confidence(d).unwrap();
    approx(cc.computed, 0.8); // r is live: min(0.9, 0.8) = 0.8
    assert!(!cc.has_retracted_inputs);
}

// (b) A fact with a naturally-bounded valid interval [past, future) that
// currently CONTAINS now contributes its confidence.
#[test]
fn bounded_interval_containing_now_contributes() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now().wallclock();
    let past = Timestamp::new_unchecked(now - 86_400_000_000, 0); // 1 day ago
    let (nid, vid) = db
        .create_node_with_options_and_lineage(
            "Doc",
            PropertyMap::new(),
            WriteRequestOptions::new()
                .with_valid_from(past)
                .with_provenance(prov(0.9)),
            &[],
        )
        .unwrap();
    let r = LineageRef::new(nid, vid);
    let r2 = mk(&db, "Doc", Some(0.8), &[]);
    let d = mk(&db, "Merge", None, &[r, r2]);
    // Bound the interval 1 day in the future: [1-day-ago, 1-day-hence)
    // contains now; keep the confidence on the live version.
    let future = Timestamp::new_unchecked(now + 86_400_000_000, 0);
    db.retract_node_with_provenance(nid, future, Some(prov(0.9)))
        .unwrap();
    let cc = db.computed_confidence(d).unwrap();
    approx(cc.computed, 0.8); // r live -> min(0.9, 0.8) = 0.8
    assert!(!cc.has_retracted_inputs);
}

// Adversarial #7: a fact that PREDATES the as-of transaction time (not yet
// recorded at T) is Absent and contributes 0.0, but is NOT a retraction — it
// must not flag `has_retracted_inputs`.
#[test]
fn predates_transaction_time_is_absent_without_retracted_flag() {
    let db = AletheiaDB::new().unwrap();
    let t_before = time::now(); // captured BEFORE the fact is recorded
    let r = mk(&db, "Doc", Some(0.9), &[]);
    let cc = db.computed_confidence_as_of(r, t_before).unwrap();
    approx(cc.computed, 0.0); // did not exist at T -> 0.0
    assert!(
        !cc.has_retracted_inputs,
        "predates-T is not a retraction, must not flag has_retracted_inputs"
    );
}

// ---- T1a..T1h: valid-time-AWARE terminality (#3382 follow-up) ----
//
// These exercise the explicit valid-time evaluation coordinate: terminality
// is keyed on the EVALUATION coordinate, not wallclock `time::now()`. A fact
// whose valid interval has ended at the coordinate is terminal; a
// future-dated retraction is NOT yet terminal at an earlier coordinate.

/// Microseconds in one day (valid-time offset unit for these fixtures).
const DAY_US: i64 = 86_400_000_000;

fn ts(micros: i64) -> Timestamp {
    Timestamp::new_unchecked(micros, 0)
}

// Far-future transaction time: makes every recorded version (incl. the
// retraction) visible, so only the valid-time coordinate governs the result.
fn late_tt() -> Timestamp {
    Timestamp::new_unchecked(i64::MAX / 2, 0)
}

// T1a / T1b: a future-dated retraction is terminal ONLY once the evaluation
// valid-time coordinate reaches the cutoff.
#[test]
fn t1a_t1b_future_retraction_terminal_only_after_cutoff() {
    let db = AletheiaDB::new().unwrap(); // weakest-link default
    let r = mk(&db, "Doc", Some(0.9), &[]);
    let r2 = mk(&db, "Doc", Some(0.8), &[]);
    let d = mk(&db, "Merge", None, &[r, r2]);
    let now = time::now().wallclock();
    let cutoff = ts(now + DAY_US); // retract effective +1 day
    if let EntityId::Node(nid) = r.entity {
        db.retract_node_with_provenance(nid, cutoff, Some(prov(0.9)))
            .unwrap();
    }

    // T1a: coordinate BEFORE the cutoff -> r still live -> not terminal.
    let cc_before = db
        .computed_confidence_as_of_bitemporal(d, ts(now), late_tt())
        .unwrap();
    approx(cc_before.computed, 0.8); // min(0.9 live, 0.8)
    assert!(
        !cc_before.has_retracted_inputs,
        "T1a: future retraction is not terminal before its cutoff"
    );

    // T1b: coordinate AT/AFTER the cutoff -> r retracted -> terminal.
    let cc_after = db
        .computed_confidence_as_of_bitemporal(d, ts(now + 2 * DAY_US), late_tt())
        .unwrap();
    approx(cc_after.computed, 0.0);
    assert!(
        cc_after.has_retracted_inputs,
        "T1b: retraction is terminal at/after its cutoff"
    );
}

// T1c: a bounded-but-currently-valid interval [t0, t1) evaluated at a
// coordinate strictly before t1 is NOT terminal.
#[test]
fn t1c_bounded_currently_valid_not_terminal() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now().wallclock();
    let past = ts(now - DAY_US);
    let (nid, vid) = db
        .create_node_with_options_and_lineage(
            "Doc",
            PropertyMap::new(),
            WriteRequestOptions::new()
                .with_valid_from(past)
                .with_provenance(prov(0.9)),
            &[],
        )
        .unwrap();
    let r = LineageRef::new(nid, vid);
    let r2 = mk(&db, "Doc", Some(0.8), &[]);
    let d = mk(&db, "Merge", None, &[r, r2]);
    // Interval [now-1d, now+1d); coordinate now is strictly < t1.
    db.retract_node_with_provenance(nid, ts(now + DAY_US), Some(prov(0.9)))
        .unwrap();
    let cc = db
        .computed_confidence_as_of_bitemporal(d, ts(now), late_tt())
        .unwrap();
    approx(cc.computed, 0.8);
    assert!(!cc.has_retracted_inputs);
}

// T1d: the exact bug the wallclock-now approximation had. A fact whose
// interval has ENDED relative to wallclock now, but had NOT ended at an
// earlier coordinate, is live at that earlier coordinate. Mirror: a fact
// live now but retracted in the future is terminal at a future coordinate.
#[test]
fn t1d_as_of_valid_time_differs_from_wallclock_now() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now().wallclock();
    let past_start = ts(now - 2 * DAY_US);
    let (nid, vid) = db
        .create_node_with_options_and_lineage(
            "Doc",
            PropertyMap::new(),
            WriteRequestOptions::new()
                .with_valid_from(past_start)
                .with_provenance(prov(0.9)),
            &[],
        )
        .unwrap();
    let r = LineageRef::new(nid, vid);
    let r2 = mk(&db, "Doc", Some(0.8), &[]);
    let d = mk(&db, "Merge", None, &[r, r2]);
    // Retract effective 1 day ago: interval becomes [now-2d, now-1d), which
    // has ended as of wallclock now.
    db.retract_node_with_provenance(nid, ts(now - DAY_US), Some(prov(0.9)))
        .unwrap();

    // At wallclock now r is terminal (unchanged legacy behavior).
    let cc_now = db.computed_confidence(d).unwrap();
    approx(cc_now.computed, 0.0);
    assert!(cc_now.has_retracted_inputs);

    // Evaluated 1.5 days ago the interval had NOT ended -> live (the fix).
    let earlier = ts(now - DAY_US - DAY_US / 2);
    let cc_earlier = db
        .computed_confidence_as_of_bitemporal(d, earlier, late_tt())
        .unwrap();
    approx(cc_earlier.computed, 0.8);
    assert!(
        !cc_earlier.has_retracted_inputs,
        "T1d: interval had not ended at the earlier coordinate"
    );

    // Mirror: a fact valid now but retracted at now+1d is terminal when
    // evaluated at now+2d, live when evaluated at now.
    let lr = mk(&db, "Doc", Some(0.7), &[]);
    let dd = mk(&db, "Merge", None, &[lr]);
    if let EntityId::Node(n) = lr.entity {
        db.retract_node_with_provenance(n, ts(now + DAY_US), Some(prov(0.7)))
            .unwrap();
    }
    let cc_future = db
        .computed_confidence_as_of_bitemporal(dd, ts(now + 2 * DAY_US), late_tt())
        .unwrap();
    approx(cc_future.computed, 0.0);
    assert!(
        cc_future.has_retracted_inputs,
        "T1d mirror: terminal at a future coordinate past the end"
    );
    let cc_live = db
        .computed_confidence_as_of_bitemporal(dd, ts(now), late_tt())
        .unwrap();
    approx(cc_live.computed, 0.7);
    assert!(!cc_live.has_retracted_inputs);
}

// T1e: back-compat. Omitting the valid-time coordinate reproduces prior
// behavior exactly (valid_now == wallclock now) across all entry points.
#[test]
fn t1e_back_compat_no_valid_coordinate_matches_now() {
    let db = AletheiaDB::new().unwrap();
    let r = mk(&db, "Doc", Some(0.9), &[]);
    let d = mk(&db, "Merge", None, &[r]);
    let cc_plain = db.computed_confidence(d).unwrap();
    let cc_as_of = db.computed_confidence_as_of(d, time::now()).unwrap();
    let cc_bi = db
        .computed_confidence_as_of_bitemporal(d, time::now(), time::now())
        .unwrap();
    approx(cc_plain.computed, 0.9);
    approx(cc_plain.computed, cc_as_of.computed);
    approx(cc_plain.computed, cc_bi.computed);
    // Default TrustOptions (no valid coordinate) also equals now.
    let bd = db.trust_breakdown(d, &TrustOptions::new());
    approx(bd.confidence, cc_plain.computed);
}

// T1f: carve-out preserved WITH a valid-time coordinate supplied. start==end
// is Absent; a version predating the as-of tt is Absent but NOT a retraction.
#[test]
fn t1f_carveout_preserved_with_valid_coordinate() {
    let past = ts(time::now().wallclock() - DAY_US);
    assert_eq!(
        classify_valid_interval(past, past, past),
        Some(ConfidenceSource::Absent),
        "start==end is an Absent tombstone at any coordinate"
    );

    let db = AletheiaDB::new().unwrap();
    let t_before = time::now(); // captured BEFORE the fact is recorded
    let r = mk(&db, "Doc", Some(0.9), &[]);
    let cc = db
        .computed_confidence_as_of_bitemporal(r, time::now(), t_before)
        .unwrap();
    approx(cc.computed, 0.0); // did not exist at tt
    assert!(
        !cc.has_retracted_inputs,
        "T1f: predates-tt is not a retraction even with a valid coordinate"
    );
}

// T1g: boundary — a coordinate exactly equal to the interval end is terminal
// (half-open [start, end)).
#[test]
fn t1g_boundary_coordinate_equals_end_is_terminal() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now().wallclock();
    let r = mk(&db, "Doc", Some(0.9), &[]);
    let r2 = mk(&db, "Doc", Some(0.8), &[]);
    let d = mk(&db, "Merge", None, &[r, r2]);
    let cutoff = ts(now + DAY_US);
    if let EntityId::Node(nid) = r.entity {
        db.retract_node_with_provenance(nid, cutoff, Some(prov(0.9)))
            .unwrap();
    }
    let cc = db
        .computed_confidence_as_of_bitemporal(d, cutoff, late_tt())
        .unwrap();
    approx(cc.computed, 0.0);
    assert!(
        cc.has_retracted_inputs,
        "T1g: coordinate == interval end is terminal (half-open)"
    );
}

// T1h: the valid-time coordinate flows through the recursive closure so a
// deep input is judged terminal-or-not at the SAME coordinate.
#[test]
fn t1h_valid_coordinate_flows_through_recursive_closure() {
    let db = AletheiaDB::new().unwrap();
    let now = time::now().wallclock();
    let r = mk(&db, "Doc", Some(0.9), &[]); // future-retracted, 2 levels down
    let m = mk(&db, "Merge", None, &[r]); // intermediate pass-through
    let sibling = mk(&db, "Doc", Some(0.8), &[]);
    let top = mk(&db, "Merge", None, &[m, sibling]);
    let cutoff = ts(now + DAY_US);
    if let EntityId::Node(nid) = r.entity {
        db.retract_node_with_provenance(nid, cutoff, Some(prov(0.9)))
            .unwrap();
    }
    // Before cutoff: deep input r live -> not terminal.
    let cc_before = db
        .computed_confidence_as_of_bitemporal(top, ts(now), late_tt())
        .unwrap();
    approx(cc_before.computed, 0.8); // min(m=0.9, sibling=0.8)
    assert!(!cc_before.has_retracted_inputs);
    // After cutoff: deep input judged terminal at the SAME coordinate and
    // dominates up the chain.
    let cc_after = db
        .computed_confidence_as_of_bitemporal(top, ts(now + 2 * DAY_US), late_tt())
        .unwrap();
    approx(cc_after.computed, 0.0);
    assert!(
        cc_after.has_retracted_inputs,
        "T1h: deep retracted input dominates at the shared coordinate"
    );
}

// ---- D-1: deep chain is cycle/overflow-safe; memoization exercised ----

#[test]
fn d1_deep_chain_no_overflow() {
    let db = AletheiaDB::new().unwrap();
    let mut prev = mk(&db, "Doc", Some(0.9), &[]);
    for _ in 0..200 {
        prev = mk(&db, "L", None, &[prev]);
    }
    // Single-parent chain passes the value through; no panic/overflow.
    approx(db.computed_confidence(prev).unwrap().computed, 0.9);
}

// T-2 backstop: a chain deeper than SCALAR_MAX_DEPTH (1024) exercises the
// scalar truncation / conservative-leaf backstop and flags `truncated`.
#[test]
fn scalar_depth_backstop_truncates_beyond_1024() {
    let db = AletheiaDB::new().unwrap();
    let mut prev = mk(&db, "Doc", Some(0.9), &[]);
    // Build a single-parent chain deeper than SCALAR_MAX_DEPTH so the
    // recursion hits the hard depth cap and marks the result truncated.
    for _ in 0..(SCALAR_MAX_DEPTH + 32) {
        prev = mk(&db, "L", None, &[prev]);
    }
    let cc = db.computed_confidence(prev).unwrap();
    assert!(
        cc.truncated,
        "a chain deeper than SCALAR_MAX_DEPTH must set truncated"
    );
}

// Lazy policy reflection: a per-label policy set AFTER the facts already
// exist is honored on the NEXT computed-confidence read (nothing is stored).
#[test]
fn policy_change_after_facts_is_lazily_reflected() {
    let db = AletheiaDB::new().unwrap(); // default weakest-link
    let r1 = mk(&db, "Doc", Some(0.6), &[]);
    let r2 = mk(&db, "Doc", Some(0.6), &[]);
    let d = mk(&db, "Merge", None, &[r1, r2]);
    // Weakest-link now: min(0.6, 0.6) = 0.6.
    approx(db.computed_confidence(d).unwrap().computed, 0.6);
    // Change the "Merge" label policy to noisy-OR AFTER the facts exist.
    db.set_trust_policy_for_label(
        "Merge",
        TrustPolicy::noisy_or(MissingConfidencePolicy::Zero),
    )
    .unwrap();
    // The next read reflects the NEW policy: 1-(0.4)(0.4) = 0.84.
    approx(db.computed_confidence(d).unwrap().computed, 0.84);
}

// ---- A-1 / A-2 / A-3: bi-temporal honesty ----

#[test]
fn as_of_reactive_and_stable() {
    let db = AletheiaDB::new().unwrap();
    // Root at 0.9, derived D from it.
    let (r_nid, r_v_old) = db
        .create_node_with_options_and_lineage("Doc", PropertyMap::new(), opts(Some(0.9)), &[])
        .unwrap();
    let r_ref = LineageRef::new(r_nid, r_v_old);
    let d = mk(&db, "Merge", None, &[r_ref]);

    // A-1 anchor: D's own commit time — after D (and its lineage) exist, but
    // before the update. `resolve_ref` at this tt sees the old root version.
    let t_anchor = db
        .historical
        .read()
        .get_node_version(d.version)
        .unwrap()
        .commit_timestamp;

    // Supersede the root with new confidence 0.5.
    db.update_node_with_options_and_lineage(r_nid, PropertyMap::new(), opts(Some(0.5)), &[])
        .unwrap();

    // A-2 reactive-at-now: D reflects the NEW upstream confidence.
    approx(db.computed_confidence(d).unwrap().computed, 0.5);

    // A-1 as-of earlier: D reflects the confidence as recorded at t_anchor.
    approx(
        db.computed_confidence_as_of(d, t_anchor).unwrap().computed,
        0.9,
    );

    // A-3 no-op AS OF: at/after the latest tx == unscoped.
    let late = Timestamp::new_unchecked(i64::MAX / 2, 0);
    approx(
        db.computed_confidence_as_of(d, late).unwrap().computed,
        db.computed_confidence(d).unwrap().computed,
    );
}

// ---- error surface: dangling ref -> VersionNotFound ----

#[test]
fn dangling_ref_is_version_not_found() {
    let db = AletheiaDB::new().unwrap();
    let node = db.create_node("Doc", PropertyMap::new()).unwrap();
    let bogus = LineageRef::new(node, VersionId::new(999_999).unwrap());
    let err = db.computed_confidence(bogus).unwrap_err();
    assert!(
        matches!(err, Error::Storage(StorageError::VersionNotFound(_))),
        "expected VersionNotFound, got {err:?}"
    );
}

#[test]
fn node_computed_confidence_resolves_current_ref() {
    let db = AletheiaDB::new().unwrap();
    let r = mk(&db, "Doc", Some(0.75), &[]);
    if let EntityId::Node(nid) = r.entity {
        let cc = db.node_computed_confidence(nid).unwrap();
        approx(cc.computed, 0.75);
    }
}

// ---- M4: explainable breakdown ----

// AC3: the breakdown matches the hand-computed tree node by node.
#[test]
fn breakdown_matches_hand_computed_tree() {
    let db = AletheiaDB::new().unwrap(); // weakest-link default
    let r1 = mk(&db, "Doc", Some(0.9), &[]);
    let r2 = mk(&db, "Doc", Some(0.8), &[]);
    let r3 = mk(&db, "Doc", Some(0.3), &[]);
    let m1 = mk(&db, "Merge", None, &[r1, r2]); // 0.8
    let m2 = mk(&db, "Merge", None, &[r3]); // 0.3
    let top = mk(&db, "Merge", None, &[m1, m2]); // 0.3

    let bd = db.trust_breakdown(top, &TrustOptions::new());
    assert_eq!(bd.reference, top);
    approx(bd.confidence, 0.3);
    assert_eq!(bd.source, ConfidenceSource::Computed);
    assert_eq!(bd.combinator, Some(TrustCombinator::WeakestLink));
    assert_eq!(bd.status, FactStatus::Current);
    assert!(!bd.truncated);
    assert_eq!(bd.children.len(), 2);

    // child 0 == m1 (0.8) over two declared roots.
    let m1_bd = &bd.children[0];
    assert_eq!(m1_bd.reference, m1);
    approx(m1_bd.confidence, 0.8);
    assert_eq!(m1_bd.children.len(), 2);
    assert_eq!(m1_bd.children[0].reference, r1);
    approx(m1_bd.children[0].confidence, 0.9);
    assert_eq!(m1_bd.children[0].source, ConfidenceSource::Declared);
    assert_eq!(m1_bd.children[0].combinator, None);
    assert!(m1_bd.children[0].children.is_empty());
    approx(m1_bd.children[1].confidence, 0.8);

    // child 1 == m2 (0.3) over one declared root.
    let m2_bd = &bd.children[1];
    assert_eq!(m2_bd.reference, m2);
    approx(m2_bd.confidence, 0.3);
    assert_eq!(m2_bd.children.len(), 1);
    approx(m2_bd.children[0].confidence, 0.3);
    assert_eq!(m2_bd.children[0].source, ConfidenceSource::Declared);
}

// T-1: a depth-truncated breakdown keeps full-accuracy confidence values.
#[test]
fn breakdown_truncated_value_intact() {
    let db = AletheiaDB::new().unwrap();
    let r1 = mk(&db, "Doc", Some(0.9), &[]);
    let r2 = mk(&db, "Doc", Some(0.8), &[]);
    let r3 = mk(&db, "Doc", Some(0.3), &[]);
    let m1 = mk(&db, "Merge", None, &[r1, r2]);
    let m2 = mk(&db, "Merge", None, &[r3]);
    let top = mk(&db, "Merge", None, &[m1, m2]);

    let full = db.computed_confidence(top).unwrap().computed;
    // Depth cap of 1: children present but their subtrees are elided.
    let bd = db.trust_breakdown(top, &TrustOptions::new().with_max_depth(1));
    approx(bd.confidence, full); // NO over-trust despite truncation.
    assert!(bd.truncated);
    assert_eq!(bd.children.len(), 2);
    for child in &bd.children {
        assert!(child.truncated, "depth-capped child is truncated");
        assert!(child.children.is_empty(), "child subtree elided");
    }
    // The elided child still reports its own full-accuracy value.
    approx(bd.children[0].confidence, 0.8);
    approx(bd.children[1].confidence, 0.3);
}

// T-2: a node-budget-truncated breakdown is conservative (full value, fewer
// serialized nodes).
#[test]
fn breakdown_node_budget_conservative() {
    let db = AletheiaDB::new().unwrap();
    let r1 = mk(&db, "Doc", Some(0.9), &[]);
    let r2 = mk(&db, "Doc", Some(0.8), &[]);
    let r3 = mk(&db, "Doc", Some(0.3), &[]);
    let m1 = mk(&db, "Merge", None, &[r1, r2]);
    let m2 = mk(&db, "Merge", None, &[r3]);
    let top = mk(&db, "Merge", None, &[m1, m2]);

    let full = db.computed_confidence(top).unwrap().computed;
    let bd = db.trust_breakdown(top, &TrustOptions::new().with_max_nodes(1));
    approx(bd.confidence, full);
    assert!(bd.truncated);
    // Only one child fit within the node budget.
    assert_eq!(bd.children.len(), 1);
    approx(bd.children[0].confidence, 0.8);
}

// Review-fix #2: the breakdown distinguishes Retracted from Absent.
#[test]
fn breakdown_retracted_vs_absent_distinct() {
    // Retracted upstream.
    let db = AletheiaDB::new().unwrap();
    let r = mk(&db, "Doc", Some(0.9), &[]);
    let d = mk(&db, "Merge", None, &[r]);
    if let EntityId::Node(nid) = r.entity {
        db.retract_node(nid, time::now()).unwrap();
    }
    let bd = db.trust_breakdown(d, &TrustOptions::new());
    assert_eq!(bd.children.len(), 1);
    assert_eq!(
        bd.children[0].source,
        ConfidenceSource::Retracted,
        "retraction is labelled Retracted"
    );
    assert_eq!(bd.children[0].status, FactStatus::Absent);

    // Deleted upstream.
    let db = AletheiaDB::new().unwrap();
    let r = mk(&db, "Doc", Some(0.9), &[]);
    let d = mk(&db, "Merge", None, &[r]);
    if let EntityId::Node(nid) = r.entity {
        db.write(|tx| tx.delete_node(nid)).unwrap();
    }
    let bd = db.trust_breakdown(d, &TrustOptions::new());
    assert_eq!(
        bd.children[0].source,
        ConfidenceSource::Absent,
        "deletion is labelled Absent, distinct from Retracted"
    );
}

// A leaf breakdown reports its declared confidence with no combinator.
#[test]
fn breakdown_leaf_is_declared() {
    let db = AletheiaDB::new().unwrap();
    let r = mk(&db, "Doc", Some(0.7), &[]);
    let bd = db.trust_breakdown(r, &TrustOptions::new());
    approx(bd.confidence, 0.7);
    assert_eq!(bd.source, ConfidenceSource::Declared);
    assert_eq!(bd.combinator, None);
    assert!(bd.children.is_empty());
    assert!(!bd.truncated);
}

// ---- M5: computed-confidence predicate (AC7) ----

#[test]
fn computed_confidence_filter_threshold() {
    let db = AletheiaDB::new().unwrap(); // weakest-link
    let r1 = mk(&db, "Doc", Some(0.9), &[]);
    let r2 = mk(&db, "Doc", Some(0.3), &[]);
    let d = mk(&db, "Merge", None, &[r1, r2]); // computed = 0.3

    assert!(
        db.computed_confidence_matches(d, &ComputedConfidenceFilter::at_least(0.2))
            .unwrap()
    );
    assert!(
        !db.computed_confidence_matches(d, &ComputedConfidenceFilter::at_least(0.5))
            .unwrap()
    );
    // Inactive filter matches (and validates existence).
    assert!(
        db.computed_confidence_matches(d, &ComputedConfidenceFilter::default())
            .unwrap()
    );
}

#[test]
fn filter_by_computed_confidence_retains_order() {
    let db = AletheiaDB::new().unwrap();
    let a = mk(&db, "Doc", Some(0.9), &[]); // 0.9
    let low_root = mk(&db, "Doc", Some(0.1), &[]);
    let b = mk(&db, "Merge", None, &[low_root]); // 0.1
    let c = mk(&db, "Doc", Some(0.6), &[]); // 0.6

    let kept = db
        .filter_by_computed_confidence(&[a, b, c], &ComputedConfidenceFilter::at_least(0.5))
        .unwrap();
    assert_eq!(
        kept,
        vec![a, c],
        "0.1-confidence fact filtered out, order kept"
    );
}

#[test]
fn passes_confidence_filters_ands_declared_and_computed() {
    use crate::core::provenance::ProvenanceFilter;
    let db = AletheiaDB::new().unwrap();
    // Derived fact: writer declared 0.95, but computed from a 0.2 root = 0.2.
    let root = mk(&db, "Doc", Some(0.2), &[]);
    let (nid, vid) = db
        .create_node_with_options_and_lineage(
            "Merge",
            PropertyMap::new(),
            WriteRequestOptions::new().with_provenance(prov(0.95)),
            &[root],
        )
        .unwrap();
    let d = LineageRef::new(nid, vid);

    // Declared filter (>= 0.9) passes; computed filter (>= 0.5) fails -> AND = false.
    let declared = ProvenanceFilter::validated(None, None, Some(0.9), false)
        .unwrap()
        .unwrap();
    assert!(
        !db.passes_confidence_filters(
            d,
            Some(&declared),
            &ComputedConfidenceFilter::at_least(0.5),
        )
        .unwrap(),
        "declared passes but computed fails -> filtered out"
    );

    // Both satisfiable: declared >= 0.9 and computed >= 0.1 -> AND = true.
    assert!(
        db.passes_confidence_filters(d, Some(&declared), &ComputedConfidenceFilter::at_least(0.1),)
            .unwrap()
    );

    // Declared filter that the fact fails (>= 0.99) -> AND = false regardless.
    let strict = ProvenanceFilter::validated(None, None, Some(0.99), false)
        .unwrap()
        .unwrap();
    assert!(
        !db.passes_confidence_filters(d, Some(&strict), &ComputedConfidenceFilter::default())
            .unwrap()
    );
}

#[cfg(feature = "semantic-retrieval-fusion")]
#[test]
fn computed_confidence_signal_supplies_value() {
    let db = AletheiaDB::new().unwrap();
    let r1 = mk(&db, "Doc", Some(0.9), &[]);
    let r2 = mk(&db, "Doc", Some(0.3), &[]);
    let d = mk(&db, "Merge", None, &[r1, r2]);
    assert_eq!(db.computed_confidence_signal(d), Some(0.3));
}
