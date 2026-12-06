use super::*;
use crate::core::PropertyMapBuilder;
use crate::core::id::NodeId;
use crate::core::property::PropertyMap;
use crate::core::temporal::{BiTemporalInterval, TimeRange};

// ---- fixture builders --------------------------------------------------

fn ts(micros: i64) -> Timestamp {
    Timestamp::new(micros, 0).expect("valid timestamp")
}

fn vid(n: u64) -> VersionId {
    VersionId::new(n).expect("valid version id")
}

fn node_entity(n: u64) -> EntityId {
    EntityId::Node(NodeId::new(n).unwrap())
}

fn prov(source: Option<&str>, confidence: Option<f64>) -> Provenance {
    Provenance::from_parts(source.map(String::from), confidence, None, None, None).unwrap()
}

fn one_prop(key: &str, val: impl Into<PropertyValue>) -> PropertyMap {
    PropertyMapBuilder::new().insert(key, val).build()
}

fn open_version(
    num: u64,
    valid_from: i64,
    tx: i64,
    props: PropertyMap,
    provenance: Option<Provenance>,
) -> VersionInfo {
    VersionInfo {
        version_number: num,
        version_id: vid(num),
        temporal: BiTemporalInterval::with_valid_time(ts(valid_from), ts(tx)),
        properties: props,
        label: "Company".to_string(),
        provenance,
    }
}

fn closed_version(
    num: u64,
    valid_from: i64,
    valid_to: i64,
    tx: i64,
    props: PropertyMap,
    provenance: Option<Provenance>,
) -> VersionInfo {
    let valid = TimeRange::between(ts(valid_from), ts(valid_to)).expect("valid range");
    VersionInfo {
        version_number: num,
        version_id: vid(num),
        temporal: BiTemporalInterval::new(valid, TimeRange::from(ts(tx))),
        properties: props,
        label: "Company".to_string(),
        provenance,
    }
}

fn history(versions: Vec<VersionInfo>) -> EntityHistory {
    EntityHistory { versions }
}

fn analyze(h: &EntityHistory, property: &str) -> ContradictionGenealogy {
    genealogy_entity_property(node_entity(42), h, property, &GenealogyOptions::default())
}

// ---- case 1: no contradiction -----------------------------------------

#[test]
fn single_version_no_contradiction() {
    let h = history(vec![open_version(
        1,
        1000,
        100,
        one_prop("ceo", "Alice"),
        None,
    )]);
    let g = analyze(&h, "ceo");
    assert!(!g.has_contradiction());
    assert!(g.claims.is_empty());
    assert!(g.pairs.is_empty());
    assert!(g.divergence_point.is_none());
    assert!(!g.narrative.is_empty(), "narrative must never be empty");
}

#[test]
fn retracted_prior_non_overlapping_not_flagged() {
    // v1 valid [1000, 2000) retracted; v2 valid [2000, ∞) — no overlap.
    let h = history(vec![
        closed_version(1, 1000, 2000, 100, one_prop("ceo", "Alice"), None),
        open_version(2, 2000, 200, one_prop("ceo", "Bob"), None),
    ]);
    let g = analyze(&h, "ceo");
    assert!(
        !g.has_contradiction(),
        "clean succession is not a contradiction"
    );
}

// ---- case 2: backdated correction => retroactive -----------------------

#[test]
fn backdated_correction_is_retroactive() {
    // v1 valid_from 2000; v2 backdates to 1000 with a different value,
    // overlapping [2000, ∞).
    let h = history(vec![
        open_version(1, 2000, 100, one_prop("ceo", "Alice"), None),
        open_version(2, 1000, 200, one_prop("ceo", "Bob"), None),
    ]);
    let g = analyze(&h, "ceo");
    assert!(g.has_contradiction());
    assert_eq!(g.pairs.len(), 1);
    assert_eq!(g.pairs[0].kind, DivergenceKind::RetroactiveCorrection);
    let d = g.divergence_point.unwrap();
    // valid = max(2000, 1000) = 2000; tx = later.transaction_from = 200.
    assert_eq!(d.valid_time, ts(2000));
    assert_eq!(d.transaction_time, ts(200));
}

// ---- case 3: forward unretracted => contemporaneous --------------------

#[test]
fn forward_unretracted_is_contemporaneous() {
    // v1 valid_from 1000 (open); v2 valid_from 2000 (open), different value.
    // Both remain asserted over [2000, ∞).
    let h = history(vec![
        open_version(1, 1000, 100, one_prop("ceo", "Alice"), None),
        open_version(2, 2000, 200, one_prop("ceo", "Bob"), None),
    ]);
    let g = analyze(&h, "ceo");
    assert!(g.has_contradiction());
    assert_eq!(g.pairs[0].kind, DivergenceKind::ContemporaneousDisagreement);
    let d = g.divergence_point.unwrap();
    assert_eq!(d.valid_time, ts(2000));
    assert_eq!(d.transaction_time, ts(200));
}

// ---- case 5: three-way chain ------------------------------------------

