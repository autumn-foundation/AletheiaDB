//! `ProjectIterator`: every projected node row carries exactly the listed
//! properties the input node has, with the map a [`PropertyMapBuilder`] would
//! build from those keys (same entries, same `cached_size`), and the same
//! errors, whether a key was interned before the iterator was built, interned
//! only after, or never interned.

use super::*;
use crate::core::error::Error;
use crate::core::id::VersionId;
use crate::core::property::PropertyMapBuilder;
use proptest::prelude::*;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

/// Interned before any iterator in this file is built.
const EARLY_KEYS: [&str; 4] = ["proj_name", "proj_age", "proj_city", "proj_score"];

/// Fresh key names, so a "late" key is not in the global interner until the
/// test interns it.
fn fresh_key(tag: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "proj_{tag}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, AtomicOrdering::Relaxed)
    )
}

/// The value a node stores under one key.
#[derive(Debug, Clone)]
enum Val {
    Int(i64),
    Float(f64),
    Str(String),
    Null,
    Arr(Vec<i64>),
}

impl Val {
    fn to_property(&self) -> PropertyValue {
        match self {
            Val::Int(i) => PropertyValue::Int(*i),
            Val::Float(f) => PropertyValue::Float(*f),
            Val::Str(s) => PropertyValue::from(s.as_str()),
            Val::Null => PropertyValue::Null,
            Val::Arr(v) => {
                PropertyValue::Array(Arc::new(v.iter().map(|i| PropertyValue::Int(*i)).collect()))
            }
        }
    }
}

fn val() -> impl Strategy<Value = Val> {
    prop_oneof![
        any::<i64>().prop_map(Val::Int),
        (-1.0e6f64..1.0e6).prop_map(Val::Float),
        "[a-z]{0,12}".prop_map(Val::Str),
        Just(Val::Null),
        prop::collection::vec(any::<i64>(), 0..4).prop_map(Val::Arr),
    ]
}

/// One input row: a node with `(key index, value)` entries, or a row that is
/// not a node.
#[derive(Debug, Clone)]
enum RowSpec {
    Node(Vec<(usize, Val)>),
    NodeIdOnly,
}

/// Builds each node only when it is pulled, so keys can be interned after the
/// `ProjectIterator` is constructed. Keeps a copy of every input row.
struct LazyRows {
    specs: std::vec::IntoIter<RowSpec>,
    keys: Arc<Vec<String>>,
    next_id: u64,
    seen: Arc<Mutex<Vec<QueryRow>>>,
}

impl ResultIterator for LazyRows {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        let spec = self.specs.next()?;
        self.next_id += 1;
        let id = NodeId::new(self.next_id).unwrap();
        let row = match spec {
            RowSpec::NodeIdOnly => QueryRow::from_entity(EntityResult::NodeId(id)),
            RowSpec::Node(entries) => {
                let mut props = PropertyMapBuilder::new();
                for (k, v) in entries {
                    props = props.insert(&self.keys[k], v.to_property());
                }
                let label = GLOBAL_INTERNER.intern("ProjPerson").unwrap();
                QueryRow::from_entity(EntityResult::Node(Node::new(
                    id,
                    label,
                    props.build(),
                    VersionId::new(self.next_id).unwrap(),
                )))
            }
        };
        self.seen.lock().unwrap().push(row.clone());
        Some(Ok(row))
    }
}

/// The projection as the iterator defines it: the sorted, deduplicated
/// listed keys the node has, inserted by name through the builder.
fn reference(node: &Node, listed: &[String]) -> Result<Node> {
    let mut keys = listed.to_vec();
    keys.sort();
    keys.dedup();
    let mut props = PropertyMapBuilder::new();
    for k in &keys {
        if let Some(v) = node.properties.get(k) {
            props = props.try_insert(k, v.clone())?;
        }
    }
    Ok(Node::new(
        node.id,
        node.label,
        props.build(),
        node.current_version,
    ))
}

