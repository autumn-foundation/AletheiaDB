use super::*;

fn node(n: u64) -> NodeId {
    NodeId::new(n).unwrap()
}

#[test]
fn alias_rule_accepts_plain_alias() {
    assert_eq!(alias_rule_violation(0, "alice"), None);
    assert_eq!(alias_rule_violation(0, "a1"), None);
}

#[test]
fn alias_rule_rejects_empty_alias() {
    let message = alias_rule_violation(2, "").unwrap();
    assert_eq!(message, "Operation 2: `ref` must not be empty");
}

#[test]
fn alias_rule_rejects_dollar_prefix() {
    let message = alias_rule_violation(1, "$a").unwrap();
    assert!(message.starts_with("Operation 1: `ref` \"$a\" must not start with '$'"));
}

#[test]
fn alias_rule_rejects_numeric_alias() {
    let message = alias_rule_violation(3, "42").unwrap();
    assert!(message.starts_with("Operation 3: `ref` \"42\" must not be purely numeric"));
}

#[test]
fn annihilator_ignores_local_and_non_detach_endpoints() {
    let mut deleted = HashMap::new();
    deleted.insert(7, (5, false));
    let endpoints = [ResolvedNode::Committed(node(7)), ResolvedNode::Local(0)];
    assert_eq!(first_detach_delete(1, endpoints, &deleted), None);
}

#[test]
fn annihilator_ignores_earlier_deletes() {
    let mut deleted = HashMap::new();
    deleted.insert(7, (0, true));
    let endpoints = [
        ResolvedNode::Committed(node(7)),
        ResolvedNode::Committed(node(8)),
    ];
    assert_eq!(first_detach_delete(1, endpoints, &deleted), None);
}

#[test]
fn annihilator_picks_earliest_later_detach_delete() {
    let mut deleted = HashMap::new();
    deleted.insert(7, (9, true));
    deleted.insert(8, (4, true));
    let endpoints = [
        ResolvedNode::Committed(node(7)),
        ResolvedNode::Committed(node(8)),
    ];
    assert_eq!(first_detach_delete(1, endpoints, &deleted), Some(4));
}

#[test]
fn earliest_updated_edge_picks_minimum_index() {
    let mut updated = HashMap::new();
    updated.insert(10, (node(1), node(2), 6));
    updated.insert(11, (node(3), node(1), 2));
    updated.insert(12, (node(3), node(4), 0));
    let deleted = HashMap::new();
    assert_eq!(
        earliest_updated_edge(node(1), &updated, &deleted),
        Some((11, 2))
    );
}

#[test]
fn earliest_updated_edge_skips_deleted_edges() {
    let mut updated = HashMap::new();
    updated.insert(10, (node(1), node(2), 6));
    updated.insert(11, (node(3), node(1), 2));
    let mut deleted = HashMap::new();
    deleted.insert(11, 3);
    assert_eq!(
        earliest_updated_edge(node(1), &updated, &deleted),
        Some((10, 6))
    );
    assert_eq!(earliest_updated_edge(node(9), &updated, &deleted), None);
}
