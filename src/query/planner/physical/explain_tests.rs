//! EXPLAIN rendering for plan-level temporal context and for the operators
//! whose details only show up in the tree output (scans, joins, set ops).

use super::*;
use crate::query::ir::PredicateValue;

fn plan(
    root: PhysicalOp,
    temporal_context: Option<TemporalContext>,
    parallel: bool,
) -> PhysicalPlan {
    PhysicalPlan {
        root,
        estimated_cost: Cost {
            cpu: 1.5,
            io: 2.0,
            memory: 3 * 1024 * 1024,
            network: 0.0,
        },
        temporal_context,
        parallel,
        include_provenance: false,
    }
}

fn ts(micros: i64) -> Timestamp {
    Timestamp::from(micros)
}

fn edge_scan(edge_type: Option<&str>, rows: usize) -> PhysicalOp {
    PhysicalOp::EdgeScan {
        edge_type: edge_type.map(str::to_string),
        estimated_rows: rows,
    }
}

#[test]
fn explain_reports_every_temporal_context_dimension() {
    let valid = TimeRange::new(ts(10), ts(20)).unwrap();
    let tx = TimeRange::new(ts(30), ts(40)).unwrap();
    let ctx = TemporalContext {
        valid_time_as_of: Some(ts(100)),
        transaction_time_as_of: Some(ts(200)),
        valid_time_between: Some(valid),
        transaction_time_between: Some(tx),
        include_history: false,
    };
    let out = plan(PhysicalOp::Empty, Some(ctx), true).explain();

    assert!(
        out.contains(&format!(
            "  Temporal Context: as_of(valid={}, tx={})\n",
            ts(100),
            ts(200)
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "  Temporal Context: valid_time between({}, {})\n",
            ts(10),
            ts(20)
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "  Temporal Context: transaction_time between({}, {})\n",
            ts(30),
            ts(40)
        )),
        "{out}"
    );
    assert!(out.contains("  Parallel execution enabled\n"), "{out}");
    assert!(
        out.contains("3.0MB"),
        "memory is rendered human-readably: {out}"
    );
}

#[test]
fn explain_omits_temporal_lines_for_a_plain_plan() {
    let out = plan(PhysicalOp::Empty, None, false).explain();
    assert!(!out.contains("Temporal Context"), "{out}");
    assert!(!out.contains("Parallel"), "{out}");
    assert!(out.contains("Empty\n"), "{out}");
}

#[test]
fn explain_tree_shows_join_keys_and_both_children() {
    let root = PhysicalOp::HashJoin {
        left: Box::new(edge_scan(Some("KNOWS"), 7)),
        right: Box::new(edge_scan(None, 3)),
        left_key: "dst".to_string(),
        right_key: "id".to_string(),
    };
    let out = plan(root, None, false).explain();
    let lines: Vec<&str> = out.lines().collect();
    let join = lines
        .iter()
        .position(|l| l.starts_with("HashJoin"))
        .unwrap();

    assert_eq!(lines[join], "HashJoin (dst=id)");
    assert_eq!(lines[join + 1], "  ├─ EdgeScan (rows: ~7) [type=KNOWS]");
    assert_eq!(lines[join + 2], "  └─ EdgeScan (rows: ~3)");
}

#[test]
fn explain_tree_lists_set_operation_children_left_then_right() {
    for (root, name) in [
        (
            PhysicalOp::Union {
                left: Box::new(edge_scan(Some("A"), 1)),
                right: Box::new(edge_scan(Some("B"), 2)),
            },
            "Union",
        ),
        (
            PhysicalOp::Intersect {
                left: Box::new(edge_scan(Some("A"), 1)),
                right: Box::new(edge_scan(Some("B"), 2)),
            },
            "Intersect",
        ),
        (
            PhysicalOp::Except {
                left: Box::new(edge_scan(Some("A"), 1)),
                right: Box::new(edge_scan(Some("B"), 2)),
            },
            "Except",
        ),
    ] {
        let out = plan(root, None, false).explain();
        let lines: Vec<&str> = out.lines().collect();
        let at = lines.iter().position(|l| *l == name).unwrap();
        assert_eq!(lines[at + 1], "  ├─ EdgeScan (rows: ~1) [type=A]");
        assert_eq!(lines[at + 2], "  └─ EdgeScan (rows: ~2) [type=B]");
    }
}

