//! Cursor paging (`use_cursor` / `cursor`) for `list_nodes`,
//! `find_nodes_at_time`, `traverse` and the adjacency tools after the move to
//! `ToolResult`: every page of a scan, token errors, first-page argument
//! errors, and the live-cursor cap.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::config::{AletheiaDBConfig, HistoricalConfigBuilder};
use crate::core::PropertyMapBuilder;
use crate::core::id::NodeId;
use crate::db::AletheiaDB;
use crate::test_utils::create_test_db_with_config;

const AT: &str = "2100-01-01T00:00:00Z";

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

fn err(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let (value, is_error) = call(server, tool, args);
    assert!(is_error, "{tool} should fail: {value}");
    value
}

fn code(value: &Value) -> &str {
    value["error"]["code"].as_str().unwrap_or_default()
}

/// Five `Person` nodes (n = 0..5) in a chain, each -KNOWS-> the next.
fn seed(db: &AletheiaDB) -> Vec<NodeId> {
    let ids: Vec<NodeId> = (0..5_i64)
        .map(|n| {
            db.create_node(
                "Person",
                PropertyMapBuilder::new()
                    .insert("n", n)
                    .insert("k", 1_i64)
                    .build(),
            )
            .expect("node")
        })
        .collect();
    for pair in ids.windows(2) {
        db.create_edge(pair[0], pair[1], "KNOWS", Default::default())
            .expect("edge");
    }
    ids
}

/// Page a scan to the end: returns every id in `rows[*].id_path` and the
/// number of pages.
fn drain(
    server: &AletheiaMcpServer,
    tool: &str,
    first: Value,
    rows: &str,
    id: impl Fn(&Value) -> u64,
) -> (Vec<u64>, usize) {
    let mut page = ok(server, tool, first);
    let mut ids = Vec::new();
    let mut pages = 1;
    loop {
        assert_eq!(page["paging"], "cursor", "{page}");
        assert!(page["snapshot_valid_time"].is_string(), "{page}");
        ids.extend(page[rows].as_array().expect("rows").iter().map(&id));
        let Some(token) = page["cursor"].as_str() else {
            assert_eq!(page["has_more"], false, "{page}");
            break;
        };
        assert!(page["cursor_ttl_seconds"].is_u64(), "{page}");
        page = ok(server, tool, json!({"cursor": token}));
        pages += 1;
    }
    (ids, pages)
}

fn node_id(row: &Value) -> u64 {
    row["id"].as_u64().expect("node id")
}

#[test]
fn node_scans_page_every_node_exactly_once() {
    let (db, server) = setup();
    let ids = seed(&db);
    let all: Vec<u64> = ids.iter().map(|id| id.as_u64()).collect();

    let (seen, pages) = drain(
        &server,
        "list_nodes",
        json!({"label": "Person", "use_cursor": true, "limit": 2, "include_vectors": true}),
        "nodes",
        node_id,
    );
    assert_eq!(seen, all);
    assert_eq!(pages, 3);

    let (seen, pages) = drain(
        &server,
        "list_nodes",
        json!({"label": "Person", "use_cursor": true, "limit": 2,
               "property_key": "k", "property_value": 1}),
        "nodes",
        node_id,
    );
    assert_eq!(seen, all);
    assert_eq!(pages, 3);

    let (seen, _) = drain(
        &server,
        "find_nodes_at_time",
        json!({"label": "Person", "valid_time": AT, "use_cursor": true, "limit": 4}),
        "nodes",
        node_id,
    );
    assert_eq!(seen, all);

    let (seen, pages) = drain(
        &server,
        "find_nodes_at_time",
        json!({"label": "Person", "valid_time": AT, "transaction_time": AT,
               "use_cursor": true, "property_key": "n", "property_value": 3}),
        "nodes",
        node_id,
    );
    assert_eq!(seen, vec![ids[3].as_u64()]);
    assert_eq!(pages, 1);
}

