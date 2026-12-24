use crate::query::ir::{QueryOp, ReturnedItem, SortKey, VariableOp};
use crate::query::parse_query;

fn ops_of(aql: &str) -> Vec<QueryOp> {
    parse_query(aql)
        .unwrap_or_else(|e| panic!("{aql}: {e}"))
        .ops
}

fn has_variable_ops(ops: &[QueryOp]) -> bool {
    ops.iter().any(|op| matches!(op, QueryOp::Variables(_)))
}

#[test]
fn a_query_on_the_last_node_saves_no_variable() {
    for aql in [
        "MATCH (n:P) RETURN n.x ORDER BY n.y",
        "MATCH (a:P)-[:R]->(b) RETURN DISTINCT b ORDER BY b.x LIMIT 1",
        "MATCH (a:P)-[r:R]->(b) WHERE r.w = 1 RETURN b ORDER BY r.w",
        "MATCH (a:P)-[:R]->(b) RETURN COUNT(a)",
        "MATCH (a:P)-[:R]->(b) RETURN COUNT(b.x)",
        "MATCH (a:P)-[:R]->(b)",
        "MATCH (n:P) RETURN n, score",
        // The last use of a repeated name is the last node.
        "MATCH (a:P)-[:R]->(a) RETURN a",
        "SIMILAR TO [0.1, 0.2] LIMIT 3 RETURN n",
    ] {
        assert!(!has_variable_ops(&ops_of(aql)), "{aql}");
    }
}

#[test]
fn a_node_is_saved_after_its_filters_and_before_the_hop_that_leaves_it() {
    let ops = ops_of("MATCH (a:P {x: 1})-[:R]->(b)-[:S]->(c) RETURN a, b.y");
    let kinds: Vec<_> = ops
        .iter()
        .map(|op| match op {
            QueryOp::ScanNodes { .. } => "scan".to_string(),
            QueryOp::Filter(_) => "filter".to_string(),
            QueryOp::TraverseOut { .. } => "hop".to_string(),
            QueryOp::Variables(VariableOp::Save(name)) => format!("save {name}"),
            QueryOp::Variables(VariableOp::Select(name)) => format!("select {name}"),
            QueryOp::Variables(VariableOp::Return(_)) => "return".to_string(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "scan", "filter", "save a", "hop", "save b", "hop", "save c", "select c", "return"
        ]
    );
    let item = |variable: &str, key: Option<&str>, output_name: &str| ReturnedItem {
        variable: variable.to_string(),
        key: key.map(str::to_string),
        output_name: output_name.to_string(),
    };
    let Some(QueryOp::Variables(VariableOp::Return(items))) = ops.last() else {
        panic!("the last op returns the items");
    };
    assert_eq!(*items, [item("a", None, "a"), item("b", Some("y"), "b.y")]);
}

#[test]
fn only_the_last_pattern_has_a_save_point() {
    let ops = ops_of("MATCH (x:X)-[:R]->(y), (a:P)-[:R]->(b) RETURN a");
    let save = ops
        .iter()
        .position(|op| matches!(op, QueryOp::Variables(VariableOp::Save(name)) if name == "a"))
        .expect("save");
    assert!(matches!(&ops[save - 1], QueryOp::ScanNodes { label: Some(l) } if l == "P"));
}

#[test]
fn sorts_on_different_variables_run_least_significant_first() {
    let ops = ops_of("MATCH (a:P)-[:R]->(b) RETURN a ORDER BY a.x, a.y DESC, b.z, score");
    let sorts: Vec<_> = ops
        .iter()
        .filter_map(|op| match op {
            QueryOp::Variables(VariableOp::Select(name)) => Some(format!("select {name}")),
            QueryOp::Sort { key, descending } => Some(match key {
                SortKey::Property(p) => format!("{p} {descending}"),
                other => format!("{other:?}"),
            }),
            _ => None,
        })
        .collect();
    assert_eq!(
        sorts,
        [
            "select a", "select a", "Score", "select b", "z false", "select a", "x false", "y true"
        ]
    );
}

#[test]
fn order_by_provenance_reads_the_variable_it_names() {
    let ops = ops_of("MATCH (a:P)-[r:R]->(b) RETURN b ORDER BY confidence(a), source(r)");
    for op in [
        VariableOp::Save("a".to_string()),
        VariableOp::SaveEdge("r".to_string()),
        VariableOp::Select("a".to_string()),
        VariableOp::Select("r".to_string()),
    ] {
        assert!(
            ops.iter()
                .any(|o| matches!(o, QueryOp::Variables(found) if *found == op)),
            "{op:?}"
        );
    }
}