#[test]
fn three_way_chain() {
    // Three overlapping open claims with distinct values.
    let h = history(vec![
        open_version(1, 1000, 100, one_prop("ceo", "Alice"), None),
        open_version(2, 1000, 200, one_prop("ceo", "Bob"), None),
        open_version(3, 1000, 300, one_prop("ceo", "Carol"), None),
    ]);
    let g = analyze(&h, "ceo");
    assert!(g.has_contradiction());
    assert_eq!(g.claims.len(), 3, "3 competing claims");
    assert_eq!(g.pairs.len(), 3, "AB, AC, BC");
    // Earliest divergence is the second claim entering at tx=200.
    assert_eq!(g.divergence_point.unwrap().transaction_time, ts(200));
    // The middle claim supersedes v1 and is superseded by v3.
    let mid = g.claims.iter().find(|c| c.claim.version == vid(2)).unwrap();
    assert_eq!(mid.supersedes, Some(vid(1)));
    assert_eq!(mid.superseded_by, Some(vid(3)));
}

// ---- case 6: reaffirmation (equal value) not flagged -------------------

#[test]
fn equal_value_reassertion_not_flagged() {
    let h = history(vec![
        open_version(
            1,
            1000,
            100,
            one_prop("ceo", "Alice"),
            Some(prov(Some("a"), None)),
        ),
        open_version(
            2,
            1000,
            200,
            one_prop("ceo", "Alice"),
            Some(prov(Some("b"), None)),
        ),
    ]);
    let g = analyze(&h, "ceo");
    assert!(!g.has_contradiction(), "same value is not a contradiction");
}

// ---- case 7: unrelated property untouched ------------------------------

#[test]
fn unrelated_property_not_flagged() {
    // `ceo` conflicts, but `sector` is stable — analyzing `sector` is clean.
    let h = history(vec![
        open_version(
            1,
            1000,
            100,
            PropertyMapBuilder::new()
                .insert("ceo", "Alice")
                .insert("sector", "tech")
                .build(),
            None,
        ),
        open_version(
            2,
            1000,
            200,
            PropertyMapBuilder::new()
                .insert("ceo", "Bob")
                .insert("sector", "tech")
                .build(),
            None,
        ),
    ]);
    assert!(analyze(&h, "sector").pairs.is_empty());
    assert!(!analyze(&h, "ceo").pairs.is_empty());
}

// ---- case 8: missing provenance => unattributed bucket -----------------

#[test]
fn missing_provenance_unattributed_bucket() {
    let h = history(vec![
        open_version(
            1,
            1000,
            100,
            one_prop("ceo", "Alice"),
            Some(prov(Some("sec"), Some(0.9))),
        ),
        open_version(2, 1000, 200, one_prop("ceo", "Bob"), None),
    ]);
    let g = analyze(&h, "ceo");
    assert!(g.has_contradiction());
    // Two buckets: "sec" and the unattributed (None) bucket, None last.
    assert_eq!(g.sources.len(), 2);
    assert_eq!(g.sources[0].source.as_deref(), Some("sec"));
    assert_eq!(
        g.sources[1].source, None,
        "unattributed bucket is present and last"
    );
}

// ---- case 9: multi-source summary --------------------------------------

#[test]
fn multi_source_summary() {
    let h = history(vec![
        open_version(
            1,
            1000,
            100,
            one_prop("ceo", "Alice"),
            Some(prov(Some("sec"), Some(0.9))),
        ),
        open_version(
            2,
            1000,
            200,
            one_prop("ceo", "Bob"),
            Some(prov(Some("press"), Some(0.5))),
        ),
        open_version(
            3,
            1000,
            300,
            one_prop("ceo", "Bob"),
            Some(prov(Some("press"), Some(0.7))),
        ),
    ]);
    let g = analyze(&h, "ceo");
    let press = g
        .sources
        .iter()
        .find(|s| s.source.as_deref() == Some("press"))
        .unwrap();
    assert_eq!(press.claim_count, 2);
    assert_eq!(press.min_confidence, Some(0.5));
    assert_eq!(press.max_confidence, Some(0.7));
    assert_eq!(
        press.latest_confidence,
        Some(0.7),
        "latest = highest-tx member"
    );
    assert_eq!(press.most_recent_assertion, ts(300));
    assert_eq!(
        press.backs_values.len(),
        1,
        "press backs a single distinct value"
    );
    assert!(press.backs_values[0].contains("Bob"));
}

// ---- case 11: determinism ----------------------------------------------

#[test]
fn genealogy_is_byte_identical() {
    let h = history(vec![
        open_version(
            1,
            1000,
            100,
            one_prop("ceo", "Alice"),
            Some(prov(Some("sec"), Some(0.9))),
        ),
        open_version(
            2,
            1000,
            200,
            one_prop("ceo", "Bob"),
            Some(prov(Some("press"), Some(0.7))),
        ),
    ]);
    let a = analyze(&h, "ceo");
    let b = analyze(&h, "ceo");
    assert_eq!(a, b);
    assert_eq!(format!("{a:?}"), format!("{b:?}"));
}

