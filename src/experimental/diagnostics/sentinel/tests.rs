use super::*;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_vector_ban_rule() {
    let mut rule = VectorBanRule::new("embedding", 0.9);
    // Banned: [1.0, 0.0]
    rule.add_banned_vector(vec![1.0, 0.0]).unwrap();

    // Case 1: Identical vector (Should Fail)
    let props1 = PropertyMapBuilder::new()
        .insert_vector("embedding", &[1.0, 0.0])
        .build();
    assert!(rule.validate(&props1).is_err());

    // Case 2: Similar vector (0.95 > 0.9) (Should Fail)
    // [0.99, 0.14] -> normalized ~ [0.99, 0.14]
    // Cosine ~ 0.99
    let props2 = PropertyMapBuilder::new()
        .insert_vector("embedding", &[0.99, 0.14])
        .build();
    assert!(rule.validate(&props2).is_err());

    // Case 3: Different vector (Orthogonal) (Should Pass)
    let props3 = PropertyMapBuilder::new()
        .insert_vector("embedding", &[0.0, 1.0])
        .build();
    assert!(rule.validate(&props3).is_ok());
}

#[test]
fn test_vector_ban_rule_capacity_limit() {
    let mut rule = VectorBanRule::new("embedding", 0.9);
    for _ in 0..1000 {
        rule.add_banned_vector(vec![1.0, 0.0]).unwrap();
    }
    // Next one should fail
    let result = rule.add_banned_vector(vec![1.0, 0.0]);
    assert!(result.is_err());
    match result.unwrap_err() {
        Error::Storage(StorageError::CapacityExceeded { limit, .. }) => {
            assert_eq!(limit, 1000);
        }
        _ => panic!("Expected CapacityExceeded error"),
    }
}

#[test]
fn test_vector_ban_rule_nan_handling() {
    let mut rule = VectorBanRule::new("embedding", 0.9);
    rule.add_banned_vector(vec![1.0, 0.0]).unwrap();

    // Vector with NaN
    let props = PropertyMapBuilder::new()
        .insert_vector("embedding", &[f32::NAN, 0.0])
        .build();

    let result = rule.validate(&props);
    assert!(result.is_err());
    assert!(format!("{}", result.unwrap_err()).contains("non-finite"));
}

#[test]
fn test_numeric_range_nan_handling() {
    let rule = NumericRangeRule::new("age").min(18.0);
    let props = PropertyMapBuilder::new().insert("age", f64::NAN).build();

    let result = rule.validate(&props);
    assert!(result.is_err());
    assert!(format!("{}", result.unwrap_err()).contains("not finite"));
}

#[test]
fn test_numeric_range_error_privacy() {
    let rule = NumericRangeRule::new("salary").max(50000.0);
    let props = PropertyMapBuilder::new().insert("salary", 100000.0).build();

    let result = rule.validate(&props);
    assert!(result.is_err());
    let msg = format!("{}", result.unwrap_err());
    assert!(msg.contains("greater than maximum 50000"));
    assert!(
        !msg.contains("100000"),
        "Sensitive value leaked in error message"
    );
}

#[test]
fn test_sentinel_integration() {
    let mut sentinel = Sentinel::new();

    // Rule 1: Ban toxic vectors
    let mut ban_rule = VectorBanRule::new("embedding", 0.8);
    ban_rule.add_banned_vector(vec![1.0, 0.0]).unwrap();
    sentinel.add_rule(Box::new(ban_rule));

    // Rule 2: Age must be >= 18
    let range_rule = NumericRangeRule::new("age").min(18.0);
    sentinel.add_rule(Box::new(range_rule));

    // Valid Insert
    let valid = PropertyMapBuilder::new()
        .insert_vector("embedding", &[0.0, 1.0])
        .insert("age", 25)
        .build();
    assert!(sentinel.validate(&valid).is_ok());

    // Invalid: Toxic
    let toxic = PropertyMapBuilder::new()
        .insert_vector("embedding", &[0.9, 0.1]) // High similarity to [1,0]
        .insert("age", 25)
        .build();
    assert!(sentinel.validate(&toxic).is_err());

    // Invalid: Underage
    let underage = PropertyMapBuilder::new()
        .insert_vector("embedding", &[0.0, 1.0])
        .insert("age", 16)
        .build();
    let res = sentinel.validate(&underage);
    assert!(res.is_err());
    assert!(format!("{}", res.unwrap_err()).contains("less than minimum"));
}
