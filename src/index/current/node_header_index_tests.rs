use super::tests::create_test_node;
use super::*;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;

#[test]
fn test_insert_node_creates_header() {
    let indexes = CurrentIndexes::new();
    indexes.insert_node(create_test_node(1, "Person"));

    let header = indexes.get_node_header(NodeId::new(1).unwrap());
    assert!(
        header.is_some(),
        "inserting a node should create its header"
    );

    let h = header.unwrap();
    assert_eq!(h.id, NodeId::new(1).unwrap());
    let person_label = GLOBAL_INTERNER.intern("Person").unwrap();
    assert_eq!(h.label, person_label);
}

#[test]
fn test_remove_node_removes_header() {
    let indexes = CurrentIndexes::new();
    indexes.insert_node(create_test_node(2, "Person"));
    assert!(indexes.get_node_header(NodeId::new(2).unwrap()).is_some());

    indexes.remove_node(NodeId::new(2).unwrap());
    assert!(
        indexes.get_node_header(NodeId::new(2).unwrap()).is_none(),
        "removing a node must also remove its header"
    );
}

#[test]
fn test_get_node_header_nonexistent() {
    let indexes = CurrentIndexes::new();
    assert!(indexes.get_node_header(NodeId::new(999).unwrap()).is_none());
}

#[test]
fn test_filter_nodes_by_label_matches() {
    let indexes = CurrentIndexes::new();
    indexes.insert_node(create_test_node(1, "Person"));
    indexes.insert_node(create_test_node(2, "Person"));
    indexes.insert_node(create_test_node(3, "Company"));

    let person_label = GLOBAL_INTERNER.intern("Person").unwrap();
    let mut ids: Vec<_> = indexes.filter_nodes_by_label(person_label).collect();
    ids.sort();

    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], NodeId::new(1).unwrap());
    assert_eq!(ids[1], NodeId::new(2).unwrap());
}

#[test]
fn test_filter_nodes_by_label_no_match() {
    let indexes = CurrentIndexes::new();
    indexes.insert_node(create_test_node(1, "Person"));

    let company_label = GLOBAL_INTERNER.intern("Company").unwrap();
    assert_eq!(indexes.filter_nodes_by_label(company_label).count(), 0);
}

#[test]
fn test_filter_nodes_by_label_all_match() {
    let indexes = CurrentIndexes::new();
    for i in 1u64..=5 {
        indexes.insert_node(create_test_node(i, "Event"));
    }

    let event_label = GLOBAL_INTERNER.intern("Event").unwrap();
    assert_eq!(indexes.filter_nodes_by_label(event_label).count(), 5);
}

#[test]
fn test_filter_nodes_by_label_empty_index() {
    let indexes = CurrentIndexes::new();
    let label = GLOBAL_INTERNER.intern("Anything").unwrap();
    assert_eq!(indexes.filter_nodes_by_label(label).count(), 0);
}

#[test]
fn test_nodes_by_label_returns_only_matching_full_nodes() {
    let indexes = CurrentIndexes::new();
    indexes.insert_node(create_test_node(1, "Person"));
    indexes.insert_node(create_test_node(2, "Company"));
    indexes.insert_node(create_test_node(3, "Person"));

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let mut ids: Vec<_> = indexes
        .nodes_by_label(label)
        .into_iter()
        .map(|n| n.id)
        .collect();
    ids.sort();
    assert_eq!(ids, vec![NodeId::new(1).unwrap(), NodeId::new(3).unwrap()]);
}

#[test]
fn test_nodes_by_label_skips_node_missing_from_node_map() {
    // A header can outlive its node for a moment (remove_node removes the
    // node first). The scan must skip it, not fail.
    let indexes = CurrentIndexes::new();
    indexes.insert_node(create_test_node(1, "Person"));
    indexes.nodes.remove(&NodeId::new(1).unwrap());

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    assert_eq!(indexes.filter_nodes_by_label(label).count(), 1);
    assert!(indexes.nodes_by_label(label).is_empty());
}

#[test]
fn test_nodes_by_label_skips_stale_header_label() {
    // The node map is the source of truth. A stale label must not match.
    let indexes = CurrentIndexes::new();
    indexes.insert_node(create_test_node(1, "Person"));
    let user = GLOBAL_INTERNER.intern("User").unwrap();
    indexes
        .nodes
        .get_mut(&NodeId::new(1).unwrap())
        .unwrap()
        .label = user;

    let person = GLOBAL_INTERNER.intern("Person").unwrap();
    assert_eq!(indexes.filter_nodes_by_label(person).count(), 1);
    assert!(indexes.nodes_by_label(person).is_empty());
}

