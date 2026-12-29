use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::core::temporal::time;
use crate::index::property_index::PropertyIndexKind;

fn storage(ages: &[i64]) -> (Arc<CurrentStorage>, Vec<NodeId>) {
    let current = Arc::new(CurrentStorage::new());
    let ids = ages.iter().map(|age| person(&current, *age)).collect();
    current
        .ensure_property_index("Person", "age", PropertyIndexKind::Ordered)
        .expect("index");
    (current, ids)
}

fn person(current: &CurrentStorage, age: i64) -> NodeId {
    let props = PropertyMapBuilder::new().insert("age", age).build();
    current.create_node("Person", props).expect("node")
}

fn set_age(current: &CurrentStorage, id: NodeId, age: i64) {
    let mut node = current.get_node(id).expect("node");
    node.properties = PropertyMapBuilder::new().insert("age", age).build();
    current
        .update_node_direct(node, time::now())
        .expect("update");
}

fn scan(current: &Arc<CurrentStorage>) -> PropertyOrderScanIterator {
    PropertyOrderScanIterator::new("Person", "age", None, false, current).expect("index")
}

fn next_id(scan: &mut impl ResultIterator) -> Option<NodeId> {
    let row = scan.next()?.expect("row");
    Some(row.entity.as_node().expect("node").id)
}

fn rest(mut scan: impl ResultIterator) -> Vec<NodeId> {
    std::iter::from_fn(|| next_id(&mut scan)).collect()
}

#[test]
fn a_node_that_moves_during_the_scan_is_returned_once() {
    let (current, ids) = storage(&[10, 20, 30, 40]);
    let mut scan = scan(&current);
    assert_eq!(next_id(&mut scan), Some(ids[0]));
    // Ahead of the scan, behind it, and a returned node ahead of it.
    set_age(&current, ids[1], 50);
    set_age(&current, ids[2], 5);
    set_age(&current, ids[0], 60);
    let rest = rest(scan);
    assert_eq!(rest, [ids[2], ids[3], ids[1]]);
}

#[test]
fn a_deleted_node_is_not_returned() {
    let (current, ids) = storage(&[10, 20, 30]);
    let mut scan = scan(&current);
    assert_eq!(next_id(&mut scan), Some(ids[0]));
    current
        .delete_node_direct(ids[1], time::now())
        .expect("delete");
    assert_eq!(rest(scan), [ids[2]]);
}

#[test]
fn a_range_scan_returns_ids_in_ascending_order() {
    let (current, ids) = storage(&[30, 10, 20, 5]);
    let range = ValueRange::above(PropertyValue::Int(10), true).expect("range");
    let scan = IndexedNodesIterator::in_range("Person", "age", &range, &current).expect("index");
    assert_eq!(rest(scan), [ids[0], ids[1], ids[2]]);
}

#[test]
fn there_is_no_scan_without_an_index() {
    let (current, _) = storage(&[1]);
    current.drop_property_index("Person", "age").expect("drop");
    assert!(PropertyOrderScanIterator::new("Person", "age", None, false, &current).is_none());
}
