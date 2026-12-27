//! `list_nodes`, `traverse` and `find_nodes_at_time` after the move of their
//! offset-paged paths to typed `run_*` functions: the scoped and unscoped
//! paths, argument errors, and parity between the typed public wrappers and
//! the JSON dispatch path.

use std::collections::BTreeSet;
use std::sync::Arc;

use proptest::prelude::*;
use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::core::PropertyMapBuilder;
use crate::core::id::NodeId;
use crate::db::AletheiaDB;
use crate::mcp::tools::{FindNodesAtTimeRequest, ListNodesRequest, TraverseRequest};

fn setup() -> (Arc<AletheiaDB>, AletheiaMcpServer) {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    (db, server)
}

/// Dispatch a tool by name and parse its text payload.
fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> (Value, bool) {
    let result = server.dispatch_tool(tool, args);
    let is_error = result.is_error.unwrap_or(false);
    let text = AletheiaMcpServer::extract_text(result);
    (
        serde_json::from_str(&text).expect("tool output is JSON"),
        is_error,
    )
}

fn ok(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let (value, is_error) = call(server, tool, args);
    assert!(!is_error, "{tool}: {value}");
    value
}

/// Call a tool that must fail and return its error code.
fn err_code(server: &AletheiaMcpServer, tool: &str, args: Value) -> String {
    let (value, is_error) = call(server, tool, args);
    assert!(is_error, "{tool} should fail: {value}");
    value["error"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn err_message(server: &AletheiaMcpServer, tool: &str, args: Value) -> String {
    let (value, is_error) = call(server, tool, args);
    assert!(is_error, "{tool} should fail: {value}");
    value["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("tool output is JSON")
}

/// Three `Person` nodes (n = 0, 1, 2) in a chain a -KNOWS-> b -KNOWS-> c.
fn seed(db: &AletheiaDB) -> [NodeId; 3] {
    let ids: Vec<NodeId> = (0..3_i64)
        .map(|n| {
            db.create_node("Person", PropertyMapBuilder::new().insert("n", n).build())
                .expect("node")
        })
        .collect();
    for pair in ids.windows(2) {
        db.create_edge(pair[0], pair[1], "KNOWS", Default::default())
            .expect("edge");
    }
    [ids[0], ids[1], ids[2]]
}

#[test]
fn list_nodes_pages_both_the_default_and_all_scopes() {
    let (db, server) = setup();
    seed(&db);
    for namespace in [Value::Null, json!("all")] {
        let args = |extra: Value| {
            let mut v = extra;
            v["namespace"] = namespace.clone();
            v
        };
        let v = ok(&server, "list_nodes", args(json!({})));
        assert_eq!(v["count"], 0, "{namespace}: no label lists nothing");
        assert_eq!(v["total_count"], 3, "{namespace}");

        let v = ok(
            &server,
            "list_nodes",
            args(json!({"label": "Person", "limit": 2})),
        );
        assert_eq!(v["count"], 2, "{namespace}: {v}");
        assert_eq!(v["has_more"], true, "{namespace}: {v}");

        let v = ok(
            &server,
            "list_nodes",
            args(json!({"label": "Person", "property_key": "n", "property_value": 1})),
        );
        assert_eq!(v["count"], 1, "{namespace}: {v}");
        assert_eq!(v["total_matching"], 1, "{namespace}: {v}");

        let v = ok(
            &server,
            "list_nodes",
            args(json!({"label": "Person", "provenance_source": "crm"})),
        );
        assert_eq!(
            v["count"], 0,
            "{namespace}: unattributed nodes are filtered"
        );

        let v = ok(
            &server,
            "list_nodes",
            args(
                json!({"label": "Person", "property_key": "n", "property_value": 1,
                        "provenance_source": "crm"}),
            ),
        );
        assert_eq!(v["count"], 0, "{namespace}: {v}");
        assert!(v.get("total_matching").is_none(), "{namespace}: {v}");

        assert_eq!(
            err_code(
                &server,
                "list_nodes",
                args(json!({"label": "Person", "property_key": "n", "property_value": {"a": 1}})),
            ),
            "INVALID_ARGUMENT",
            "{namespace}"
        );
    }
}

#[test]
fn list_nodes_rejects_bad_filters_and_scopes() {
    let (_db, server) = setup();
    let cases = [
        json!({"label": "Person", "property_key": "n"}),
        json!({"property_key": "n", "property_value": 1}),
        json!({"label": 5}),
        json!({"label": "Person", "provenance_source": 1}),
        json!({"namespace": 5}),
        json!({"use_cursor": true, "provenance_source": "crm"}),
        json!({"use_cursor": true, "namespace": "team"}),
    ];
    for args in cases {
        assert!(
            !err_code(&server, "list_nodes", args.clone()).is_empty(),
            "{args}"
        );
    }
    assert_eq!(
        err_message(
            &server,
            "list_nodes",
            json!({"label": "Person", "property_key": "n"})
        ),
        "Both 'property_key' and 'property_value' are required together"
    );
    assert_eq!(
        err_message(
            &server,
            "list_nodes",
            json!({"property_key": "n", "property_value": 1})
        ),
        "Property filtering requires 'label' to be specified"
    );
    assert_eq!(
        err_code(&server, "list_nodes", json!({"namespace": "missing"})),
        "NOT_FOUND"
    );
}

#[test]
fn list_nodes_in_a_named_namespace_uses_the_scoped_index() {
    let (db, server) = setup();
    seed(&db);
    db.create_node_in_namespace(
        "Person",
        PropertyMapBuilder::new().insert("n", 7_i64).build(),
        "team",
    )
    .expect("team node");
    let v = ok(
        &server,
        "list_nodes",
        json!({"label": "Person", "namespace": "team"}),
    );
    assert_eq!(v["count"], 1, "{v}");
    assert_eq!(v["nodes"][0]["properties"]["n"], 7, "{v}");
    let v = ok(&server, "list_nodes", json!({"namespace": "team"}));
    assert_eq!(v["total_count"], 1, "{v}");
}

/// `n` nodes with the ids 0 to `n - 1`, and the given edges.
fn setup_graph(n: usize, edges: &[(u64, u64)]) -> AletheiaMcpServer {
    let (db, server) = setup();
    let ids: Vec<NodeId> = (0..n)
        .map(|_| db.create_node("Person", Default::default()).expect("node"))
        .collect();
    for &(source, target) in edges {
        db.create_edge(
            ids[source as usize],
            ids[target as usize],
            "KNOWS",
            Default::default(),
        )
        .expect("edge");
    }
    server
}

/// The nodes that a walk of 1 to `depth` hops from node 0 ends on.
fn within(edges: &[(u64, u64)], direction: &str, depth: usize) -> BTreeSet<u64> {
    let mut found = BTreeSet::new();
    let mut frontier = BTreeSet::from([0]);
    for _ in 0..depth {
        let mut next = BTreeSet::new();
        for &(source, target) in edges {
            if direction != "incoming" && frontier.contains(&source) {
                next.insert(target);
            }
            if direction != "outgoing" && frontier.contains(&target) {
                next.insert(source);
            }
        }
        frontier = next;
        found.extend(&frontier);
    }
    found
}

/// The ids of every page of a `traverse` from node 0. No id can come twice.
fn traverse_ids(server: &AletheiaMcpServer, mut args: Value) -> BTreeSet<u64> {
    args["start_node_id"] = json!(0);
    args["edge_label"] = json!("KNOWS");
    let mut ids = BTreeSet::new();
    loop {
        let page = ok(server, "traverse", args.clone());
        for row in page["results"].as_array().expect("results") {
            let id = row["node"]["id"].as_u64().expect("id");
            assert!(ids.insert(id), "node {id} came twice");
        }
        if page["has_more"] != true {
            return ids;
        }
        if page["cursor"].is_string() {
            args = json!({"cursor": page["cursor"]});
        } else {
            args["offset"] = page["next_offset"].clone();
        }
    }
}

/// Issue #4247: the walk reaches 3 over 0-2-1-3 first, at the depth limit.
/// The shorter way 0-1-3 leaves one hop for 4. The reversed edges give the
/// same graph to a walk that takes the neighbors in the other order.
#[test]
fn traverse_follows_a_node_again_when_a_shorter_path_reaches_it() {
    let mut edges = [(0, 1), (0, 2), (2, 1), (1, 3), (3, 4)];
    for _ in 0..2 {
        let server = setup_graph(5, &edges);
        for mode in [
            json!({}),
            json!({"use_cursor": true}),
            json!({"as_of_valid_time": "2100-01-01T00:00:00Z"}),
        ] {
            let mut args = mode.clone();
            args["depth"] = json!(3);
            assert_eq!(
                traverse_ids(&server, args),
                BTreeSet::from([1, 2, 3, 4]),
                "{mode}"
            );
        }
        edges.reverse();
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// `traverse` returns every node within `depth` hops, once, whatever the
    /// direction, the page size and the read time.
    #[test]
    fn traverse_returns_every_node_within_its_depth(
        edges in prop::collection::vec((0..8_u64, 0..8_u64), 0..20),
        depth in 1..6_usize,
        limit in 1..10_usize,
    ) {
        let server = setup_graph(8, &edges);
        for direction in ["outgoing", "incoming", "both"] {
            let expected = within(&edges, direction, depth);
            for mode in [
                json!({}),
                json!({"use_cursor": true}),
                json!({"as_of_valid_time": "2100-01-01T00:00:00Z"}),
            ] {
                let mut args = mode.clone();
                args["depth"] = json!(depth);
                args["direction"] = json!(direction);
                args["limit"] = json!(limit);
                prop_assert_eq!(
                    &traverse_ids(&server, args), &expected, "{} {}", direction, mode
                );
            }
        }
    }
}

#[test]
fn traverse_walks_default_all_and_named_scopes() {
    let (db, server) = setup();
    let [a, _b, _c] = seed(&db);
    let start = a.as_u64();
    for namespace in [Value::Null, json!("all"), json!("default")] {
        let v = ok(
            &server,
            "traverse",
            json!({"start_node_id": start, "edge_label": "KNOWS", "depth": 2,
                   "namespace": namespace}),
        );
        assert_eq!(v["count"], 2, "{namespace}: {v}");
        let v = ok(
            &server,
            "traverse",
            json!({"start_node_id": start, "edge_label": "KNOWS", "depth": 2,
                   "provenance_source": "crm", "namespace": namespace}),
        );
        assert_eq!(v["count"], 0, "{namespace}: {v}");
    }

    let v = ok(
        &server,
        "traverse",
        json!({"start_node_id": start, "edge_label": "KNOWS", "depth": 2,
               "as_of_valid_time": "2100-01-01T00:00:00Z"}),
    );
    assert!(v["as_of_valid_time"].is_string(), "{v}");

    // A named namespace takes the boundary-enforcing scoped BFS.
    let x = db
        .create_node_in_namespace("Person", Default::default(), "team")
        .expect("x");
    let y = db
        .create_node_in_namespace("Person", Default::default(), "team")
        .expect("y");
    db.create_edge_in_namespace(x, y, "KNOWS", Default::default(), "team")
        .expect("team edge");
    for direction in ["outgoing", "both"] {
        let v = ok(
            &server,
            "traverse",
            json!({"start_node_id": x.as_u64(), "edge_label": "KNOWS",
                   "namespace": "team", "direction": direction}),
        );
        assert_eq!(v["count"], 1, "{direction}: {v}");
        assert_eq!(v["total_matching"], 1, "{direction}: {v}");
    }
    let v = ok(
        &server,
        "traverse",
        json!({"start_node_id": y.as_u64(), "edge_label": "KNOWS",
               "namespace": "team", "direction": "incoming",
               "as_of_valid_time": "2100-01-01T00:00:00Z", "provenance_source": "crm"}),
    );
    assert_eq!(v["count"], 0, "{v}");
    assert!(v["as_of_transaction_time"].is_string(), "{v}");
    assert_eq!(
        err_code(
            &server,
            "traverse",
            json!({"start_node_id": x.as_u64(), "edge_label": "KNOWS",
                   "namespace": "team", "direction": "sideways"}),
        ),
        "INVALID_ARGUMENT"
    );
    assert_eq!(
        err_code(
            &server,
            "traverse",
            json!({"start_node_id": x.as_u64(), "edge_label": "KNOWS", "namespace": "missing"}),
        ),
        "NOT_FOUND"
    );
}

#[test]
fn traverse_rejects_bad_arguments() {
    let (db, server) = setup();
    let [a, ..] = seed(&db);
    let start = a.as_u64();
    let cases = [
        json!({"start_node_id": u64::MAX, "edge_label": "KNOWS"}),
        json!({"start_node_id": "x", "edge_label": "KNOWS"}),
        json!({"start_node_id": start, "edge_label": "KNOWS", "as_of_valid_time": "soon"}),
        json!({"start_node_id": start, "edge_label": "KNOWS", "namespace": 5}),
        json!({"start_node_id": start, "edge_label": "KNOWS", "provenance_source": 1}),
        json!({"start_node_id": start, "edge_label": "KNOWS", "use_cursor": true,
               "provenance_source": "crm"}),
        json!({"start_node_id": start, "edge_label": "KNOWS", "use_cursor": true,
               "namespace": "team"}),
    ];
    for args in cases {
        assert!(
            !err_code(&server, "traverse", args.clone()).is_empty(),
            "{args}"
        );
    }
}

#[test]
fn find_nodes_at_time_resolves_labels_properties_and_scopes() {
    let (db, server) = setup();
    seed(&db);
    let at = "2100-01-01T00:00:00Z";
    for namespace in [Value::Null, json!("all")] {
        let v = ok(
            &server,
            "find_nodes_at_time",
            json!({"label": "Person", "valid_time": at, "limit": 2, "namespace": namespace}),
        );
        assert_eq!(v["count"], 2, "{namespace}: {v}");
        assert_eq!(v["total_matching"], 3, "{namespace}: {v}");
        let v = ok(
            &server,
            "find_nodes_at_time",
            json!({"label": "Person", "valid_time": at, "property_key": "n",
                   "property_value": 2, "namespace": namespace}),
        );
        assert_eq!(v["count"], 1, "{namespace}: {v}");
    }

    let cases = [
        (
            json!({"label": "Person", "valid_time": at, "property_key": "n"}),
            "INVALID_ARGUMENT",
        ),
        (
            json!({"label": "Person", "valid_time": "soon"}),
            "INVALID_ARGUMENT",
        ),
        (
            json!({"label": "Person", "valid_time": at, "transaction_time": "soon"}),
            "INVALID_ARGUMENT",
        ),
        (
            json!({"label": "Person", "valid_time": at, "property_key": "n",
                   "property_value": {"a": 1}}),
            "INVALID_ARGUMENT",
        ),
        (
            json!({"label": "Person", "valid_time": at, "namespace": 5}),
            "INVALID_ARGUMENT",
        ),
        (
            json!({"label": "Person", "valid_time": at, "namespace": "missing"}),
            "NOT_FOUND",
        ),
        (json!({"label": 1, "valid_time": at}), "INVALID_ARGUMENT"),
        (
            json!({"label": "Person", "valid_time": at, "use_cursor": true, "namespace": "team"}),
            "INVALID_ARGUMENT",
        ),
    ];
    for (args, expected) in cases {
        assert_eq!(
            err_code(&server, "find_nodes_at_time", args.clone()),
            expected,
            "{args}"
        );
    }
    assert!(
        err_message(
            &server,
            "find_nodes_at_time",
            json!({"label": "Person", "valid_time": "soon"})
        )
        .starts_with("Invalid valid_time: ")
    );
    assert!(
        err_message(
            &server,
            "find_nodes_at_time",
            json!({"label": "Person", "valid_time": at, "transaction_time": "soon"})
        )
        .starts_with("Invalid transaction_time: ")
    );
}

#[test]
fn typed_wrappers_match_the_dispatch_path() {
    let (db, server) = setup();
    let [a, ..] = seed(&db);

    let list = json!({"label": "Person", "limit": 2});
    assert_eq!(
        parse(
            &server
                .list_nodes(serde_json::from_value::<ListNodesRequest>(list.clone()).expect("req"))
        ),
        ok(&server, "list_nodes", list)
    );

    let walk = json!({"start_node_id": a.as_u64(), "edge_label": "KNOWS", "depth": 2});
    assert_eq!(
        parse(
            &server.traverse(serde_json::from_value::<TraverseRequest>(walk.clone()).expect("req"))
        ),
        ok(&server, "traverse", walk)
    );

    let find = json!({"label": "Person", "valid_time": "2100-01-01T00:00:00Z",
                      "transaction_time": "2100-01-01T00:00:00Z"});
    assert_eq!(
        parse(&server.find_nodes_at_time(
            serde_json::from_value::<FindNodesAtTimeRequest>(find.clone()).expect("req")
        )),
        ok(&server, "find_nodes_at_time", find)
    );

    let bad = TraverseRequest {
        start_node_id: u64::MAX,
        ..serde_json::from_value(json!({"start_node_id": 1, "edge_label": "KNOWS"})).expect("req")
    };
    assert_eq!(
        parse(&server.traverse(bad))["error"]["code"],
        "INVALID_ARGUMENT"
    );
}