/// `cached_size` recomputed from the entries.
fn size_from_scratch(map: &PropertyMap) -> usize {
    map.iter()
        .map(|(k, v)| (*k, v.clone()))
        .collect::<PropertyMap>()
        .serialized_size()
}

/// Runs a projection over `specs` and checks every row against
/// [`reference`]. `keys` = early keys, then `late` fresh keys (interned only
/// after the iterator is built), then `never` fresh keys (never interned by
/// the test; a projection may name them, nodes do not store them).
fn check(specs: Vec<RowSpec>, listed_idx: &[usize], late: usize, never: usize) {
    for k in EARLY_KEYS {
        GLOBAL_INTERNER.intern(k).unwrap();
    }
    let mut keys: Vec<String> = EARLY_KEYS.iter().map(|s| (*s).to_string()).collect();
    let late_keys: Vec<String> = (0..late).map(|_| fresh_key("late")).collect();
    keys.extend(late_keys.iter().cloned());
    let never_keys: Vec<String> = (0..never).map(|_| fresh_key("never")).collect();
    let stored = keys.len();
    keys.extend(never_keys.iter().cloned());
    let keys = Arc::new(keys);

    // Nodes store only early and late keys.
    let specs: Vec<RowSpec> = specs
        .into_iter()
        .map(|s| match s {
            RowSpec::Node(entries) => {
                RowSpec::Node(entries.into_iter().map(|(k, v)| (k % stored, v)).collect())
            }
            other => other,
        })
        .collect();
    let listed: Vec<String> = listed_idx
        .iter()
        .map(|i| keys[i % keys.len()].clone())
        .collect();

    let seen = Arc::new(Mutex::new(Vec::new()));
    let input = LazyRows {
        specs: specs.into_iter(),
        keys: Arc::clone(&keys),
        next_id: 0,
        seen: Arc::clone(&seen),
    };
    let mut project = ProjectIterator::new(Box::new(input), listed.clone());

    // Interned after construction, before the first row is built.
    for k in &late_keys {
        GLOBAL_INTERNER.intern(k).unwrap();
    }

    let mut out = Vec::new();
    while let Some(row) = project.next() {
        out.push(row.unwrap());
    }
    let seen = seen.lock().unwrap();
    assert_eq!(out.len(), seen.len());
    for (got, input) in out.iter().zip(seen.iter()) {
        match (&got.entity, &input.entity) {
            (EntityResult::Node(got_node), EntityResult::Node(in_node)) => {
                let want = reference(in_node, &listed).unwrap();
                assert!(*got_node == want, "{got_node:?} != {want:?}");
                assert_eq!(
                    got_node.properties.serialized_size(),
                    want.properties.serialized_size()
                );
                assert_eq!(
                    got_node.properties.serialized_size(),
                    size_from_scratch(&got_node.properties)
                );
            }
            (EntityResult::NodeId(a), EntityResult::NodeId(b)) => assert_eq!(a, b),
            (g, i) => panic!("row kind changed: {g:?} vs {i:?}"),
        }
    }
}

fn row_spec() -> impl Strategy<Value = RowSpec> {
    prop_oneof![
        9 => prop::collection::vec((0usize..16, val()), 0..7).prop_map(RowSpec::Node),
        1 => Just(RowSpec::NodeIdOnly),
    ]
}

proptest! {
    #[test]
    fn projection_matches_the_builder_reference(
        specs in prop::collection::vec(row_spec(), 0..12),
        listed in prop::collection::vec(0usize..16, 0..9),
        late in 0usize..3,
        never in 0usize..2,
    ) {
        check(specs, &listed, late, never);
    }
}

#[test]
fn key_interned_after_construction_is_projected() {
    // listed: early key 0, late key (index 4), duplicate of it, never key (5).
    let specs = vec![
        RowSpec::Node(vec![(0, Val::Str("a".into())), (4, Val::Int(7))]),
        RowSpec::Node(vec![(4, Val::Null)]),
        RowSpec::NodeIdOnly,
        RowSpec::Node(vec![(1, Val::Float(1.5))]),
    ];
    check(specs, &[4, 0, 4, 5], 1, 1);
}

