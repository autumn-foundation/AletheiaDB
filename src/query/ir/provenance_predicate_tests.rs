use super::*;
use crate::core::provenance::{Provenance, ProvenanceFilter};

fn prov(source: Option<&str>, confidence: Option<f64>, reason: Option<&str>) -> Provenance {
    Provenance::from_parts(
        source.map(String::from),
        confidence,
        reason.map(String::from),
        None,
        None,
    )
    .unwrap()
}

#[test]
fn is_null_selects_no_bundle_only() {
    let is_null = ProvenancePredicate::IsNull { negated: false };
    let is_not_null = ProvenancePredicate::IsNull { negated: true };
    assert!(is_null.evaluate(None));
    assert!(!is_null.evaluate(Some(&prov(Some("crm"), None, None))));
    assert!(!is_not_null.evaluate(None));
    assert!(is_not_null.evaluate(Some(&prov(Some("crm"), None, None))));
}

#[test]
fn absent_provenance_fails_every_accessor() {
    let cases = [
        ProvenancePredicate::Accessor {
            field: ProvenanceField::Confidence,
            op: ProvenanceCmp::Ge,
            operand: ProvenanceOperand::Num(0.5),
        },
        ProvenancePredicate::Accessor {
            field: ProvenanceField::Confidence,
            op: ProvenanceCmp::Lt,
            operand: ProvenanceOperand::Num(0.5),
        },
        ProvenancePredicate::Accessor {
            field: ProvenanceField::Source,
            op: ProvenanceCmp::Ne,
            operand: ProvenanceOperand::Str("x".into()),
        },
    ];
    for c in cases {
        assert!(!c.evaluate(None), "absent bundle must fail {c:?}");
    }
}

#[test]
fn confidence_operators() {
    let p = prov(None, Some(0.8), None);
    let mk = |op| ProvenancePredicate::Accessor {
        field: ProvenanceField::Confidence,
        op,
        operand: ProvenanceOperand::Num(0.8),
    };
    assert!(mk(ProvenanceCmp::Ge).evaluate(Some(&p)));
    assert!(mk(ProvenanceCmp::Le).evaluate(Some(&p)));
    assert!(mk(ProvenanceCmp::Eq).evaluate(Some(&p)));
    assert!(!mk(ProvenanceCmp::Gt).evaluate(Some(&p)));
    assert!(!mk(ProvenanceCmp::Lt).evaluate(Some(&p)));
    assert!(!mk(ProvenanceCmp::Ne).evaluate(Some(&p)));
}

/// The foldable `Filter` arm and the shared `ProvenanceFilter::matches` must
/// agree exactly on every bundle shape (AC3 parity).
#[test]
fn filter_arm_matches_core_provenance_filter() {
    let filter = ProvenanceFilter::validated(Some("hr".into()), None, Some(0.9), false)
        .unwrap()
        .unwrap();
    let pred = ProvenancePredicate::Filter(filter.clone());
    let bundles = [
        None,
        Some(prov(Some("hr"), Some(0.95), None)),
        Some(prov(Some("hr"), Some(0.5), None)),
        Some(prov(Some("crm"), Some(0.95), None)),
        Some(prov(None, Some(0.95), None)),
        Some(prov(Some("hr"), None, None)),
    ];
    for b in &bundles {
        assert_eq!(
            pred.evaluate(b.as_ref()),
            filter.matches(b.as_ref()),
            "Filter arm must equal ProvenanceFilter::matches for {b:?}"
        );
    }
}

/// The general `Accessor` arm for the foldable positive shapes must equal
/// the equivalent `ProvenanceFilter::matches` result (source exact match,
/// inclusive min-confidence).
#[test]
fn accessor_arm_parity_with_filter_on_foldable_shapes() {
    // confidence(x) >= 0.9  ==  min_confidence 0.9
    let acc = ProvenancePredicate::Accessor {
        field: ProvenanceField::Confidence,
        op: ProvenanceCmp::Ge,
        operand: ProvenanceOperand::Num(0.9),
    };
    let filter = ProvenanceFilter::validated(None, None, Some(0.9), false)
        .unwrap()
        .unwrap();
    for b in [
        None,
        Some(prov(None, Some(0.95), None)),
        Some(prov(None, Some(0.9), None)),
        Some(prov(None, Some(0.5), None)),
        Some(prov(Some("crm"), None, None)),
    ] {
        assert_eq!(
            acc.evaluate(b.as_ref()),
            filter.matches(b.as_ref()),
            "{b:?}"
        );
    }

    // source(x) = 'crm'  ==  sources [crm]
    let acc = ProvenancePredicate::Accessor {
        field: ProvenanceField::Source,
        op: ProvenanceCmp::Eq,
        operand: ProvenanceOperand::Str("crm".into()),
    };
    let filter = ProvenanceFilter::validated(Some("crm".into()), None, None, false)
        .unwrap()
        .unwrap();
    for b in [
        None,
        Some(prov(Some("crm"), None, None)),
        Some(prov(Some("hr"), None, None)),
    ] {
        assert_eq!(
            acc.evaluate(b.as_ref()),
            filter.matches(b.as_ref()),
            "{b:?}"
        );
    }
}