#[test]
fn test_node_ids_by_label_reads_only_the_label_set() {
    // Node 2 is in the node map but not in a label set. A lookup that walks
    // the node map finds it. A lookup that reads the label index does not
    // (Issue #4112).
    let indexes = CurrentIndexes::new();
    indexes.insert_node(create_test_node(1, "Person"));
    let unindexed = create_test_node(2, "Person");
    indexes.nodes.insert(unindexed.id, unindexed);

    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    assert_eq!(
        indexes.node_ids_by_label(label),
        vec![NodeId::new(1).unwrap()]
    );
}

#[test]
fn test_node_ids_by_label_skips_stale_ids() {
    // The label set still holds both ids: node 1 is gone from the node map,
    // and node 2 has a new label there.
    let indexes = CurrentIndexes::new();
    for id in 1..=3 {
        indexes.insert_node(create_test_node(id, "Person"));
    }
    let user = GLOBAL_INTERNER.intern("User").unwrap();
    indexes.nodes.remove(&NodeId::new(1).unwrap());
    indexes
        .nodes
        .get_mut(&NodeId::new(2).unwrap())
        .unwrap()
        .label = user;

    let person = GLOBAL_INTERNER.intern("Person").unwrap();
    assert_eq!(indexes.filter_nodes_by_label(person).count(), 3);
    assert_eq!(
        indexes.node_ids_by_label(person),
        vec![NodeId::new(3).unwrap()]
    );
}

#[test]
fn test_node_ids_by_label_property_scan() {
    let indexes = CurrentIndexes::new();
    let label = GLOBAL_INTERNER.intern("Sensor").unwrap();
    let key = GLOBAL_INTERNER.intern("temp").unwrap();
    for (id, label_name, temp) in [
        (1u64, "Sensor", 98.6),
        (2, "Sensor", 37.0),
        (3, "Other", 98.6),
    ] {
        let mut node = create_test_node(id, label_name);
        node.properties = PropertyMapBuilder::new().insert("temp", temp).build();
        indexes.insert_node(node);
    }

    let ids = indexes.node_ids_by_label_property_scan(label, key, &PropertyValue::Float(98.6));
    assert_eq!(ids, vec![NodeId::new(1).unwrap()]);
}

#[test]
fn test_label_index_follows_relabel_and_remove() {
    let indexes = CurrentIndexes::new();
    let person = GLOBAL_INTERNER.intern("Person").unwrap();
    let user = GLOBAL_INTERNER.intern("User").unwrap();
    let id = NodeId::new(7).unwrap();

    indexes.insert_node(create_test_node(7, "Person"));
    // Replace with a new label (same id).
    indexes.insert_node(create_test_node(7, "User"));
    assert_eq!(indexes.filter_nodes_by_label(person).count(), 0);
    assert_eq!(
        indexes.filter_nodes_by_label(user).collect::<Vec<_>>(),
        vec![id]
    );

    indexes.remove_node(id);
    assert_eq!(indexes.filter_nodes_by_label(user).count(), 0);
    assert!(indexes.nodes_by_label(user).is_empty());
}

#[test]
fn test_label_index_with_node_mut_relabel_and_noop() {
    let indexes = CurrentIndexes::new();
    let person = GLOBAL_INTERNER.intern("Person").unwrap();
    let user = GLOBAL_INTERNER.intern("User").unwrap();
    let id = NodeId::new(5).unwrap();
    indexes.insert_node(create_test_node(5, "Person"));

    indexes.with_node_mut(id, |_| {});
    assert_eq!(indexes.filter_nodes_by_label(person).count(), 1);

    indexes.with_node_mut(id, |n| n.label = user);
    assert_eq!(indexes.filter_nodes_by_label(person).count(), 0);
    assert_eq!(
        indexes.filter_nodes_by_label(user).collect::<Vec<_>>(),
        vec![id]
    );
}

#[test]
fn test_label_index_same_label_reinsert_and_reuse_after_remove() {
    let indexes = CurrentIndexes::new();
    let label = GLOBAL_INTERNER.intern("Person").unwrap();
    let id = NodeId::new(8).unwrap();
    indexes.insert_node(create_test_node(8, "Person"));
    indexes.insert_node(create_test_node(8, "Person"));
    assert_eq!(indexes.filter_nodes_by_label(label).count(), 1);

    indexes.remove_node(id);
    assert_eq!(indexes.filter_nodes_by_label(label).count(), 0);
    indexes.insert_node(create_test_node(8, "Person"));
    assert_eq!(indexes.nodes_by_label(label).len(), 1);
}

