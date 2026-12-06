use super::*;

#[test]
fn test_default_rules_exist() {
    let rules = default_rules();
    assert!(!rules.is_empty());

    // Check rule names
    let names: Vec<&str> = rules.iter().map(|r| r.name()).collect();
    assert!(names.contains(&"predicate-pushdown"));
    assert!(names.contains(&"filter-scan-fusion"));
    assert!(names.contains(&"limit-pushdown"));
    assert!(names.contains(&"operation-reordering"));
}
