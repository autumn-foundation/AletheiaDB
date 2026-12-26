//! Model check for the property index (Issue #3821).
//!
//! A random sequence of writes and of index enables and drops runs against a
//! real database and against a plain in-memory model. After each step, each
//! `find_nodes_by_property` result and the set of enabled indexes must agree
//! with the model.
//!
//! The model covers two labels with two keys each, so one label can have more
//! than one enabled key. It also covers label changes through `replace_node`.
//! An update is a PATCH and a replace is a full overwrite. Values are `Int`,
//! `String`, `Bool`, `Float`, and NaN. NaN is not indexable, so a change to NaN
//! must remove the node from its old bucket.

use std::collections::{BTreeSet, HashMap};

use aletheiadb::api::transaction::WriteRequestOptions;
use aletheiadb::core::id::NodeId;
use aletheiadb::{AletheiaDB, PropertyMapBuilder, PropertyValue};
use proptest::prelude::*;

const LABELS: [&str; 2] = ["Alpha", "Beta"];
const KEYS: [&str; 2] = ["k0", "k1"];
/// Value codes. See [`value`].
const VALUES: u8 = 8;
/// The code for NaN, which equals nothing.
const NAN: u8 = 7;

/// Map a value code to a property value. Codes 0-1 are `Int`, 2-3 are
/// `String`, 4 is `Bool`, 5-6 are `Float` (6 is the number that code 1
/// holds as an `Int`), and 7 is NaN.
fn value(code: u8) -> PropertyValue {
    match code {
        0 | 1 => PropertyValue::Int(i64::from(code)),
        2 | 3 => PropertyValue::from(format!("s{code}")),
        4 => PropertyValue::Bool(true),
        5 => PropertyValue::Float(0.5),
        6 => PropertyValue::Float(1.0),
        _ => PropertyValue::Float(f64::NAN),
    }
}

#[derive(Clone, Debug)]
enum Op {
    Create(usize, [Option<u8>; 2]),
    Update(usize, [Option<u8>; 2]),
    Replace(usize, usize, [Option<u8>; 2]),
    Delete(usize),
    Enable(usize, usize),
    Drop(usize, usize),
}

fn values() -> impl Strategy<Value = [Option<u8>; 2]> {
    [
        proptest::option::of(0..VALUES),
        proptest::option::of(0..VALUES),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        3 => (0..LABELS.len(), values()).prop_map(|(l, v)| Op::Create(l, v)),
        2 => (any::<usize>(), values()).prop_map(|(n, v)| Op::Update(n, v)),
        2 => (any::<usize>(), 0..LABELS.len(), values())
            .prop_map(|(n, l, v)| Op::Replace(n, l, v)),
        1 => any::<usize>().prop_map(Op::Delete),
        2 => (0..LABELS.len(), 0..KEYS.len()).prop_map(|(l, k)| Op::Enable(l, k)),
        1 => (0..LABELS.len(), 0..KEYS.len()).prop_map(|(l, k)| Op::Drop(l, k)),
    ]
}

fn props(v: [Option<u8>; 2]) -> aletheiadb::PropertyMap {
    let mut b = PropertyMapBuilder::new();
    for (key, value) in KEYS.iter().zip(v) {
        if let Some(code) = value {
            b = b.insert(key, self::value(code));
        }
    }
    b.build()
}

/// The model: each live node has a label and two optional values.
#[derive(Default)]
struct Model {
    nodes: HashMap<NodeId, (usize, [Option<u8>; 2])>,
    order: Vec<NodeId>,
    enabled: BTreeSet<(usize, usize)>,
}

impl Model {
    fn pick(&self, n: usize) -> Option<NodeId> {
        (!self.order.is_empty()).then(|| self.order[n % self.order.len()])
    }

    fn expected(&self, label: usize, key: usize, value: u8) -> Vec<u64> {
        let mut ids: Vec<u64> = self
            .nodes
            .iter()
            .filter(|(_, (l, v))| value != NAN && *l == label && v[key] == Some(value))
            .map(|(id, _)| id.as_u64())
            .collect();
        ids.sort_unstable();
        ids
    }
}

fn apply(db: &AletheiaDB, model: &mut Model, op: Op) {
    match op {
        Op::Create(l, v) => {
            let id = db.create_node(LABELS[l], props(v)).expect("create");
            model.nodes.insert(id, (l, v));
            model.order.push(id);
        }
        Op::Update(n, v) => {
            if let Some(id) = model.pick(n) {
                db.update_node_with_valid_time(id, props(v), None)
                    .expect("update");
                // An update is a PATCH: a key that it does not name keeps its
                // value.
                if let Some(entry) = model.nodes.get_mut(&id) {
                    for (slot, value) in entry.1.iter_mut().zip(v) {
                        if value.is_some() {
                            *slot = value;
                        }
                    }
                }
            }
        }
        Op::Replace(n, l, v) => {
            if let Some(id) = model.pick(n) {
                db.replace_node(id, LABELS[l], props(v)).expect("replace");
                model.nodes.insert(id, (l, v));
            }
        }
        Op::Delete(n) => {
            if let Some(id) = model.pick(n) {
                db.delete_node_with_options(id, WriteRequestOptions::new())
                    .expect("delete");
                model.nodes.remove(&id);
                model.order.retain(|x| *x != id);
            }
        }
        Op::Enable(l, k) => {
            let result = db.property_index(LABELS[l], KEYS[k]).enable();
            // To enable an index again does nothing.
            assert!(result.is_ok());
            model.enabled.insert((l, k));
        }
        Op::Drop(l, k) => {
            let result = db.drop_property_index(LABELS[l], KEYS[k]);
            assert_eq!(result.is_ok(), model.enabled.remove(&(l, k)));
        }
    }
}

fn check(db: &AletheiaDB, model: &Model) {
    for (l, label) in LABELS.iter().enumerate() {
        for (k, key) in KEYS.iter().enumerate() {
            assert_eq!(
                db.has_property_index(label, key),
                model.enabled.contains(&(l, k)),
                "has_property_index({label}, {key})"
            );
            for code in 0..VALUES {
                let mut got: Vec<u64> = db
                    .find_nodes_by_property(label, key, &value(code))
                    .into_iter()
                    .map(NodeId::as_u64)
                    .collect();
                got.sort_unstable();
                assert_eq!(
                    got,
                    model.expected(l, k, code),
                    "find_nodes_by_property({label}, {key}, {code})"
                );
            }
        }
    }
    let listed: BTreeSet<(String, String)> = db
        .list_property_indexes()
        .into_iter()
        .map(|i| (i.label, i.property))
        .collect();
    let want: BTreeSet<(String, String)> = model
        .enabled
        .iter()
        .map(|&(l, k)| (LABELS[l].to_string(), KEYS[k].to_string()))
        .collect();
    assert_eq!(listed, want, "list_property_indexes");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn property_index_matches_model(ops in proptest::collection::vec(op(), 1..40)) {
        let db = AletheiaDB::new().expect("db");
        let mut model = Model::default();
        for op in ops {
            apply(&db, &mut model, op);
            check(&db, &model);
        }
    }
}
