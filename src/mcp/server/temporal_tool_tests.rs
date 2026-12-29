//! The point-in-time, history, diff and extent tools after the move to
//! typed `run_*` functions: argument errors, NOT_FOUND, and parity between
//! the typed public wrappers and the JSON dispatch path.

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::core::id::{EdgeId, NodeId};
use crate::core::{PropertyMap, PropertyMapBuilder};
use crate::db::AletheiaDB;

const NOW_ISH: &str = "2099-01-01T00:00:00Z";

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

fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("tool output is JSON")
}

fn code(value: &Value) -> &str {
    value["error"]["code"].as_str().unwrap_or_default()
}

fn props(n: i64) -> PropertyMap {
    PropertyMapBuilder::new().insert("n", n).build()
}

/// A node and an edge, each written twice.
fn seed(db: &AletheiaDB) -> (NodeId, EdgeId) {
    let a = db.create_node("Doc", props(1)).expect("node a");
    let b = db.create_node("Doc", props(1)).expect("node b");
    let e = db.create_edge(a, b, "CITES", props(1)).expect("edge");
    db.update_node_with_valid_time(a, props(2), None)
        .expect("update node");
    db.update_edge_with_valid_time(e, props(2), None)
        .expect("update edge");
    (a, e)
}

#[test]
fn point_in_time_tools_read_the_current_state() {
    let (db, server) = setup();
    let (a, e) = seed(&db);
    let (a, e) = (a.as_u64(), e.as_u64());

    let v = ok(
        &server,
        "get_node_at_time",
        json!({"node_id": a, "valid_time": NOW_ISH}),
    );
    assert_eq!(v["node"]["properties"]["n"], 2, "{v}");
    assert_eq!(v["valid_time"], NOW_ISH);

    let v = ok(
        &server,
        "get_edge_at_time",
        json!({"edge_id": e, "valid_time": NOW_ISH}),
    );
    assert_eq!(v["edge"]["properties"]["n"], 2, "{v}");

    let v = ok(
        &server,
        "get_node_at_valid_time",
        json!({"node_id": a, "valid_time": NOW_ISH}),
    );
    assert_eq!(v["node"]["properties"]["n"], 2, "{v}");

    let v = ok(
        &server,
        "get_edge_at_valid_time",
        json!({"edge_id": e, "valid_time": NOW_ISH}),
    );
    assert_eq!(v["edge"]["properties"]["n"], 2, "{v}");

    let v = ok(
        &server,
        "get_node_at_transaction_time",
        json!({"node_id": a, "transaction_time": NOW_ISH}),
    );
    assert_eq!(v["node"]["properties"]["n"], 2, "{v}");
    assert_eq!(v["transaction_time"], NOW_ISH);

    let v = ok(
        &server,
        "get_edge_at_transaction_time",
        json!({"edge_id": e, "transaction_time": NOW_ISH}),
    );
    assert_eq!(v["edge"]["properties"]["n"], 2, "{v}");
}

#[test]
fn history_and_diff_tools_walk_the_versions() {
    let (db, server) = setup();
    let (a, e) = seed(&db);

    for (tool, id_key, id) in [
        ("get_node_history", "node_id", a.as_u64()),
        ("get_edge_history", "edge_id", e.as_u64()),
    ] {
        let history = ok(&server, tool, json!({ id_key: id }));
        assert_eq!(history[id_key], id);
        assert_eq!(history["version_count"], 2, "{history}");
        let versions = history["versions"].as_array().expect("versions");
        let (from, to) = (&versions[0]["version_id"], &versions[1]["version_id"]);

        let diff_tool = if id_key == "node_id" {
            "diff_node_versions"
        } else {
            "diff_edge_versions"
        };
        let diff = ok(
            &server,
            diff_tool,
            json!({ id_key: id, "from_version": from, "to_version": to }),
        );
        assert!(diff.to_string().contains('n'), "{diff_tool}: {diff}");

        let (value, is_error) = call(
            &server,
            diff_tool,
            json!({ id_key: id, "from_version": u64::MAX, "to_version": to }),
        );
        assert!(is_error, "{diff_tool}");
        assert_eq!(code(&value), "INVALID_ARGUMENT", "{value}");

        let (value, is_error) = call(
            &server,
            diff_tool,
            json!({ id_key: id, "from_version": from, "to_version": u64::MAX }),
        );
        assert!(is_error, "{diff_tool}");
        assert_eq!(code(&value), "INVALID_ARGUMENT", "{value}");
    }
}

