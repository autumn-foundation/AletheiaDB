use super::*;
use std::path::PathBuf;

#[test]
fn parses_minimal_dataset() {
    let text = r#"
        {
          "version": "1.0.0",
          "name": "demo",
          "license": "CC0-1.0",
          "entities": [
            {"key": "acme", "label": "Company", "text": "Acme",
             "properties": {"ceo": "Alice"}, "source": "curated"}
          ],
          "questions": [
            {"id": "q1", "text": "Who runs Acme?", "gold_evidence": ["acme"]}
          ]
        }
        "#;
    let ds = Dataset::from_json_str(text, &PathBuf::from("d.json")).unwrap();
    assert_eq!(ds.name, "demo");
    assert_eq!(ds.entities.len(), 1);
    assert_eq!(ds.num_temporal_questions(), 0);
    assert_eq!(
        ds.entities[0].properties.get("ceo"),
        Some(&ScalarValue::Str("Alice".to_string()))
    );
}

#[test]
fn unknown_field_rejected() {
    let text = r#"
        {
          "version": "1", "name": "d", "license": "CC0-1.0",
          "entities": [], "questions": [],
          "surprise": true
        }
        "#;
    let err = Dataset::from_json_str(text, &PathBuf::from("d.json")).unwrap_err();
    assert!(err.to_string().contains("surprise") || err.to_string().contains("unknown"));
}

#[test]
fn scalar_answer_strings() {
    assert_eq!(ScalarValue::Int(3).as_answer_string(), "3");
    assert_eq!(ScalarValue::Str("x".into()).as_answer_string(), "x");
    assert_eq!(ScalarValue::Bool(true).as_answer_string(), "true");
}