#[test]
fn explain_tree_details_temporal_and_property_scans() {
    let scans = [
        (
            PhysicalOp::TemporalNodeScan {
                label: Some("Person".to_string()),
                valid_time: ts(5),
                transaction_time: ts(6),
            },
            format!(
                "TemporalNodeScan (vt={}, tt={}) [label=Person]",
                ts(5),
                ts(6)
            ),
        ),
        (
            PhysicalOp::TemporalNodeRangeScan {
                label: Some("Person".to_string()),
                valid_from: ts(1),
                valid_to: ts(9),
                transaction_time: ts(6),
            },
            format!(
                "TemporalNodeRangeScan (valid=[{}, {}), tt={}) [label=Person]",
                ts(1),
                ts(9),
                ts(6)
            ),
        ),
        (
            PhysicalOp::TemporalEdgeScan {
                edge_type: Some("KNOWS".to_string()),
                read_time: ReadTime::At {
                    valid_time: ts(5),
                    transaction_time: ts(6),
                },
            },
            format!("TemporalEdgeScan (vt={}, tt={}) [type=KNOWS]", ts(5), ts(6)),
        ),
        (
            PhysicalOp::SimilarToNode {
                source_node: NodeId::new(4).unwrap(),
                property_key: "embedding".to_string(),
                k: 3,
                label_filter: Some("Doc".to_string()),
            },
            "SimilarToNode (k=3) [label=Doc] [property=embedding]".to_string(),
        ),
        (
            PhysicalOp::PropertyScan {
                label: "Person".to_string(),
                key: "name".to_string(),
                value: PredicateValue::String("Ada".to_string()),
                estimated_rows: 2,
            },
            "PropertyScan (rows: ~2) [label=Person, key=name]".to_string(),
        ),
        (
            PhysicalOp::TemporalVectorSearch {
                embedding: Arc::from([0.5f32; 2].as_slice()),
                k: 4,
                timestamp: ts(8),
                property_key: Some("vec".to_string()),
            },
            format!("TemporalVectorSearch (k=4, ts={}) [property=vec]", ts(8)),
        ),
    ];
    for (op, expected) in scans {
        let out = plan(op, None, false).explain();
        assert!(
            out.lines().any(|l| l == expected),
            "missing `{expected}` in:\n{out}"
        );
    }
}

#[test]
fn explain_tree_shows_traversal_label_and_annotations_in_preorder() {
    let root = PhysicalOp::IndexedTraversal {
        input: Box::new(PhysicalOp::TemporalNodeScan {
            label: None,
            valid_time: ts(5),
            transaction_time: ts(6),
        }),
        direction: Direction::Incoming,
        labels: vec!["KNOWS".to_string()],
        min_depth: 1,
        depth: 2,
        temporal_context: None,
    };
    let annotations = vec![" [rows=10]".to_string(), " [rows=4]".to_string()];
    let out = plan(root, None, false).explain_annotated(&annotations);

    assert!(
        out.contains("IndexedTraversal (depth=2, dir=Incoming) [label=KNOWS] [rows=10]\n"),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "  └─ TemporalNodeScan (vt={}, tt={}) [rows=4]\n",
            ts(5),
            ts(6)
        )),
        "{out}"
    );
}

#[test]
fn op_explain_renders_a_temporal_edge_scan() {
    let scan = PhysicalOp::TemporalEdgeScan {
        edge_type: None,
        read_time: ReadTime::During {
            valid_range: TimeRange::new(ts(1), ts(9)).unwrap(),
            transaction_time: ts(6),
        },
    };
    assert_eq!(
        scan.explain(),
        format!(
            "TemporalEdgeScan (edge_type: None, valid=[{}, {}), tt={})",
            ts(1),
            ts(9),
            ts(6)
        )
    );
    assert!(scan.is_leaf());
    assert_eq!(scan.depth(), 1);
}