#[test]
fn traverse_and_adjacency_scans_page_to_the_end() {
    let (db, server) = setup();
    let ids = seed(&db);
    let hub = ids[0];
    for &other in &ids[2..] {
        db.create_edge(hub, other, "KNOWS", Default::default())
            .expect("fan-out edge");
    }

    let (seen, pages) = drain(
        &server,
        "traverse",
        json!({"start_node_id": hub.as_u64(), "edge_label": "KNOWS", "depth": 4,
               "use_cursor": true, "limit": 1}),
        "results",
        |row| row["node"]["id"].as_u64().expect("id"),
    );
    let unique: BTreeSet<u64> = seen.iter().copied().collect();
    assert_eq!(unique.len(), 4, "{seen:?}");
    assert_eq!(seen.len(), 4, "{seen:?}");
    assert!(pages >= 4);

    let (seen, _) = drain(
        &server,
        "traverse",
        json!({"start_node_id": hub.as_u64(), "edge_label": "KNOWS",
               "as_of_valid_time": AT, "use_cursor": true, "limit": 10}),
        "results",
        |row| row["node"]["id"].as_u64().expect("id"),
    );
    assert_eq!(seen.len(), 4, "{seen:?}");

    let edge_id = |row: &Value| row["id"].as_u64().expect("edge id");
    let (seen, pages) = drain(
        &server,
        "get_outgoing_edges",
        json!({"node_id": hub.as_u64(), "use_cursor": true, "limit": 2, "label": "KNOWS"}),
        "edges",
        edge_id,
    );
    assert_eq!(seen.len(), 4);
    assert_eq!(pages, 2);
    let (seen, _) = drain(
        &server,
        "get_incoming_edges",
        json!({"node_id": ids[2].as_u64(), "use_cursor": true, "limit": 1}),
        "edges",
        edge_id,
    );
    assert_eq!(seen.len(), 2);
    let (seen, _) = drain(
        &server,
        "get_outgoing_edges",
        json!({"node_id": hub.as_u64(), "use_cursor": true, "label": "LIKES"}),
        "edges",
        edge_id,
    );
    assert!(seen.is_empty());
}

#[test]
fn a_bad_or_foreign_token_is_refused_by_every_cursor_tool() {
    let (db, server) = setup();
    let ids = seed(&db);
    let first = ok(
        &server,
        "list_nodes",
        json!({"label": "Person", "use_cursor": true, "limit": 1}),
    );
    let list_token = first["cursor"].as_str().expect("token").to_owned();
    for tool in [
        "find_nodes_at_time",
        "traverse",
        "get_outgoing_edges",
        "get_incoming_edges",
    ] {
        let v = err(&server, tool, json!({"cursor": list_token}));
        assert_eq!(code(&v), "INVALID_ARGUMENT", "{tool}: {v}");
    }
    let v = err(&server, "list_nodes", json!({"cursor": "garbage"}));
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
    assert!(!ids.is_empty());
}

#[test]
fn first_page_arguments_are_validated() {
    let (db, server) = setup();
    seed(&db);
    let cases = [
        (
            "list_nodes",
            json!({"use_cursor": true, "label": "Person", "property_key": "n"}),
            "Both 'property_key' and 'property_value' are required together",
        ),
        (
            "list_nodes",
            json!({"use_cursor": true}),
            "Cursor paging requires 'label'",
        ),
        (
            "list_nodes",
            json!({"use_cursor": true, "label": "Person", "property_key": "n",
                   "property_value": {"a": 1}}),
            "Unsupported property_value type",
        ),
        (
            "find_nodes_at_time",
            json!({"use_cursor": true, "label": "Person", "valid_time": AT,
                   "property_value": 1}),
            "Both 'property_key' and 'property_value' are required together",
        ),
        (
            "find_nodes_at_time",
            json!({"use_cursor": true, "label": "Person", "valid_time": "soon"}),
            "Invalid valid_time: ",
        ),
        (
            "find_nodes_at_time",
            json!({"use_cursor": true, "label": "Person", "valid_time": AT,
                   "transaction_time": "soon"}),
            "Invalid transaction_time: ",
        ),
        (
            "traverse",
            json!({"use_cursor": true, "start_node_id": u64::MAX, "edge_label": "KNOWS"}),
            "",
        ),
        (
            "traverse",
            json!({"use_cursor": true, "start_node_id": 1, "edge_label": "KNOWS",
                   "as_of_valid_time": "soon"}),
            "",
        ),
        (
            "get_outgoing_edges",
            json!({"use_cursor": true, "node_id": u64::MAX}),
            "",
        ),
    ];
    for (tool, args, prefix) in cases {
        let v = err(&server, tool, args.clone());
        assert_eq!(code(&v), "INVALID_ARGUMENT", "{tool} {args}: {v}");
        let message = v["error"]["message"].as_str().unwrap_or_default();
        assert!(message.starts_with(prefix), "{tool} {args}: {message}");
    }
}