#[test]
fn empty_projection_keeps_no_properties() {
    check(
        vec![RowSpec::Node(vec![(0, Val::Int(1)), (2, Val::Null)])],
        &[],
        0,
        0,
    );
}

#[test]
fn too_deep_value_still_fails_after_key_was_seen() {
    // A row whose projected value fails `serialized_size` errors; the next
    // row (a plain value under the same key) still projects.
    let key = GLOBAL_INTERNER.intern("proj_deep").unwrap();
    let mut deep = PropertyValue::Int(1);
    for _ in 0..101 {
        deep = PropertyValue::Array(Arc::new(vec![deep]));
    }
    let deep_node = {
        let mut map = std::collections::HashMap::new();
        map.insert(key, deep);
        Node::new(
            NodeId::new(1).unwrap(),
            GLOBAL_INTERNER.intern("ProjPerson").unwrap(),
            PropertyMap {
                inner: Arc::new(map.into_iter().collect()),
                cached_size: 100,
            },
            VersionId::new(1).unwrap(),
        )
    };
    let plain = Node::new(
        NodeId::new(2).unwrap(),
        GLOBAL_INTERNER.intern("ProjPerson").unwrap(),
        PropertyMapBuilder::new().insert("proj_deep", 3i64).build(),
        VersionId::new(1).unwrap(),
    );
    let rows: Vec<Result<QueryRow>> = vec![
        Ok(QueryRow::from_entity(EntityResult::Node(plain.clone()))),
        Ok(QueryRow::from_entity(EntityResult::Node(deep_node))),
        Err(Error::Storage(
            crate::core::error::StorageError::CorruptedData("input".into()),
        )),
        Ok(QueryRow::from_entity(EntityResult::Node(plain.clone()))),
    ];
    struct V(std::vec::IntoIter<Result<QueryRow>>);
    impl ResultIterator for V {
        fn next(&mut self) -> Option<Result<QueryRow>> {
            self.0.next()
        }
    }
    let mut project =
        ProjectIterator::new(Box::new(V(rows.into_iter())), vec!["proj_deep".to_string()]);
    let want = reference(&plain, &["proj_deep".to_string()]).unwrap();
    let first = project.next().unwrap().unwrap();
    assert_eq!(*first.entity.as_node().unwrap(), want);
    assert!(project.next().unwrap().is_err());
    assert!(project.next().unwrap().is_err());
    let last = project.next().unwrap().unwrap();
    assert_eq!(*last.entity.as_node().unwrap(), want);
    assert!(project.next().is_none());
}

/// The namespace is stored among the properties, and is not one that a query
/// can name.
#[test]
fn a_projected_node_keeps_its_namespace() {
    let props = PropertyMapBuilder::new()
        .insert(EARLY_KEYS[0], 1_i64)
        .insert(EARLY_KEYS[1], 2_i64)
        .insert(NAMESPACE_KEY, "agent")
        .build();
    let node = Node::new(
        NodeId::new(1).unwrap(),
        GLOBAL_INTERNER.intern("N").unwrap(),
        props,
        VersionId::new(1).unwrap(),
    );
    let input = std::iter::once(Ok(QueryRow::from_entity(EntityResult::Node(node))));
    let mut rows = ProjectIterator::new(Box::new(Once(input)), vec![EARLY_KEYS[0].to_string()]);
    let row = rows.next().unwrap().unwrap();
    let projected = row.entity.as_node().unwrap();
    assert_eq!(projected.namespace().as_str(), "agent");
    assert_eq!(projected.user_properties().len(), 1);
}

struct Once(std::iter::Once<Result<QueryRow>>);

impl ResultIterator for Once {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.0.next()
    }
}
