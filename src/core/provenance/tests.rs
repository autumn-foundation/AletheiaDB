use super::*;

#[test]
fn test_provenance_builder_valid_all_fields() {
    let p = Provenance::builder()
        .source("hr-system")
        .confidence(0.95)
        .note("Verified by HR sync")
        .correlation_id("batch-2026-06")
        .build()
        .unwrap();

    assert_eq!(p.source(), Some("hr-system"));
    assert_eq!(p.confidence(), Some(0.95));
    assert_eq!(p.note(), Some("Verified by HR sync"));
    assert_eq!(p.correlation_id(), Some("batch-2026-06"));
    assert!(!p.is_empty());
}

#[test]
fn test_provenance_confidence_above_one_rejected() {
    let err = Provenance::builder().confidence(1.5).build().unwrap_err();
    assert_eq!(err, ProvenanceError::InvalidConfidence { confidence: 1.5 });
}

#[test]
fn test_provenance_confidence_below_zero_rejected() {
    let err = Provenance::builder().confidence(-0.1).build().unwrap_err();
    assert_eq!(err, ProvenanceError::InvalidConfidence { confidence: -0.1 });
}

#[test]
fn test_provenance_confidence_nan_rejected() {
    let err = Provenance::builder()
        .confidence(f64::NAN)
        .build()
        .unwrap_err();
    assert!(
        matches!(err, ProvenanceError::InvalidConfidence { confidence } if confidence.is_nan())
    );
}

#[test]
fn test_provenance_confidence_boundaries_accepted() {
    assert!(Provenance::builder().confidence(0.0).build().is_ok());
    assert!(Provenance::builder().confidence(1.0).build().is_ok());
}

#[test]
fn test_provenance_empty_bundle_is_empty() {
    let p = Provenance::builder().build().unwrap();
    assert!(p.is_empty());
    assert_eq!(p.source(), None);
    assert_eq!(p.confidence(), None);
}

#[cfg(feature = "serde")]
#[test]
fn test_provenance_json_omits_absent_fields() {
    let p = Provenance::builder().source("csv-import").build().unwrap();
    let json = serde_json::to_string(&p).unwrap();
    assert!(json.contains("\"source\":\"csv-import\""));
    assert!(!json.contains("confidence"));
    assert!(!json.contains("note"));
    assert!(!json.contains("correlation_id"));
}

#[cfg(feature = "serde")]
#[test]
fn test_provenance_deserialize_valid_round_trips() {
    let json = r#"{"source":"claude-mcp","confidence":0.8}"#;
    let p: Provenance = serde_json::from_str(json).unwrap();
    assert_eq!(p.source(), Some("claude-mcp"));
    assert_eq!(p.confidence(), Some(0.8));
}

#[test]
fn test_provenance_principal_field_composes_with_source() {
    let p = Provenance::builder()
        .source("hr-system")
        .build()
        .unwrap()
        .with_principal("ingest-writer");
    assert_eq!(p.source(), Some("hr-system"));
    assert_eq!(p.principal(), Some("ingest-writer"));
    assert!(!p.is_empty());
}

#[test]
fn test_provenance_principal_only_bundle_is_not_empty() {
    let p = Provenance::builder()
        .principal("ingest-writer")
        .build()
        .unwrap();
    assert!(!p.is_empty());
    assert_eq!(p.principal(), Some("ingest-writer"));
    assert_eq!(p.source(), None);
}