#[test]
fn the_live_cursor_cap_refuses_a_new_scan() {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let ids = seed(&db);
    let hub = ids[0].as_u64();
    db.create_edge(ids[0], ids[2], "KNOWS", Default::default())
        .expect("second hub edge");
    let server =
        AletheiaMcpServer::new(Arc::clone(&db)).with_cursor_config(Duration::from_secs(60), 1);
    // The one open scan holds the only slot.
    let open = ok(
        &server,
        "list_nodes",
        json!({"label": "Person", "use_cursor": true, "limit": 1}),
    );
    assert!(open["cursor"].is_string(), "{open}");

    let cases = [
        (
            "list_nodes",
            json!({"label": "Person", "use_cursor": true, "limit": 1}),
        ),
        (
            "find_nodes_at_time",
            json!({"label": "Person", "valid_time": AT, "use_cursor": true, "limit": 1}),
        ),
        (
            "traverse",
            json!({"start_node_id": hub, "edge_label": "KNOWS", "depth": 3,
                   "use_cursor": true, "limit": 1}),
        ),
        (
            "get_outgoing_edges",
            json!({"node_id": hub, "use_cursor": true, "limit": 1}),
        ),
    ];
    for (tool, args) in cases {
        let v = err(&server, tool, args);
        assert_eq!(code(&v), "FAILED_PRECONDITION", "{tool}: {v}");
    }
    // A page that needs no continuation issues no cursor, so the cap does
    // not apply.
    let v = ok(
        &server,
        "get_outgoing_edges",
        json!({"node_id": hub, "use_cursor": true, "limit": 5}),
    );
    assert_eq!(v["has_more"], false);
    // Continuing the open scan reuses its slot.
    let token = open["cursor"].as_str().expect("token");
    ok(&server, "list_nodes", json!({"cursor": token}));
}

/// A scan larger than the candidate cap goes on past it. `total_matching` and
/// `sampled` describe the first page's count, and stay the same on every page.
#[test]
fn a_node_scan_pages_past_the_candidate_cap() {
    let config = AletheiaDBConfig::builder()
        .historical(
            HistoricalConfigBuilder::new()
                .max_schema_as_of_entities(4)
                .build(),
        )
        .build();
    let (_dir, db) = create_test_db_with_config(config).expect("db");
    let db = Arc::new(db);
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    // Six nodes that do not match, then five that do: the first page reads
    // only the former.
    for _ in 0..6 {
        db.create_node("Other", Default::default()).expect("node");
    }
    let all: Vec<u64> = seed(&db).iter().map(|id| id.as_u64()).collect();
    for limit in 1..=6 {
        let first = json!({"label": "Person", "use_cursor": true, "limit": limit});
        let (seen, _) = drain(&server, "list_nodes", first, "nodes", node_id);
        assert_eq!(seen, all, "limit {limit}");
    }

    let first = json!({"label": "Person", "use_cursor": true, "limit": 2});
    let page = ok(&server, "list_nodes", first);
    assert_eq!(page["count"], 0, "{page}");
    assert_eq!(page["total_matching"], 0, "{page}");
    assert_eq!(page["sampled"], true, "{page}");
    let next = ok(&server, "list_nodes", json!({"cursor": page["cursor"]}));
    assert_eq!(next["total_matching"], 0, "{next}");
    assert_eq!(next["sampled"], true, "{next}");
}

/// Later pages report the total that the first page counted.
#[test]
fn every_page_reports_the_same_total() {
    let (db, server) = setup();
    let ids = seed(&db);
    for &other in &ids[2..] {
        db.create_edge(ids[0], other, "KNOWS", Default::default())
            .expect("edge");
    }
    for (tool, first, total) in [
        ("list_nodes", json!({"label": "Person"}), 5),
        ("get_outgoing_edges", json!({"node_id": ids[0].as_u64()}), 4),
    ] {
        let mut args = first;
        args["use_cursor"] = json!(true);
        args["limit"] = json!(1);
        for _ in 0..total {
            let page = ok(&server, tool, args);
            assert_eq!(page["total_matching"], total, "{tool}: {page}");
            assert_eq!(page["count"], 1, "{tool}: {page}");
            args = json!({"cursor": page["cursor"]});
        }
    }
}
