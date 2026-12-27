use super::*;
use crate::core::NodeId;
use crate::core::id::VersionId;
use crate::core::interning::GLOBAL_INTERNER;

struct Rows(std::vec::IntoIter<QueryRow>);

impl ResultIterator for Rows {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.0.next().map(Ok)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

fn row(id: u64) -> QueryRow {
    let props = PropertyMapBuilder::new()
        .insert("x", 1_i64)
        .insert("y", 2_i64)
        .build();
    QueryRow::from_entity(EntityResult::Node(Node::new(
        NodeId::new(id).unwrap(),
        GLOBAL_INTERNER.intern("N").unwrap(),
        props,
        VersionId::new(1).unwrap(),
    )))
}

fn apply(op: VariableOp, row: QueryRow) -> Result<QueryRow> {
    let mut iter = VariableIterator::new(Box::new(Rows(vec![row].into_iter())), op);
    assert_eq!(iter.size_hint(), (1, Some(1)));
    let out = iter.next().expect("one row per input row");
    assert!(iter.next().is_none());
    out
}

fn item(variable: &str, key: Option<&str>) -> ReturnedItem {
    ReturnedItem {
        variable: variable.to_string(),
        key: key.map(str::to_string),
        output_name: variable.to_string(),
    }
}

#[test]
fn select_restores_the_saved_entity() {
    let mut saved = apply(VariableOp::Save("a".to_string()), row(1)).unwrap();
    saved.entity = row(2).entity;
    let selected = apply(VariableOp::Select("a".to_string()), saved).unwrap();
    assert_eq!(selected.entity.node_id(), NodeId::new(1).ok());
}

#[test]
fn a_variable_that_was_not_saved_is_an_error() {
    for op in [
        VariableOp::Select("a".to_string()),
        VariableOp::SaveEdge("r".to_string()),
        VariableOp::Return(vec![item("a", None)]),
        VariableOp::Return(vec![item("a", None), item("b", None)]),
    ] {
        assert!(apply(op.clone(), row(1)).is_err(), "{op:?}");
    }
}

#[test]
fn return_of_a_bare_variable_keeps_every_property() {
    let saved = apply(VariableOp::Save("a".to_string()), row(1)).unwrap();
    let len = |items| {
        let out = apply(VariableOp::Return(items), saved.clone()).unwrap();
        assert!(out.bindings.is_none());
        out.entity.as_node().unwrap().properties.len()
    };
    assert_eq!(len(vec![item("a", None), item("a", Some("x"))]), 2);
    assert_eq!(len(vec![item("a", Some("x")), item("a", Some("x"))]), 1);
    assert_eq!(len(vec![item("a", Some("nope"))]), 0);
}

#[test]
fn a_returned_property_keeps_the_namespace() {
    let mut row = row(1);
    let EntityResult::Node(node) = &mut row.entity else {
        unreachable!("`row` gives a node");
    };
    node.properties = PropertyMapBuilder::from_map(node.properties.clone())
        .insert(NAMESPACE_KEY, "agent")
        .build();
    let saved = apply(VariableOp::Save("a".to_string()), row).unwrap();
    let out = apply(VariableOp::Return(vec![item("a", Some("x"))]), saved).unwrap();
    let returned = out.entity.as_node().unwrap();
    assert_eq!(returned.namespace().as_str(), "agent");
    assert_eq!(returned.user_properties().len(), 1);
}

#[test]
fn a_limit_hint_reaches_the_input() {
    struct Hinted(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl ResultIterator for Hinted {
        fn next(&mut self) -> Option<Result<QueryRow>> {
            None
        }
        fn limit_hint(&mut self, max_rows: usize) {
            self.0.store(max_rows, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let hint = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut iter = VariableIterator::new(
        Box::new(Hinted(hint.clone())),
        VariableOp::Save("a".to_string()),
    );
    iter.limit_hint(3);
    assert_eq!(hint.load(std::sync::atomic::Ordering::Relaxed), 3);
}

#[test]
fn a_scored_return_keeps_the_entity_and_orders_the_columns() {
    let mut scored = row(1);
    scored.columns = Some(vec![("s".to_string(), PropertyValue::Float(0.5))]);
    let property = |key: &str| ReturnedItem {
        output_name: format!("a.{key}"),
        ..item("a", Some(key))
    };
    let op = VariableOp::ReturnScored {
        items: vec![property("x"), item("a", None), property("gone")],
        score_at: 1,
    };
    let out = apply(op, scored).unwrap();
    assert_eq!(out.entity.node_id(), NodeId::new(1).ok());
    assert_eq!(out.entity_names, ["a"]);
    assert!(out.bindings.is_none());
    assert_eq!(
        out.columns.unwrap(),
        [
            ("a.x".to_string(), PropertyValue::Int(1)),
            ("s".to_string(), PropertyValue::Float(0.5)),
            ("a.gone".to_string(), PropertyValue::Null),
        ]
    );
}