#[cfg(feature = "serde")]
#[test]
fn test_provenance_principal_json_round_trip_and_omission() {
    // Absent principal is omitted from JSON entirely.
    let p = Provenance::builder().source("csv-import").build().unwrap();
    let json = serde_json::to_string(&p).unwrap();
    assert!(!json.contains("principal"));

    // Present principal round-trips; pre-#3350 JSON (no principal key)
    // still deserializes.
    let stamped = p.with_principal("alice-key");
    let json = serde_json::to_string(&stamped).unwrap();
    assert!(json.contains("\"principal\":\"alice-key\""));
    let back: Provenance = serde_json::from_str(&json).unwrap();
    assert_eq!(back.principal(), Some("alice-key"));
    let legacy: Provenance = serde_json::from_str(r#"{"source":"csv-import"}"#).unwrap();
    assert_eq!(legacy.principal(), None);
}

#[cfg(feature = "serde")]
#[test]
fn test_provenance_deserialize_rejects_invalid_confidence() {
    let json = r#"{"confidence":2.0}"#;
    let result: Result<Provenance, _> = serde_json::from_str(json);
    assert!(result.is_err());
}

// ------------------------------------------------------------------
// ProvenanceFilter (Issue #3348)
// ------------------------------------------------------------------

fn prov(source: Option<&str>, confidence: Option<f64>) -> Provenance {
    Provenance::from_parts(source.map(String::from), confidence, None, None, None).unwrap()
}

#[test]
fn filter_no_constraint_returns_none() {
    assert_eq!(
        ProvenanceFilter::validated(None, None, None, false),
        Ok(None)
    );
    // include_unattributed alone does not activate a filter.
    assert_eq!(
        ProvenanceFilter::validated(None, None, None, true),
        Ok(None)
    );
}

#[test]
fn filter_source_exact_and_any_of() {
    let f = ProvenanceFilter::validated(Some("crm".into()), None, None, false)
        .unwrap()
        .unwrap();
    assert!(f.matches(Some(&prov(Some("crm"), None))));
    assert!(!f.matches(Some(&prov(Some("hr"), None))));
    // Any-of via merged scalar + list.
    let f = ProvenanceFilter::validated(Some("crm".into()), Some(vec!["hr".into()]), None, false)
        .unwrap()
        .unwrap();
    assert!(f.matches(Some(&prov(Some("crm"), None))));
    assert!(f.matches(Some(&prov(Some("hr"), None))));
    assert!(!f.matches(Some(&prov(Some("other"), None))));
}

#[test]
fn filter_min_confidence_is_inclusive() {
    let f = ProvenanceFilter::validated(None, None, Some(0.8), false)
        .unwrap()
        .unwrap();
    assert!(f.matches(Some(&prov(None, Some(0.8)))), "== bound included");
    assert!(f.matches(Some(&prov(None, Some(0.9)))));
    assert!(!f.matches(Some(&prov(None, Some(0.79)))));
    // Missing confidence fails the constraint.
    assert!(!f.matches(Some(&prov(Some("crm"), None))));
}

#[test]
fn filter_unattributed_excluded_unless_opted_in() {
    let f = ProvenanceFilter::validated(None, None, Some(0.5), false)
        .unwrap()
        .unwrap();
    assert!(!f.matches(None), "no bundle excluded by default");
    let f = ProvenanceFilter::validated(None, None, Some(0.5), true)
        .unwrap()
        .unwrap();
    assert!(
        f.matches(None),
        "include_unattributed re-includes no-bundle"
    );
    // But a partial bundle is attributed and still fails the field.
    assert!(!f.matches(Some(&prov(Some("crm"), None))));
}

#[test]
fn filter_combined_source_and_confidence_is_and() {
    let f = ProvenanceFilter::validated(Some("crm".into()), None, Some(0.8), false)
        .unwrap()
        .unwrap();
    assert!(f.matches(Some(&prov(Some("crm"), Some(0.9)))));
    assert!(
        !f.matches(Some(&prov(Some("crm"), Some(0.5)))),
        "conf fails"
    );
    assert!(
        !f.matches(Some(&prov(Some("hr"), Some(0.9)))),
        "source fails"
    );
}

#[test]
fn filter_rejects_invalid_inputs() {
    for bad in [1.5_f64, -0.1, f64::NAN] {
        let err = ProvenanceFilter::validated(None, None, Some(bad), false).unwrap_err();
        assert_eq!(err.field(), "min_confidence");
    }
    let err = ProvenanceFilter::validated(None, Some(vec![]), None, false).unwrap_err();
    assert_eq!(err, ProvenanceFilterError::EmptySourceList);
    assert_eq!(err.field(), "provenance_sources");
}

#[test]
fn filter_source_dedup_preserves_order() {
    let f = ProvenanceFilter::validated(
        Some("crm".into()),
        Some(vec!["crm".into(), "hr".into()]),
        None,
        false,
    )
    .unwrap()
    .unwrap();
    // Duplicate "crm" merged; both still match.
    assert!(f.matches(Some(&prov(Some("crm"), None))));
    assert!(f.matches(Some(&prov(Some("hr"), None))));
}
