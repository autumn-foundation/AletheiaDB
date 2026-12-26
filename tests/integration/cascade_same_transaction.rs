//! Two cascade deletes of connected nodes in one transaction.
//!
//! `delete_node_cascade` listed the node's edges from committed adjacency,
//! which still holds an edge the same transaction already deleted (by the
//! cascade of its other endpoint, or by `delete_edge`). It then deleted that
//! edge again and failed with `EdgeNotFound`. Found by
//! `tests/battle_model_based.rs`.

use aletheiadb::core::property::PropertyMapBuilder;
use aletheiadb::{AletheiaDB, WriteOps};

fn empty() -> aletheiadb::core::property::PropertyMap {
    PropertyMapBuilder::new().build()
}

#[test]
fn cascading_both_endpoints_in_one_transaction() {
    let db = AletheiaDB::new().expect("db");
    let (a, b, c) = db
        .write(|tx| {
            let a = tx.create_node("N", empty())?;
            let b = tx.create_node("N", empty())?;
            let c = tx.create_node("N", empty())?;
            tx.create_edge(a, a, "SELF", empty())?;
            tx.create_edge(a, b, "AB", empty())?;
            tx.create_edge(b, c, "BC", empty())?;
            Ok::<_, aletheiadb::Error>((a, b, c))
        })
        .expect("setup");

    db.write(|tx| {
        tx.delete_node_cascade(a)?;
        tx.delete_node_cascade(b)
    })
    .expect("both cascades commit");

    assert!(db.get_node(a).is_err());
    assert!(db.get_node(b).is_err());
    assert!(db.get_node(c).is_ok());
    assert_eq!(db.edge_count(), 0);
    assert!(db.get_incoming_edges(c).is_empty());
}

#[test]
fn cascade_after_explicit_edge_delete_in_same_transaction() {
    let db = AletheiaDB::new().expect("db");
    let (a, b, ab) = db
        .write(|tx| {
            let a = tx.create_node("N", empty())?;
            let b = tx.create_node("N", empty())?;
            let ab = tx.create_edge(a, b, "AB", empty())?;
            Ok::<_, aletheiadb::Error>((a, b, ab))
        })
        .expect("setup");

    db.write(|tx| {
        tx.delete_edge(ab)?;
        tx.delete_node_cascade(a)
    })
    .expect("cascade after delete_edge commits");

    assert!(db.get_node(a).is_err());
    assert!(db.get_node(b).is_ok());
    assert_eq!(db.edge_count(), 0);
}