#[test]
fn temporal_tools_reject_unparseable_times() {
    let (db, server) = setup();
    let (a, e) = seed(&db);
    let (a, e) = (a.as_u64(), e.as_u64());
    for (tool, args) in [
        (
            "get_node_at_time",
            json!({"node_id": a, "valid_time": "later"}),
        ),
        (
            "get_node_at_time",
            json!({"node_id": a, "valid_time": NOW_ISH, "transaction_time": "later"}),
        ),
        (
            "get_edge_at_time",
            json!({"edge_id": e, "valid_time": "later"}),
        ),
        (
            "get_edge_at_time",
            json!({"edge_id": e, "valid_time": NOW_ISH, "transaction_time": "later"}),
        ),
        (
            "get_node_at_valid_time",
            json!({"node_id": a, "valid_time": "later"}),
        ),
        (
            "get_edge_at_valid_time",
            json!({"edge_id": e, "valid_time": "later"}),
        ),
        (
            "get_node_at_transaction_time",
            json!({"node_id": a, "transaction_time": "later"}),
        ),
        (
            "get_edge_at_transaction_time",
            json!({"edge_id": e, "transaction_time": "later"}),
        ),
    ] {
        let (value, is_error) = call(&server, tool, args);
        assert!(is_error, "{tool}");
        assert_eq!(code(&value), "INVALID_ARGUMENT", "{tool}: {value}");
        let message = value["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("later"), "{tool}: {message}");
    }
}

#[test]
fn temporal_tools_report_bad_and_missing_ids() {
    let (_db, server) = setup();
    for (tool, key, extra) in [
        (
            "get_node_at_time",
            "node_id",
            json!({"valid_time": NOW_ISH}),
        ),
        (
            "get_edge_at_time",
            "edge_id",
            json!({"valid_time": NOW_ISH}),
        ),
        (
            "get_node_at_valid_time",
            "node_id",
            json!({"valid_time": NOW_ISH}),
        ),
        (
            "get_edge_at_valid_time",
            "edge_id",
            json!({"valid_time": NOW_ISH}),
        ),
        (
            "get_node_at_transaction_time",
            "node_id",
            json!({"transaction_time": NOW_ISH}),
        ),
        (
            "get_edge_at_transaction_time",
            "edge_id",
            json!({"transaction_time": NOW_ISH}),
        ),
        ("get_node_history", "node_id", json!({})),
        ("get_edge_history", "edge_id", json!({})),
        (
            "diff_node_versions",
            "node_id",
            json!({"from_version": 1, "to_version": 2}),
        ),
        (
            "diff_edge_versions",
            "edge_id",
            json!({"from_version": 1, "to_version": 2}),
        ),
    ] {
        for (id, expected) in [
            (json!(u64::MAX), "INVALID_ARGUMENT"),
            (json!(4242), "NOT_FOUND"),
        ] {
            let mut args = extra.clone();
            args[key] = id;
            let (value, is_error) = call(&server, tool, args);
            assert!(is_error, "{tool}");
            assert_eq!(code(&value), expected, "{tool}: {value}");
        }
        let (value, _) = call(&server, tool, json!({ key: "x" }));
        let message = value["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.starts_with("Invalid arguments: "),
            "{tool}: {message}"
        );
    }
}

#[test]
fn temporal_extent_accepts_null_arguments_and_by_label() {
    let (db, server) = setup();
    seed(&db);
    let plain = ok(&server, "temporal_extent", Value::Null);
    assert!(plain.get("valid_time").is_some(), "{plain}");
    let by_label = ok(&server, "temporal_extent", json!({"by_label": true}));
    assert!(by_label.to_string().contains("Doc"), "{by_label}");
    let (value, is_error) = call(&server, "temporal_extent", json!({"by_label": "yes"}));
    assert!(is_error);
    assert_eq!(code(&value), "INVALID_ARGUMENT");
}

/// The typed wrappers call `run_*` directly; their output must match the
/// JSON dispatch path for the same request.
#[test]
fn typed_wrappers_match_the_dispatch_path() {
    let (db, server) = setup();
    let (a, e) = seed(&db);
    let (a, e) = (a.as_u64(), e.as_u64());

    let args = json!({"node_id": a, "valid_time": NOW_ISH, "transaction_time": NOW_ISH});
    let typed = parse(&server.get_node_at_time(serde_json::from_value(args.clone()).expect("req")));
    assert_eq!(
        typed["node"]["properties"],
        ok(&server, "get_node_at_time", args)["node"]["properties"]
    );

    let args = json!({"edge_id": e, "valid_time": NOW_ISH, "transaction_time": NOW_ISH});
    let typed = parse(&server.get_edge_at_time(serde_json::from_value(args.clone()).expect("req")));
    assert_eq!(
        typed["edge"]["properties"],
        ok(&server, "get_edge_at_time", args)["edge"]["properties"]
    );

    let args = json!({"node_id": a});
    let typed = parse(&server.get_node_history(serde_json::from_value(args.clone()).expect("req")));
    assert_eq!(typed, ok(&server, "get_node_history", args));

    let args = json!({"edge_id": e});
    let typed = parse(&server.get_edge_history(serde_json::from_value(args.clone()).expect("req")));
    assert_eq!(typed, ok(&server, "get_edge_history", args));

    let args = json!({"by_label": true});
    let typed = parse(&server.temporal_extent(serde_json::from_value(args.clone()).expect("req")));
    assert_eq!(typed, ok(&server, "temporal_extent", args));

    let args = json!({"node_id": 4242});
    let typed = parse(&server.get_node_history(serde_json::from_value(args.clone()).expect("req")));
    assert_eq!(typed, call(&server, "get_node_history", args).0);
}

// ---------------------------------------------------------------------------
// Point-in-time NOT_FOUND for an entity that exists at other times
// ---------------------------------------------------------------------------

/// 2024-03-01T00:00:00Z, in microseconds since the epoch.
const MARCH_2024: i64 = 1_709_251_200_000_000;
const MARCH_2024_RFC3339: &str = "2024-03-01T00:00:00.000000Z";
/// Before every entity in [`seed_backdated`] was valid.
const JANUARY_2024: &str = "2024-01-15T00:00:00Z";
/// Before every entity in [`seed_backdated`] was recorded.
const YEAR_2000: &str = "2000-01-01T00:00:00Z";

/// A node and an edge whose valid time starts at [`MARCH_2024`].
fn seed_backdated(db: &AletheiaDB) -> (u64, u64) {
    let from = Some(crate::core::temporal::Timestamp::from(MARCH_2024));
    let a = db
        .create_node_with_valid_time("Person", props(1), from)
        .expect("node a");
    let b = db
        .create_node_with_valid_time("Person", props(1), from)
        .expect("node b");
    let e = db
        .create_edge_with_valid_time(a, b, "KNOWS", props(1), from)
        .expect("edge");
    (a.as_u64(), e.as_u64())
}

/// Every point-in-time tool, with arguments that ask for a coordinate at
/// which the backdated entity has no version.
fn before_creation_cases(a: u64, e: u64) -> Vec<(&'static str, Value, &'static str)> {
    vec![
        (
            "get_node_at_time",
            json!({"node_id": a, "valid_time": JANUARY_2024}),
            "get_node_history",
        ),
        (
            "get_node_at_valid_time",
            json!({"node_id": a, "valid_time": JANUARY_2024}),
            "get_node_history",
        ),
        (
            "get_node_at_transaction_time",
            json!({"node_id": a, "transaction_time": YEAR_2000}),
            "get_node_history",
        ),
        (
            "get_edge_at_time",
            json!({"edge_id": e, "valid_time": JANUARY_2024}),
            "get_edge_history",
        ),
        (
            "get_edge_at_valid_time",
            json!({"edge_id": e, "valid_time": JANUARY_2024}),
            "get_edge_history",
        ),
        (
            "get_edge_at_transaction_time",
            json!({"edge_id": e, "transaction_time": YEAR_2000}),
            "get_edge_history",
        ),
    ]
}

/// Wayfinder baseline: an agent asked "where was Ada on 2024-01-15?" got
/// `Node not found: Node(0)` for a node that exists from 2024-03-01, the same
/// text as for an id that never existed. In 5 of 5 agent task runs the agent
/// spent an extra `get_node_history` call to learn why. The error must say the
/// entity exists, where its recorded time starts, and which tool lists it.
#[test]
fn point_in_time_not_found_says_the_entity_exists_and_when_it_starts() {
    let (db, server) = setup();
    let (a, e) = seed_backdated(&db);

    for (tool, args, history_tool) in before_creation_cases(a, e) {
        let (value, is_error) = call(&server, tool, args);
        assert!(is_error, "{tool}: {value}");
        assert_eq!(code(&value), "NOT_FOUND", "{tool}: {value}");
        assert_eq!(value["error"]["retriable"], false, "{tool}: {value}");

        let details = &value["error"]["details"];
        assert_eq!(details["reason"], "no_version_at_time", "{tool}: {value}");
        assert_eq!(
            details["earliest_valid_from"], MARCH_2024_RFC3339,
            "{tool}: {value}"
        );
        assert!(
            details["earliest_transaction_from"].is_string(),
            "{tool}: {value}"
        );
        assert_eq!(details["history_tool"], history_tool, "{tool}: {value}");
        let id_key = if history_tool == "get_node_history" {
            ("node_id", a)
        } else {
            ("edge_id", e)
        };
        assert_eq!(details[id_key.0], id_key.1, "{tool}: {value}");

        let message = value["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("exists"), "{tool}: {message}");
        assert!(message.contains(MARCH_2024_RFC3339), "{tool}: {message}");
        assert!(message.contains(history_tool), "{tool}: {message}");
    }
}

/// An id that never existed keeps the plain NOT_FOUND: no `details`, and the
/// message does not claim the entity exists.
#[test]
fn point_in_time_not_found_for_an_unknown_id_stays_plain() {
    let (db, server) = setup();
    seed_backdated(&db);

    for (tool, args, _) in before_creation_cases(4242, 4242) {
        let (value, is_error) = call(&server, tool, args);
        assert!(is_error, "{tool}: {value}");
        assert_eq!(code(&value), "NOT_FOUND", "{tool}: {value}");
        assert!(value["error"].get("details").is_none(), "{tool}: {value}");
        let message = value["error"]["message"].as_str().unwrap_or_default();
        assert!(!message.contains("exists"), "{tool}: {message}");
    }
}

/// A node outside the caller's namespace scope stays a plain NOT_FOUND: the
/// hint must not point at a node the scoped read refuses to show. Inside the
/// scope, the hint applies.
#[test]
fn point_in_time_not_found_hint_respects_the_namespace_scope() {
    let (db, server) = setup();
    let id = db
        .create_node_in_namespace("Person", props(1), "agent:x")
        .expect("node")
        .as_u64();

    // Out of scope (default namespace), at a time the node exists.
    let (value, is_error) = call(
        &server,
        "get_node_at_time",
        json!({"node_id": id, "valid_time": NOW_ISH}),
    );
    assert!(is_error, "{value}");
    assert_eq!(code(&value), "NOT_FOUND", "{value}");
    assert!(value["error"].get("details").is_none(), "{value}");

    // Out of scope and before the node existed: still no hint.
    let (value, _) = call(
        &server,
        "get_node_at_time",
        json!({"node_id": id, "valid_time": YEAR_2000}),
    );
    assert!(value["error"].get("details").is_none(), "{value}");

    // In scope and before the node existed: the hint applies.
    for namespace in [json!("agent:x"), json!("all")] {
        let (value, _) = call(
            &server,
            "get_edge_at_time",
            json!({"edge_id": 4242, "valid_time": YEAR_2000, "namespace": namespace}),
        );
        assert!(value["error"].get("details").is_none(), "{value}");
        let (value, _) = call(
            &server,
            "get_node_at_time",
            json!({"node_id": id, "valid_time": YEAR_2000, "namespace": namespace}),
        );
        assert_eq!(code(&value), "NOT_FOUND", "{value}");
        assert_eq!(
            value["error"]["details"]["reason"], "no_version_at_time",
            "{value}"
        );
    }
}

const Y2001: &str = "2001-01-01T00:00:00Z";
const Y2002: &str = "2002-01-01T00:00:00Z";
const Y2003: &str = "2003-01-01T00:00:00Z";
const Y2005: &str = "2005-01-01T00:00:00Z";
const Y2005_MICROS: &str = "1104537600000000";

/// A node `Person {n: 1}` true from 2001, updated to `{n: 2}` from 2002.
fn node_since_2001(server: &AletheiaMcpServer) -> Value {
    let created = ok(
        server,
        "create_node",
        json!({"label": "Person", "properties": {"n": 1}, "valid_time": Y2001}),
    );
    let id = created["id"].clone();
    ok(
        server,
        "update_node",
        json!({"node_id": id, "properties": {"n": 2}, "valid_time": Y2002}),
    );
    id
}

/// The last version in the history of node or edge `id`.
fn last_version(server: &AletheiaMcpServer, kind: &str, id: &Value) -> Value {
    let args = json!({format!("{kind}_id"): id});
    let history = ok(server, &format!("get_{kind}_history"), args);
    let versions = history["versions"].as_array().expect("versions");
    versions.last().expect("a version").clone()
}

/// Issue #4265: a retraction records who said that the fact ended, on the node
/// and on each edge that ends with it. The versions before it keep their own.
#[test]
fn a_retraction_stores_its_provenance() {
    let (_db, server) = setup();
    let node = |n: i64| {
        let args = json!({"label": "Person", "properties": {"n": n}, "valid_time": Y2001,
                          "provenance": {"source": "offer letter"}});
        ok(&server, "create_node", args)["id"].clone()
    };
    let edge = |source: &Value, target: &Value| {
        let args = json!({"source_id": source, "target_id": target, "label": "KNOWS",
                          "valid_time": Y2001});
        ok(&server, "create_edge", args)["id"].clone()
    };
    let (ada, bob) = (node(1), node(2));
    let (alone, attached) = (edge(&ada, &bob), edge(&bob, &ada));
    let exit = json!({"source": "exit interview", "confidence": 0.5, "note": "n",
                      "correlation_id": "c"});

    ok(
        &server,
        "retract_edge",
        json!({"edge_id": alone, "valid_time": Y2003, "provenance": exit}),
    );
    let last = last_version(&server, "edge", &alone);
    assert_eq!(last["provenance"], exit, "{last}");

    let retract = json!({"node_id": ada, "valid_time": Y2005, "detach": true, "provenance": exit});
    let result = ok(&server, "retract_node", retract);
    assert_eq!(result["edges_retracted"], 1, "{result}");
    for (kind, id) in [("node", &ada), ("edge", &attached)] {
        let last = last_version(&server, kind, id);
        assert_eq!(last["provenance"], exit, "{kind}: {last}");
    }
    let history = ok(&server, "get_node_history", json!({"node_id": ada}));
    assert_eq!(
        history["versions"][0]["provenance"],
        json!({"source": "offer letter"}),
        "{history}"
    );

    // A node with no edges takes the other path through the tool.
    ok(
        &server,
        "retract_node",
        json!({"node_id": bob, "valid_time": Y2005, "provenance": exit}),
    );
    let last = last_version(&server, "node", &bob);
    assert_eq!(last["provenance"], exit, "{last}");
}

/// An invalid bundle retracts nothing.
#[test]
fn a_retraction_with_an_invalid_confidence_writes_nothing() {
    let (_db, server) = setup();
    let id = node_since_2001(&server);
    let args = json!({"node_id": id, "provenance": {"confidence": 1.5}});
    let (value, is_error) = call(&server, "retract_node", args);
    assert!(is_error, "{value}");
    assert_eq!(code(&value), "INVALID_ARGUMENT", "{value}");
    ok(&server, "get_node", json!({"node_id": id}));
}

/// Issue #4002: a delete withdraws the fact from every valid time, whatever
/// its `valid_time`. A retraction ends it, so reads before the end still
/// return it, including the slices from before an update.
#[test]
fn delete_withdraws_a_node_and_retract_ends_it() {
    let (_db, server) = setup();
    let deleted = node_since_2001(&server);
    let retracted = node_since_2001(&server);
    ok(
        &server,
        "delete_node",
        json!({"node_id": deleted, "valid_time": Y2005}),
    );
    ok(
        &server,
        "retract_node",
        json!({"node_id": retracted, "valid_time": Y2005}),
    );

    let read = |id: &Value, at: &str| {
        call(
            &server,
            "get_node_at_valid_time",
            json!({"node_id": id, "valid_time": at}),
        )
    };
    for at in [Y2001, Y2003, Y2005, NOW_ISH] {
        assert_eq!(code(&read(&deleted, at).0), "NOT_FOUND", "deleted at {at}");
    }
    for (at, n) in [(Y2001, 1), (Y2003, 2)] {
        let (value, is_error) = read(&retracted, at);
        assert!(!is_error, "retracted at {at}: {value}");
        assert_eq!(value["node"]["properties"]["n"], n, "{value}");
    }
    assert_eq!(code(&read(&retracted, Y2005).0), "NOT_FOUND");

    // The delete's `valid_time` is recorded on the tombstone in the history.
    let history = ok(&server, "get_node_history", json!({"node_id": deleted}));
    let last = history["versions"]
        .as_array()
        .and_then(|v| v.last())
        .expect("a tombstone version");
    for bound in ["valid_from", "valid_to"] {
        assert_eq!(last[bound], Y2005_MICROS, "{bound}: {last}");
    }

    // A delete cannot be turned into a retraction afterwards.
    let late = ok(
        &server,
        "retract_node",
        json!({"node_id": deleted, "valid_time": Y2005}),
    );
    assert_eq!(late["already_retracted"], true, "{late}");
    assert_eq!(code(&read(&deleted, Y2003).0), "NOT_FOUND");
}

/// Issue #4002, edge twin, with the traversal that reads the edges.
#[test]
fn delete_withdraws_an_edge_and_retract_ends_it() {
    let (_db, server) = setup();
    let [a, b, c] = [(); 3].map(|()| node_since_2001(&server));
    let edge = |target: &Value| {
        ok(
            &server,
            "create_edge",
            json!({"source_id": a, "target_id": target, "label": "E", "valid_time": Y2001}),
        )["id"]
            .clone()
    };
    let (deleted, retracted) = (edge(&b), edge(&c));
    ok(
        &server,
        "delete_edge",
        json!({"edge_id": deleted, "valid_time": Y2005}),
    );
    ok(
        &server,
        "retract_edge",
        json!({"edge_id": retracted, "valid_time": Y2005}),
    );

    let read = |id: &Value| {
        call(
            &server,
            "get_edge_at_valid_time",
            json!({"edge_id": id, "valid_time": Y2003}),
        )
    };
    assert_eq!(code(&read(&deleted).0), "NOT_FOUND");
    let (value, is_error) = read(&retracted);
    assert!(!is_error, "{value}");

    let reached = ok(
        &server,
        "traverse",
        json!({"start_node_id": a, "edge_label": "E", "as_of_valid_time": Y2003}),
    );
    let targets: Vec<&Value> = reached["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|r| &r["node"]["id"])
        .collect();
    assert_eq!(targets, [&c], "{reached}");
}

/// Issue #4002: the text an LLM reads must not present a delete's
/// `valid_time` as the end of the fact, and must name the tool that does that.
#[test]
fn delete_tools_point_to_retract_for_an_end_date() {
    let tools = super::tool_definitions();
    let text = |name: &str| {
        let tool = tools
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("no tool {name}"));
        let schema = serde_json::to_string(&tool.input_schema).expect("schema is JSON");
        let description = tool.description.as_deref().unwrap_or_default().to_string();
        (description, schema)
    };

    for (delete, retract) in [
        ("delete_node", "retract_node"),
        ("delete_edge", "retract_edge"),
    ] {
        let (description, schema) = text(delete);
        for part in [&description, &schema] {
            assert!(!part.contains("stopped being true"), "{delete}: {part}");
            assert!(part.contains(retract), "{delete}: {part}");
        }
        assert!(text(retract).0.contains(delete), "{retract}");
    }

    let (description, schema) = text("apply_batch");
    for part in [&description, &schema] {
        assert!(!part.contains("stopped being true"), "apply_batch: {part}");
        for retract in ["retract_node", "retract_edge"] {
            assert!(part.contains(retract), "apply_batch: {part}");
        }
    }
}