#[test]
fn op_explain_renders_scans_and_joins_with_their_keys() {
    let join = PhysicalOp::HashJoin {
        left: Box::new(PhysicalOp::TemporalNodeScan {
            label: Some("P".to_string()),
            valid_time: ts(5),
            transaction_time: ts(6),
        }),
        right: Box::new(PhysicalOp::TemporalNodeRangeScan {
            label: None,
            valid_from: ts(1),
            valid_to: ts(9),
            transaction_time: ts(6),
        }),
        left_key: "a".to_string(),
        right_key: "b".to_string(),
    };
    assert_eq!(
        join.explain(),
        format!(
            "HashJoin (a = b)\n  TemporalNodeScan (label: Some(\"P\"), vt: {}, tt: {})\n  TemporalNodeRangeScan (label: None, valid: [{}, {}), tt: {})",
            ts(5),
            ts(6),
            ts(1),
            ts(9),
            ts(6)
        )
    );

    let union = PhysicalOp::Except {
        left: Box::new(edge_scan(Some("A"), 1)),
        right: Box::new(PhysicalOp::SimilarToNode {
            source_node: NodeId::new(4).unwrap(),
            property_key: "e".to_string(),
            k: 2,
            label_filter: None,
        }),
    };
    let rendered = union.explain();
    let mut lines = rendered.lines();
    assert_eq!(lines.next(), Some("Except"));
    assert_eq!(
        lines.next(),
        Some("  EdgeScan (edge_type: Some(\"A\"), est_rows: 1)")
    );
    let similar = lines.next().unwrap();
    assert!(
        similar.starts_with("  SimilarToNode (source: "),
        "{similar}"
    );
    assert!(
        similar.ends_with(", prop: e, k: 2, label: None)"),
        "{similar}"
    );
}

#[test]
fn op_explain_shows_traversal_as_of_context() {
    let traversal = PhysicalOp::IndexedTraversal {
        input: Box::new(PhysicalOp::Empty),
        direction: Direction::Outgoing,
        labels: vec![],
        min_depth: 1,
        depth: 1,
        temporal_context: Some(ReadTime::At {
            valid_time: ts(3),
            transaction_time: ts(4),
        }),
    };
    let out = traversal.explain();
    assert!(
        out.contains(&format!(", as_of: ({}, {})", ts(3), ts(4))),
        "{out}"
    );
}

#[test]
fn explain_shows_a_range_lookup_and_traversal() {
    let valid_range = crate::core::TimeRange::new(ts(1), ts(2)).unwrap();
    let lookup = PhysicalOp::TemporalNodeRangeLookup {
        node_ids: vec![NodeId::new(7).unwrap()],
        valid_range,
        transaction_time: ts(3),
    };
    assert!(lookup.is_leaf());
    let root = PhysicalOp::IndexedTraversal {
        input: Box::new(lookup),
        direction: Direction::Outgoing,
        labels: Vec::new(),
        min_depth: 1,
        depth: 1,
        temporal_context: Some(ReadTime::During {
            valid_range,
            transaction_time: ts(3),
        }),
    };
    assert_eq!(root.depth(), 2);

    let range = format!("valid: [{}, {}), tt: {}", ts(1), ts(2), ts(3));
    let out = root.explain();
    assert!(out.contains(&format!("depth: 1..1, {range})")), "{out}");
    assert!(
        out.contains(&format!("TemporalNodeRangeLookup (nodes: 1, {range})")),
        "{out}"
    );

    let out = plan(root, None, false).explain();
    let want = format!(
        "TemporalNodeRangeLookup (rows: 1, valid=[{}, {}), tt={})",
        ts(1),
        ts(2),
        ts(3)
    );
    assert!(out.contains(&want), "{out}");
}

#[test]
fn explain_shows_each_variable_step() {
    use crate::query::ir::VariableOp;

    let root = PhysicalOp::Variables {
        input: Box::new(edge_scan(None, 1)),
        op: VariableOp::Save("a".to_string()),
    };
    assert_eq!(root.depth(), 2);
    let text = plan(root, None, false).explain();
    assert!(text.contains(r#"Variables (Save("a"))"#), "{text}");
    assert!(text.contains("EdgeScan"), "{text}");
}

#[test]
fn explain_exact_vector_search_names_its_metric_and_input() {
    let plan = PhysicalOp::ExactVectorSearch {
        input: Box::new(PhysicalOp::NodeScan {
            label: None,
            estimated_rows: 7,
        }),
        embedding: std::sync::Arc::from([1.0_f32, 0.0]),
        k: 3,
        property_key: "vec".to_string(),
        metric: crate::core::vector::DistanceMetric::Euclidean,
    };
    let text = plan.explain();
    assert!(
        text.starts_with("ExactVectorSearch (k: 3, metric: euclidean, prop: vec)\n"),
        "{text}"
    );
    assert!(text.contains("NodeScan"), "{text}");
    assert!(!plan.is_leaf());
    assert_eq!(plan.depth(), 2);
}