#[test]
fn test_label_index_relabel_never_hides_node_under_concurrency() {
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    const N: u64 = 2_000;
    let idx = Arc::new(CurrentIndexes::new());
    for i in 1..=N {
        idx.insert_node(create_test_node(i, "LblRaceA"));
    }
    let a = GLOBAL_INTERNER.intern("LblRaceA").unwrap();
    let b = GLOBAL_INTERNER.intern("LblRaceB").unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let writer = {
        let (idx, done) = (Arc::clone(&idx), Arc::clone(&done));
        std::thread::spawn(move || {
            for i in 1..=N {
                idx.insert_node(create_test_node(i, "LblRaceB"));
            }
            done.store(true, Ordering::Release);
        })
    };
    // The writer only moves nodes A to B, and adds to B before it removes
    // from A. Read A first, then B. A node that left A is already in B.
    loop {
        let finished = done.load(Ordering::Acquire);
        let mut seen: HashSet<NodeId> = idx.filter_nodes_by_label(a).collect();
        seen.extend(idx.filter_nodes_by_label(b));
        assert_eq!(seen.len() as u64, N, "a node is missing from both sets");
        if finished {
            break;
        }
    }
    writer.join().unwrap();
    assert_eq!(idx.filter_nodes_by_label(a).count(), 0);
    assert_eq!(idx.filter_nodes_by_label(b).count() as u64, N);
}

#[test]
fn test_header_consistent_with_node() {
    let indexes = CurrentIndexes::new();
    indexes.insert_node(create_test_node(10, "User"));

    let node = indexes.get_node(NodeId::new(10).unwrap()).unwrap();
    let header = indexes.get_node_header(NodeId::new(10).unwrap()).unwrap();

    assert_eq!(header.id, node.id);
    assert_eq!(header.label, node.label);
}

#[test]
fn test_header_updated_after_label_mutation_via_with_node_mut() {
    let indexes = CurrentIndexes::new();
    indexes.insert_node(create_test_node(20, "Person"));

    let user_label = GLOBAL_INTERNER.intern("User").unwrap();
    indexes.with_node_mut(NodeId::new(20).unwrap(), |n| {
        n.label = user_label;
    });

    // Header must reflect the new label immediately
    let header = indexes.get_node_header(NodeId::new(20).unwrap()).unwrap();
    assert_eq!(
        header.label, user_label,
        "header must reflect mutated label"
    );

    // filter_nodes_by_label must use updated header
    let person_label = GLOBAL_INTERNER.intern("Person").unwrap();
    assert_eq!(
        indexes.filter_nodes_by_label(person_label).count(),
        0,
        "old label should no longer match"
    );
    assert_eq!(
        indexes.filter_nodes_by_label(user_label).count(),
        1,
        "new label should match"
    );
}

/// 20 `Common` nodes and 3 `Rare` nodes, all in the `default` namespace.
fn common_and_rare() -> (CurrentIndexes, Vec<NodeId>) {
    let indexes = CurrentIndexes::new();
    for id in 1..=23 {
        let label = if id <= 20 { "Common" } else { "Rare" };
        indexes.insert_node(create_test_node(id, label));
    }
    let rare = (21..=23).map(|id| NodeId::new(id).unwrap()).collect();
    (indexes, rare)
}

#[test]
fn test_label_candidates_of_a_rare_label_leave_out_the_other_nodes() {
    let (indexes, rare) = common_and_rare();
    let label = GLOBAL_INTERNER.intern("Rare").unwrap();

    let mut candidates = indexes.label_candidates_in(label, &[Namespace::default()]);
    candidates.sort_unstable();
    assert_eq!(candidates, rare);
}

#[test]
fn test_label_candidates_come_from_the_smaller_namespace() {
    // `Common` holds 21 nodes and the namespace 2, so the namespace is read.
    // Its `Rare` node is a candidate, which the caller drops.
    let (indexes, _) = common_and_rare();
    let agent = Namespace::new("agent:a").unwrap();
    for (id, label) in [(24, "Common"), (25, "Rare")] {
        let mut node = create_test_node(id, label);
        node.properties = PropertyMapBuilder::new()
            .insert(crate::core::namespace::NAMESPACE_KEY, agent.as_str())
            .build();
        indexes.insert_node(node);
    }
    let label = GLOBAL_INTERNER.intern("Common").unwrap();

    let mut candidates = indexes.label_candidates_in(label, &[agent]);
    candidates.sort_unstable();
    let expected: Vec<NodeId> = (24..=25).map(|id| NodeId::new(id).unwrap()).collect();
    assert_eq!(candidates, expected);
}

#[test]
fn test_label_candidates_read_the_label_index_up_to_half_of_the_members() {
    let indexes = CurrentIndexes::new();
    let half = GLOBAL_INTERNER.intern("Half").unwrap();
    let candidates = |indexes: &CurrentIndexes| {
        indexes
            .label_candidates_in(half, &[Namespace::default()])
            .len()
    };
    for (id, label) in [(1, "Half"), (2, "Half"), (3, "Other")] {
        indexes.insert_node(create_test_node(id, label));
    }
    assert_eq!(candidates(&indexes), 3, "2 of 3: every member");

    indexes.insert_node(create_test_node(4, "Other"));
    assert_eq!(candidates(&indexes), 2, "2 of 4: only the labelled nodes");
}
