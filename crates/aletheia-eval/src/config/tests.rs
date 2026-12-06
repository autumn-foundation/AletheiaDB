use super::*;
use std::path::PathBuf;

fn p() -> PathBuf {
    PathBuf::from("test.toml")
}

#[test]
fn parses_full_config() {
    let text = r#"
            k = 5
            hybrid = true
            temporal_anchoring = true
            provenance_filter = true
            trusted_sources = ["curated"]
            seed = 42
        "#;
    let cfg = RetrievalConfig::from_toml_str(text, &p()).unwrap();
    assert_eq!(cfg.k, 5);
    assert!(cfg.hybrid);
    assert!(cfg.temporal_anchoring);
    assert_eq!(cfg.max_hops, 2); // default applied
    assert_eq!(cfg.trusted_sources, vec!["curated".to_string()]);
}

#[test]
fn baseline_toggles_off() {
    let text = r#"
            k = 5
            hybrid = false
            temporal_anchoring = false
            provenance_filter = false
        "#;
    let cfg = RetrievalConfig::from_toml_str(text, &p()).unwrap();
    assert!(!cfg.hybrid);
    assert!(!cfg.temporal_anchoring);
    assert!(!cfg.provenance_filter);
    assert_eq!(cfg.seed, 42); // default
}

#[test]
fn unknown_field_is_a_clear_error() {
    let text = r#"
            k = 5
            hybrid = true
            temporal_anchoring = true
            provenance_filter = true
            bogus_knob = 99
        "#;
    let err = RetrievalConfig::from_toml_str(text, &p()).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("bogus_knob"), "message was: {msg}");
}

#[test]
fn missing_required_field_is_a_clear_error() {
    // `hybrid` omitted.
    let text = r#"
            k = 5
            temporal_anchoring = true
            provenance_filter = true
        "#;
    let err = RetrievalConfig::from_toml_str(text, &p()).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("hybrid"), "message was: {msg}");
}

#[test]
fn parses_eval_manifest() {
    let text = r#"
            dataset = "dataset.json"
            full = "full.toml"
            baseline = "baseline.toml"
            [gates]
            min_temporal_accuracy_delta = 0.25
        "#;
    let cfg = EvalConfig::from_toml_str(text, &p()).unwrap();
    assert_eq!(cfg.dataset, PathBuf::from("dataset.json"));
    assert_eq!(cfg.gates.min_temporal_accuracy_delta, Some(0.25));
}
