use super::*;
use crate::dataset::Dataset;
use std::path::Path;

/// One company, two disjoint CEO eras closed by retraction:
/// Alice [2015, 2020), Carol [2020, ∞). Used to prove citation validity
/// discriminates a supporting version from a non-supporting one.
fn indexed_two_era() -> (AletheiaDB, IndexedGraph) {
    let json = r#"
        {
          "version": "0.0.1-test",
          "name": "two_era",
          "license": "CC0-1.0",
          "entities": [
            {"key": "acme_t1", "label": "Tenure", "text": "leadership record",
             "properties": {"company": "Acme", "ceo": "Alice"},
             "source": "curated", "valid_from": "2015-01-01", "retract_at": "2020-01-01"},
            {"key": "acme_t2", "label": "Tenure", "text": "leadership record",
             "properties": {"company": "Acme", "ceo": "Carol"},
             "source": "curated", "valid_from": "2020-01-01"}
          ],
          "questions": []
        }
        "#;
    let ds = Dataset::from_json_str(json, Path::new("two_era.json")).unwrap();
    index_dataset(&ds, 42).unwrap()
}

#[test]
fn citation_supports_answer_discriminates_valid_from_invalid() {
    let (db, graph) = indexed_two_era();
    let t1 = graph.node("acme_t1").expect("t1 indexed");
    let now = time::now();
    let y2017 = parse_anchor("2017-06-01").unwrap();
    let y2021 = parse_anchor("2021-06-01").unwrap();

    // VALID: at 2017 the t1 version carries ceo=Alice → supports "Alice".
    assert!(
        citation_supports_answer(&db, t1, Some(y2017), now, "ceo", "Alice"),
        "citation anchored inside t1's era must support its CEO"
    );

    // INVALID (value != gold): same node/coordinate, different expected answer.
    assert!(
        !citation_supports_answer(&db, t1, Some(y2017), now, "ceo", "Carol"),
        "a citation whose reconstructed value != gold answer must be invalid"
    );

    // INVALID (retracted-away era): at 2021 t1's valid interval is closed, so
    // reconstruction finds no supporting version.
    assert!(
        !citation_supports_answer(&db, t1, Some(y2021), now, "ceo", "Alice"),
        "a citation to a retracted-away version must be invalid"
    );

    // INVALID (non-existent node): a node id that was never created cannot
    // reconstruct to any version.
    let ghost = NodeId::new(9_999_999).expect("in-range id");
    assert!(
        !citation_supports_answer(&db, ghost, Some(y2017), now, "ceo", "Alice"),
        "a citation to a non-existent node must be invalid"
    );
}
