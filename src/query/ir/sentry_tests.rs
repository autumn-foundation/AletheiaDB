use super::*;

#[test]
fn test_predicate_not_identities() {
    // 🛡️ Sentry Test: Verify boolean identities for negation.
    // !True = False, !False = True.
    // This targets mutants that might break the boolean logic in `not()`.

    let not_true = !Predicate::True;
    assert!(
        matches!(not_true, Predicate::False),
        "!True should be False, got {:?}",
        not_true
    );

    let not_false = !Predicate::False;
    assert!(
        matches!(not_false, Predicate::True),
        "!False should be True, got {:?}",
        not_false
    );
}

#[test]
fn test_predicate_double_negation_complex() {
    // 🛡️ Sentry Test: Verify double negation simplification for nested predicates.
    // !!(A AND B) -> (A AND B).
    // The implementation recursively unwraps Not(Not(X)) -> X.

    let inner = Predicate::And(vec![Predicate::eq("a", 1), Predicate::eq("b", 2)]);

    let not_inner = !inner.clone();
    assert!(matches!(not_inner, Predicate::Not(_)));

    let double_not = !not_inner;

    // Predicate derives PartialEq, so direct comparison works
    assert_eq!(double_not, inner);
}