#[test]
fn genealogy_is_key_order_independent() {
    let props_a = PropertyMapBuilder::new()
        .insert("ceo", "Alice")
        .insert("hq", "NYC")
        .build();
    let props_a_shuffled = PropertyMapBuilder::new()
        .insert("hq", "NYC")
        .insert("ceo", "Alice")
        .build();
    let props_b = PropertyMapBuilder::new()
        .insert("ceo", "Bob")
        .insert("hq", "NYC")
        .build();
    let props_b_shuffled = PropertyMapBuilder::new()
        .insert("hq", "NYC")
        .insert("ceo", "Bob")
        .build();
    let h1 = history(vec![
        open_version(1, 1000, 100, props_a, None),
        open_version(2, 1000, 200, props_b, None),
    ]);
    let h2 = history(vec![
        open_version(1, 1000, 100, props_a_shuffled, None),
        open_version(2, 1000, 200, props_b_shuffled, None),
    ]);
    assert_eq!(
        format!("{:?}", analyze(&h1, "ceo")),
        format!("{:?}", analyze(&h2, "ceo"))
    );
}

// ---- case 13: elision --------------------------------------------------

#[test]
fn max_claims_elision_sets_truncated() {
    let h = history(vec![
        open_version(1, 1000, 100, one_prop("ceo", "Alice"), None),
        open_version(2, 1000, 200, one_prop("ceo", "Bob"), None),
        open_version(3, 1000, 300, one_prop("ceo", "Carol"), None),
    ]);
    let g = genealogy_entity_property(
        node_entity(42),
        &h,
        "ceo",
        &GenealogyOptions::new().with_max_claims(2),
    );
    assert_eq!(g.claims.len(), 2);
    assert!(g.truncated, "elision must disclose truncation");
}

// ---- case 14: as_of_transaction_time -----------------------------------

#[test]
fn as_of_excludes_later_recorded() {
    let h = history(vec![
        open_version(1, 1000, 100, one_prop("ceo", "Alice"), None),
        open_version(2, 1000, 200, one_prop("ceo", "Bob"), None),
    ]);
    // Before the conflicting write entered (as_of=150): no contradiction.
    let g = genealogy_entity_property(
        node_entity(42),
        &h,
        "ceo",
        &GenealogyOptions::new().with_as_of_transaction_time(ts(150)),
    );
    assert!(!g.has_contradiction());
    // At/after (as_of=250): contradiction visible.
    let g2 = genealogy_entity_property(
        node_entity(42),
        &h,
        "ceo",
        &GenealogyOptions::new().with_as_of_transaction_time(ts(250)),
    );
    assert!(g2.has_contradiction());
}

// ---- case 17: value types ----------------------------------------------

#[test]
fn value_types_int_float_string_bool() {
    // Int
    let hi = history(vec![
        open_version(1, 1000, 100, one_prop("v", 1_i64), None),
        open_version(2, 1000, 200, one_prop("v", 2_i64), None),
    ]);
    assert!(analyze(&hi, "v").has_contradiction());
    // Float
    let hf = history(vec![
        open_version(1, 1000, 100, one_prop("v", 1.5_f64), None),
        open_version(2, 1000, 200, one_prop("v", 2.5_f64), None),
    ]);
    assert!(analyze(&hf, "v").has_contradiction());
    // String
    let hs = history(vec![
        open_version(1, 1000, 100, one_prop("v", "x"), None),
        open_version(2, 1000, 200, one_prop("v", "y"), None),
    ]);
    assert!(analyze(&hs, "v").has_contradiction());
    // Bool
    let hb = history(vec![
        open_version(1, 1000, 100, one_prop("v", true), None),
        open_version(2, 1000, 200, one_prop("v", false), None),
    ]);
    assert!(analyze(&hb, "v").has_contradiction());
}

// ---- case 20: narrative names divergence + sources ---------------------

#[test]
fn narrative_names_divergence_and_sources() {
    let h = history(vec![
        open_version(
            1,
            1000,
            100,
            one_prop("ceo", "Alice"),
            Some(prov(Some("sec"), Some(0.9))),
        ),
        open_version(
            2,
            1000,
            200,
            one_prop("ceo", "Bob"),
            Some(prov(Some("press"), Some(0.5))),
        ),
    ]);
    let g = analyze(&h, "ceo");
    assert!(g.narrative.contains("ceo"));
    assert!(g.narrative.contains("Alice"));
    assert!(g.narrative.contains("Bob"));
    assert!(g.narrative.contains("sec"));
    assert!(g.narrative.contains("press"));
}

// ---- helpers -----------------------------------------------------------

#[test]
fn resolve_scan_limit_clamps() {
    assert_eq!(resolve_scan_limit(0), DEFAULT_CONTRADICTION_LIMIT);
    assert_eq!(resolve_scan_limit(50), 50);
    assert_eq!(
        resolve_scan_limit(MAX_CONTRADICTION_LIMIT + 10),
        MAX_CONTRADICTION_LIMIT
    );
}

#[test]
fn dominant_kind_tie_breaks_to_retroactive() {
    assert_eq!(dominant_kind(&[]), DivergenceKind::RetroactiveCorrection);
}
