use super::*;
use crate::storage::sharding::config::ShardDefinition;

fn test_config() -> ShardConfig {
    ShardConfig::new(vec![
        ShardDefinition::new(0, "shard0:9000", vec!["Person", "User", "Account"]),
        ShardDefinition::new(1, "shard1:9000", vec!["Place", "Location", "Address"]),
        ShardDefinition::new(2, "shard2:9000", vec!["Event", "Transaction", "Activity"]),
    ])
}

#[test]
fn test_router_creation() {
    let config = test_config();
    let router = ShardRouter::new(config);

    assert!(router.has_explicit_assignment("Person"));
    assert!(router.has_explicit_assignment("Place"));
    assert!(!router.has_explicit_assignment("Unknown"));
}

#[test]
fn test_route_node() {
    let router = ShardRouter::new(test_config());

    // Explicit assignments
    assert_eq!(router.route_node("Person").as_u16(), 0);
    assert_eq!(router.route_node("User").as_u16(), 0);
    assert_eq!(router.route_node("Place").as_u16(), 1);
    assert_eq!(router.route_node("Event").as_u16(), 2);

    // Unknown label falls back to default
    assert_eq!(router.route_node("Unknown").as_u16(), 0);
}

#[test]
fn test_route_node_by_id() {
    let router = ShardRouter::new(test_config());
    let node_id = NodeId::new(100).unwrap();

    assert_eq!(router.route_node_by_id(node_id, Some("Person")).as_u16(), 0);
    assert_eq!(router.route_node_by_id(node_id, Some("Place")).as_u16(), 1);
    assert_eq!(router.route_node_by_id(node_id, None).as_u16(), 0); // Default
}

#[test]
fn test_route_traversal_single_shard() {
    let router = ShardRouter::new(test_config());

    // Traversal within same shard
    let plan = router.route_traversal("Person", &["User", "Account"]);
    assert!(!plan.is_distributed);
    assert_eq!(plan.start_shard.as_u16(), 0);
    assert_eq!(plan.involved_shards.len(), 1);
}

#[test]
fn test_route_traversal_cross_shard() {
    let router = ShardRouter::new(test_config());

    // Traversal crossing shards
    let plan = router.route_traversal("Person", &["Place", "Event"]);
    assert!(plan.is_distributed);
    assert_eq!(plan.involved_shards.len(), 3);
    assert!(plan.estimated_cost > 1.0); // Cross-shard has higher cost
}

#[test]
fn test_route_traversal_empty_targets() {
    let router = ShardRouter::new(test_config());

    // Empty target labels means we might traverse anywhere
    let plan = router.route_traversal("Person", &[]);
    assert!(plan.is_distributed);
    assert_eq!(plan.involved_shards.len(), 3); // All shards
}

#[test]
fn test_plan_multi_hop() {
    let router = ShardRouter::new(test_config());

    // Multi-hop within same shard
    let plan = router.plan_multi_hop("Person", &["KNOWS", "KNOWS"], Some(&["User", "Account"]));
    assert_eq!(plan.steps.len(), 2);
    assert!(!plan.is_distributed);

    // Multi-hop crossing shards
    let plan = router.plan_multi_hop(
        "Person",
        &["VISITED", "OCCURRED_AT"],
        Some(&["Place", "Event"]),
    );
    assert_eq!(plan.steps.len(), 2);
    assert!(plan.is_distributed);
    assert!(plan.estimated_cost > 4.0); // Higher due to cross-shard
}

#[test]
fn test_plan_multi_hop_unknown_targets() {
    let router = ShardRouter::new(test_config());

    // Unknown targets means potentially cross-shard
    let plan = router.plan_multi_hop("Person", &["KNOWS", "VISITED"], None);
    assert_eq!(plan.steps.len(), 2);
    // All steps may cross shard when targets are unknown
    for step in &plan.steps {
        assert!(step.may_cross_shard);
    }
}

#[test]
fn test_route_edge_write() {
    let router = ShardRouter::new(test_config());

    // Same-shard edge
    let (src, tgt, cross) = router.route_edge_write("Person", "User");
    assert_eq!(src.as_u16(), 0);
    assert_eq!(tgt.as_u16(), 0);
    assert!(!cross);

    // Cross-shard edge
    let (src, tgt, cross) = router.route_edge_write("Person", "Place");
    assert_eq!(src.as_u16(), 0);
    assert_eq!(tgt.as_u16(), 1);
    assert!(cross);
}

#[test]
fn test_shards_for_label() {
    let router = ShardRouter::new(test_config());

    let shards = router.shards_for_label("Person");
    assert_eq!(shards.len(), 1);
    assert_eq!(shards[0].as_u16(), 0);

    let shards = router.shards_for_label("Unknown");
    assert_eq!(shards.len(), 1);
    assert_eq!(shards[0].as_u16(), 0); // Default shard
}

#[test]
fn test_traversal_step() {
    let step = TraversalStep::new(ShardId::new(1).unwrap(), vec!["KNOWS".to_string()], false);

    assert_eq!(step.shard_id.as_u16(), 1);
    assert_eq!(step.edge_labels, vec!["KNOWS"]);
    assert!(!step.may_cross_shard);
}

#[test]
fn test_traversal_plan_operations() {
    let shard0 = ShardId::new(0).unwrap();
    let shard1 = ShardId::new(1).unwrap();

    let mut plan = TraversalPlan::single_shard(shard0);
    assert!(!plan.is_distributed);
    assert_eq!(plan.involved_shards.len(), 1);

    plan.add_step(TraversalStep::new(shard0, vec!["KNOWS".to_string()], false));
    assert!(!plan.is_distributed);

    plan.add_step(TraversalStep::new(
        shard1,
        vec!["VISITED".to_string()],
        true,
    ));
    assert!(plan.is_distributed);
    assert_eq!(plan.involved_shards.len(), 2);
}

#[test]
fn test_assigned_labels() {
    let router = ShardRouter::new(test_config());
    let labels = router.assigned_labels();

    assert!(labels.contains(&&"Person".to_string()));
    assert!(labels.contains(&&"Place".to_string()));
    assert!(labels.contains(&&"Event".to_string()));
    assert_eq!(labels.len(), 9); // All labels from config
}

#[test]
fn test_router_default_shard() {
    let router = ShardRouter::new(test_config());
    assert_eq!(router.default_shard().as_u16(), 0);
}

#[test]
fn test_router_config_access() {
    let config = test_config();
    let router = ShardRouter::new(config.clone());
    assert_eq!(router.config().num_shards(), 3);
}
