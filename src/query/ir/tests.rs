use super::*;

#[test]
fn test_traversal_depth_constructors() {
    assert_eq!(TraversalDepth::one(), TraversalDepth::Exact(1));
    assert_eq!(TraversalDepth::hops(3), TraversalDepth::Exact(3));
    assert_eq!(TraversalDepth::up_to(5), TraversalDepth::Max(5));
    assert_eq!(
        TraversalDepth::between(2, 4),
        TraversalDepth::Range { min: 2, max: 4 }
    );
}

#[test]
fn test_traversal_depth_max_depth() {
    assert_eq!(TraversalDepth::Exact(3).max_depth(), Some(3));
    assert_eq!(TraversalDepth::Max(5).max_depth(), Some(5));
    assert_eq!(
        TraversalDepth::Range { min: 1, max: 10 }.max_depth(),
        Some(10)
    );
    assert_eq!(TraversalDepth::Variable.max_depth(), None);
}

#[test]
fn test_predicate_constructors() {
    let eq = Predicate::eq("name", "Alice");
    assert!(matches!(eq, Predicate::Eq { .. }));

    let gt = Predicate::gt("age", 18);
    assert!(matches!(gt, Predicate::Gt { .. }));

    let exists = Predicate::exists("email");
    assert!(matches!(exists, Predicate::Exists(_)));
}

#[test]
fn test_predicate_and() {
    let p1 = Predicate::eq("a", 1);
    let p2 = Predicate::eq("b", 2);
    let combined = p1.and(p2);

    assert!(matches!(combined, Predicate::And(_)));
}

#[test]
fn test_predicate_and_identity() {
    let p = Predicate::eq("a", 1);

    // True is identity for AND
    let result = p.clone().and(Predicate::True);
    assert!(matches!(result, Predicate::Eq { .. }));

    // False absorbs AND
    let result = p.and(Predicate::False);
    assert!(matches!(result, Predicate::False));
}

#[test]
fn test_predicate_or_identity() {
    let p = Predicate::eq("a", 1);

    // False is identity for OR
    let result = p.clone().or(Predicate::False);
    assert!(matches!(result, Predicate::Eq { .. }));

    // True absorbs OR
    let result = p.or(Predicate::True);
    assert!(matches!(result, Predicate::True));
}

#[test]
fn test_predicate_not() {
    let p = Predicate::eq("a", 1);
    let negated = !p;
    assert!(matches!(negated, Predicate::Not(_)));

    // Double negation
    let double = !negated;
    assert!(matches!(double, Predicate::Eq { .. }));
}

#[test]
fn test_predicate_value_conversions() {
    let v: PredicateValue = true.into();
    assert_eq!(v, PredicateValue::Bool(true));

    let v: PredicateValue = 42i64.into();
    assert_eq!(v, PredicateValue::Int(42));

    let v: PredicateValue = 1.23f64.into();
    assert_eq!(v, PredicateValue::Float(1.23));

    let v: PredicateValue = "hello".into();
    assert_eq!(v, PredicateValue::String("hello".to_string()));
}
