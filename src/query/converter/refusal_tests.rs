//! AQL the converter refuses after a successful parse, and the lowering
//! cases that only differ in operand order or literal kind.

use super::*;

const OVER: &str = "OVER VALID_TIME FROM '2024-01-01T00:00:00Z' TO '2024-02-01T00:00:00Z'";

fn refusal(aql: &str) -> String {
    match parse_query(aql) {
        Ok(q) => panic!("`{aql}` should be refused, got {q:?}"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn temporal_align_refuses_patterns_it_cannot_pair() {
    for (aql, fragment) in [
        (
            format!("MATCH (a)-[:R]->(b) ALIGN EVENTS DRIVER c {OVER} RETURN a.x"),
            "driver variable 'c' is not a bound participant",
        ),
        (
            format!("MATCH (a)-[:R]->(b)-[:R]->(c) ALIGN OVERLAP {OVER} RETURN a.x"),
            "",
        ),
        (
            format!("MATCH (a)-[:R*1..2]->(b) ALIGN OVERLAP {OVER} RETURN a.x"),
            "",
        ),
        (
            format!("MATCH (a)-[:R]->() ALIGN OVERLAP {OVER} RETURN a.x"),
            "every node in a temporal-join pattern must be named",
        ),
    ] {
        let msg = refusal(&aql);
        assert!(
            msg.contains(fragment),
            "`{aql}`: expected `{fragment}` in `{msg}`"
        );
    }
}

#[test]
fn window_errors_explain_the_bad_range() {
    let msg = refusal(
        "MATCH (p:Product) WINDOW 1 month OVER VALID_TIME \
         FROM '2024-03-01T00:00:00Z' TO '2024-01-01T00:00:00Z' RETURN AVG(p.price) AS a",
    );
    assert!(msg.contains("strictly after the start"), "{msg}");

    let msg = refusal(
        "MATCH (p:Product) WINDOW 1 month OVER VALID_TIME \
         FROM 'yesterday' TO '2024-01-01T00:00:00Z' RETURN AVG(p.price) AS a",
    );
    assert!(
        msg.contains("could not parse timestamp 'yesterday'"),
        "{msg}"
    );

    let msg = refusal(
        "MATCH (p:Product) WINDOW 0 month OVER VALID_TIME \
         FROM '2024-01-01T00:00:00Z' TO '2024-03-01T00:00:00Z' RETURN AVG(p.price) AS a",
    );
    assert!(
        msg.contains("window size must be a positive integer, got 0"),
        "{msg}"
    );
}

#[test]
fn provenance_comparisons_refuse_unusable_operands() {
    for (aql, fragment) in [
        (
            "MATCH (n) WHERE confidence(n) = confidence(n) RETURN n",
            "comparing two provenance accessors",
        ),
        (
            "MATCH (n) WHERE confidence(n) >= true RETURN n",
            "string or number",
        ),
        (
            "MATCH (n) RETURN n ORDER BY confidence(n.x)",
            "requires exactly one bound variable argument",
        ),
    ] {
        let msg = refusal(aql);
        assert!(
            msg.contains(fragment),
            "`{aql}`: expected `{fragment}` in `{msg}`"
        );
    }
}

#[test]
fn every_flipped_provenance_comparison_matches_its_accessor_first_form() {
    for (value_first, accessor_first) in [
        ("0.5 < confidence(n)", "confidence(n) > 0.5"),
        ("0.5 <= confidence(n)", "confidence(n) >= 0.5"),
        ("0.5 > confidence(n)", "confidence(n) < 0.5"),
        ("0.5 >= confidence(n)", "confidence(n) <= 0.5"),
        ("0.5 = confidence(n)", "confidence(n) = 0.5"),
        ("0.5 <> confidence(n)", "confidence(n) <> 0.5"),
    ] {
        let a = parse_query(&format!("MATCH (n) WHERE {value_first} RETURN n")).unwrap();
        let b = parse_query(&format!("MATCH (n) WHERE {accessor_first} RETURN n")).unwrap();
        assert_eq!(format!("{a:?}"), format!("{b:?}"), "{value_first}");
    }
}

#[test]
fn string_provenance_operands_and_suffix_predicates_lower() {
    // Equality on source(x) is a source filter; other operators compare.
    let q = parse_query("MATCH (n) WHERE source(n) = 'sensor' RETURN n").unwrap();
    assert!(
        format!("{q:?}").contains("sources: Some([\"sensor\"])"),
        "{q:?}"
    );
    let q = parse_query("MATCH (n) WHERE source(n) <> 'sensor' RETURN n").unwrap();
    assert!(format!("{q:?}").contains("Str(\"sensor\")"), "{q:?}");

    let q = parse_query("MATCH (n) WHERE n.name ENDS WITH 'son' RETURN n").unwrap();
    assert!(format!("{q:?}").contains("EndsWith"), "{q:?}");

    let q = parse_query("MATCH (n) WHERE n.gone = null RETURN n").unwrap();
    assert!(format!("{q:?}").contains("Null"), "{q:?}");
}

#[test]
fn order_by_timestamp_and_provenance_use_their_sort_keys() {
    let q = parse_query("MATCH (n) RETURN n ORDER BY timestamp DESC").unwrap();
    assert!(format!("{q:?}").contains("Timestamp"), "{q:?}");
    let q = parse_query("MATCH (n) RETURN n ORDER BY confidence(n) DESC").unwrap();
    assert!(format!("{q:?}").contains("Provenance(Confidence)"), "{q:?}");
}
