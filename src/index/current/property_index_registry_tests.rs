use super::*;
use crate::core::id::VersionId;
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::property::PropertyMapBuilder;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

const LABELS: [&str; 3] = ["RegA", "RegB", "RegC"];
const KEYS: [&str; 2] = ["reg_k1", "reg_k2"];
const IDS: u64 = 6;

#[derive(Debug, Clone)]
enum Op {
    Enable(usize, usize),
    Disable(usize, usize),
    /// Create, update, or relabel: node id, label, value for each key.
    Put(u64, usize, [u8; 2]),
    Remove(u64),
}

/// Value code: 0 = no property, 1 = float (not indexable), 2 = int, 3 to 5 =
/// a string.
fn value(code: u8) -> Option<PropertyValue> {
    match code {
        0 => None,
        1 => Some(PropertyValue::Float(1.5)),
        2 => Some(PropertyValue::Int(7)),
        n => Some(PropertyValue::from(format!("v{}", n % 3).as_str())),
    }
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0..LABELS.len(), 0..KEYS.len()).prop_map(|(l, k)| Op::Enable(l, k)),
        (0..LABELS.len(), 0..KEYS.len()).prop_map(|(l, k)| Op::Disable(l, k)),
        (1..=IDS, 0..LABELS.len(), [0u8..6, 0u8..6]).prop_map(|(id, l, v)| Op::Put(id, l, v)),
        (1..=IDS).prop_map(Op::Remove),
    ]
}

fn intern(s: &str) -> InternedString {
    GLOBAL_INTERNER.intern(s).expect("intern")
}

/// Check the index and the registry against the model.
fn check(
    indexes: &CurrentIndexes,
    enabled: &BTreeSet<(usize, usize)>,
    nodes: &BTreeMap<u64, (usize, [u8; 2])>,
) -> Result<(), TestCaseError> {
    // R1 and R2: the registry holds each enabled pair once, sorted.
    let pairs = indexes.property_index_pairs();
    let expected: Vec<_> = enabled
        .iter()
        .map(|&(l, k)| (intern(LABELS[l]), intern(KEYS[k])))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    prop_assert_eq!(&pairs, &expected);
    let registry = indexes.prop_index_enabled.load();
    prop_assert_eq!(registry.is_empty(), enabled.is_empty());
    prop_assert!(registry.by_label.values().all(|keys| !keys.is_empty()));

    // The index equals a scan, and a disabled pair has no buckets.
    for (l, label) in LABELS.iter().enumerate() {
        for (k, key) in KEYS.iter().enumerate() {
            let on = enabled.contains(&(l, k));
            prop_assert_eq!(indexes.has_property_index(intern(label), intern(key)), on);
            for code in 2..6u8 {
                let Some(vk) = value(code).as_ref().and_then(value_key) else {
                    continue;
                };
                let mut got =
                    indexes.find_nodes_by_property_indexed(intern(label), intern(key), &vk);
                got.sort_unstable();
                let want: Vec<NodeId> = if on {
                    nodes
                        .iter()
                        .filter(|(_, (nl, vals))| {
                            *nl == l
                                && value(vals[k]).as_ref().and_then(value_key) == Some(vk.clone())
                        })
                        .map(|(&id, _)| NodeId::new(id).expect("id"))
                        .collect()
                } else {
                    Vec::new()
                };
                prop_assert_eq!(got, want, "pair ({}, {}) value {:?}", label, key, vk);
            }
        }
    }
    Ok(())
}

/// Parallel enables of different pairs must not lose an update. A plain
/// `store` in place of `rcu` can fail this test.
#[test]
fn parallel_enables_keep_every_pair() {
    const THREADS: usize = 8;
    for _ in 0..20 {
        let indexes = Arc::new(CurrentIndexes::with_maintenance_config(
            AdjacencyMaintenanceConfig::disabled(),
        ));
        let barrier = Arc::new(std::sync::Barrier::new(THREADS));
        let handles: Vec<_> = (0..THREADS)
            .map(|t| {
                let indexes = Arc::clone(&indexes);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    indexes.enable_property_index(
                        intern(LABELS[t % LABELS.len()]),
                        intern(&format!("par_k{t}")),
                    )
                })
            })
            .collect();
        for h in handles {
            assert!(h.join().expect("thread"), "enable returned false");
        }
        assert_eq!(indexes.property_index_pairs().len(), THREADS);
    }
}

proptest! {
    #[test]
    fn registry_and_index_match_a_scan(ops in prop::collection::vec(op(), 1..60)) {
        let indexes = CurrentIndexes::with_maintenance_config(
            AdjacencyMaintenanceConfig::disabled(),
        );
        let mut enabled = BTreeSet::new();
        let mut nodes = BTreeMap::new();
        for op in ops {
            match op {
                Op::Enable(l, k) => {
                    let fresh = enabled.insert((l, k));
                    prop_assert_eq!(
                        indexes.enable_property_index(intern(LABELS[l]), intern(KEYS[k])),
                        fresh
                    );
                }
                Op::Disable(l, k) => {
                    let was = enabled.remove(&(l, k));
                    prop_assert_eq!(
                        indexes.disable_property_index(intern(LABELS[l]), intern(KEYS[k])),
                        was
                    );
                }
                Op::Put(id, l, vals) => {
                    let mut props = PropertyMapBuilder::new();
                    for (k, key) in KEYS.iter().enumerate() {
                        if let Some(v) = value(vals[k]) {
                            props = props.insert(key, v);
                        }
                    }
                    indexes.insert_node(Node::new(
                        NodeId::new(id).expect("id"),
                        intern(LABELS[l]),
                        props.build(),
                        VersionId::new(1).expect("version"),
                    ));
                    nodes.insert(id, (l, vals));
                }
                Op::Remove(id) => {
                    let removed = indexes.remove_node(NodeId::new(id).expect("id"));
                    prop_assert_eq!(removed.is_some(), nodes.remove(&id).is_some());
                }
            }
            check(&indexes, &enabled, &nodes)?;
        }
    }
}
