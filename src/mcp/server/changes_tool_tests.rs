//! The `database_stats`, `list_changes` and `await_changes` tools after the
//! move to typed `run_*` functions: argument errors, paging, the catch-up and
//! timeout legs of the long-poll, and wrapper parity.

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::db::AletheiaDB;
use crate::mcp::tools::{AwaitChangesRequest, DatabaseStatsRequest, ListChangesRequest};

fn setup() -> (Arc<AletheiaDB>, AletheiaMcpServer) {
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    (db, server)
}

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

fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("tool output is JSON")
}

fn typed<T: serde::de::DeserializeOwned>(args: Value) -> T {
    serde_json::from_value(args).expect("req")
}

const WINDOW: (&str, &str) = ("1970-01-01T00:00:00Z", "2200-01-01T00:00:00Z");

fn create(server: &AletheiaMcpServer, label: &str) {
    ok(
        server,
        "create_node",
        json!({"label": label, "properties": {"n": 1}}),
    );
}

#[test]
fn database_stats_wrappers_match_the_tool() {
    let (_db, server) = setup();
    create(&server, "Doc");
    let v = ok(&server, "database_stats", json!(null));
    assert!(v["resource_limits"]["engine"].is_object(), "{v}");
    let wrapper = parse(&server.database_stats(DatabaseStatsRequest {}));
    assert_eq!(wrapper["resource_limits"], v["resource_limits"]);

    let hidden = parse(&server.database_stats_with_visibility(DatabaseStatsRequest {}, false));
    assert!(
        hidden["changefeed"].get("per_principal").is_none(),
        "{hidden}"
    );
    let shown = parse(&server.database_stats_with_visibility(DatabaseStatsRequest {}, true));
    assert!(
        shown["changefeed"].get("per_principal").is_some(),
        "{shown}"
    );

    let v = err(&server, "database_stats", json!(7));
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
}

#[test]
fn list_changes_pages_and_rejects_bad_times() {
    let (_db, server) = setup();
    create(&server, "Doc");
    create(&server, "Doc");
    create(&server, "Note");

    let args = json!({"tx_from": WINDOW.0, "tx_to": WINDOW.1});
    let all = ok(&server, "list_changes", args.clone());
    assert_eq!(all["count"], 3, "{all}");
    assert_eq!(
        parse(&server.list_changes(typed::<ListChangesRequest>(args))),
        all
    );

    let docs = ok(
        &server,
        "list_changes",
        json!({
            "tx_from": WINDOW.0,
            "tx_to": WINDOW.1,
            "label": "Doc",
            "valid_from": WINDOW.0,
            "valid_to": WINDOW.1,
            "limit": 1,
        }),
    );
    assert_eq!(docs["count"], 1, "{docs}");
    let cursor = docs["next_cursor"].as_str().expect("cursor").to_owned();
    let next = ok(
        &server,
        "list_changes",
        json!({"tx_from": WINDOW.0, "tx_to": WINDOW.1, "label": "Doc", "cursor": cursor}),
    );
    assert_eq!(next["count"], 1, "{next}");
    assert_eq!(next["changes"][0]["label"], "Doc", "{next}");

    for (args, needle) in [
        (json!({"tx_from": "x", "tx_to": WINDOW.1}), "tx_from"),
        (json!({"tx_from": WINDOW.0, "tx_to": "y"}), "tx_to"),
        (
            json!({"tx_from": WINDOW.0, "tx_to": WINDOW.1, "valid_from": "z"}),
            "valid_from",
        ),
        (
            json!({"tx_from": WINDOW.0, "tx_to": WINDOW.1, "valid_to": "z"}),
            "valid_to",
        ),
        (json!({"tx_from": WINDOW.0}), "Invalid arguments"),
    ] {
        let v = err(&server, "list_changes", args);
        assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
        assert!(v.to_string().contains(needle), "{needle}: {v}");
    }
}

#[test]
fn await_changes_times_out_then_catches_up() {
    let (_db, server) = setup();
    let empty = ok(&server, "await_changes", json!({"timeout_ms": 0}));
    assert_eq!(empty["timed_out"], true, "{empty}");
    assert_eq!(empty["count"], 0, "{empty}");
    let token = empty["resume_token"].as_str().expect("token").to_owned();

    let wrapper =
        parse(&server.await_changes(typed::<AwaitChangesRequest>(json!({"timeout_ms": 0}))));
    assert_eq!(wrapper["timed_out"], true, "{wrapper}");

    create(&server, "Doc");
    create(&server, "Note");
    let caught = ok(
        &server,
        "await_changes",
        json!({"from_token": token, "timeout_ms": 0}),
    );
    assert_eq!(caught["timed_out"], false, "{caught}");
    assert_eq!(caught["count"], 2, "{caught}");
    assert!(caught["resume_token"].is_string(), "{caught}");

    // The catch-up page is filtered by the same predicate as the live leg.
    let filtered = ok(
        &server,
        "await_changes",
        json!({
            "from_token": token,
            "timeout_ms": 0,
            "node_labels": ["Note"],
            "edge_types": ["KNOWS"],
            "change_types": ["created"],
            "limit": 1,
        }),
    );
    assert!(
        filtered["count"].as_u64().expect("count") <= 1,
        "{filtered}"
    );
    assert_eq!(filtered["has_more"], true, "{filtered}");

    let typed_catch_up = parse(&server.await_changes_for_principal(
        typed::<AwaitChangesRequest>(json!({"from_token": token, "timeout_ms": 0})),
        Some("tester".to_owned()),
    ));
    assert_eq!(typed_catch_up["count"], 2, "{typed_catch_up}");
}

#[test]
fn await_changes_async_matches_the_sync_path() {
    let (_db, server) = setup();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let v = parse(&runtime.block_on(server.await_changes_for_principal_async(
        typed::<AwaitChangesRequest>(json!({"timeout_ms": 0})),
        None,
    )));
    assert_eq!(v["timed_out"], true, "{v}");

    let bad = runtime.block_on(server.dispatch_await_changes_async(json!({"limit": "x"}), None));
    assert!(bad.is_error.unwrap_or(false));

    let bad = parse(&runtime.block_on(server.await_changes_for_principal_async(
        typed::<AwaitChangesRequest>(json!({"from_token": "garbage"})),
        None,
    )));
    assert_eq!(code(&bad), "INVALID_ARGUMENT", "{bad}");
}

#[test]
fn await_changes_rejects_bad_arguments() {
    let (_db, server) = setup();
    for (args, needle) in [
        (json!({"change_types": ["renamed"]}), "change_type"),
        (json!({"from_token": "garbage"}), "from_token"),
        (json!({"namespace": []}), ""),
        (json!({"timeout_ms": "soon"}), "Invalid arguments"),
    ] {
        let v = err(&server, "await_changes", args);
        assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
        assert!(v.to_string().contains(needle), "{needle}: {v}");
    }
}

#[test]
fn await_changes_reports_both_subscription_caps() {
    use crate::core::changefeed_subscription::ChangefeedConfig;

    let (db, server) = setup();
    db.set_changefeed_config(ChangefeedConfig {
        max_subscriptions: 1,
        buffer_capacity: 16,
        max_subscriptions_per_principal: 1,
        ..ChangefeedConfig::default()
    });
    let held = db
        .subscribe_changes_for_principal(Some("other"), crate::ChangeFilter::all())
        .expect("subscribe");

    // The global cap is transient: a retriable UNAVAILABLE with its numbers.
    let v = err(&server, "await_changes", json!({"timeout_ms": 0}));
    assert_eq!(code(&v), "UNAVAILABLE", "{v}");
    assert_eq!(v["error"]["retriable"], true, "{v}");
    assert_eq!(v["error"]["details"]["limit"], 1, "{v}");
    assert_eq!(v["error"]["details"]["current"], 1, "{v}");
    drop(held);

    // The per-principal quota goes through the shared error table.
    db.set_changefeed_config(ChangefeedConfig {
        max_subscriptions: 10,
        buffer_capacity: 16,
        max_subscriptions_per_principal: 1,
        ..ChangefeedConfig::default()
    });
    let _held = db
        .subscribe_changes_for_principal(Some("anonymous"), crate::ChangeFilter::all())
        .expect("subscribe");
    let v = err(&server, "await_changes", json!({"timeout_ms": 0}));
    assert_eq!(code(&v), "RESOURCE_EXHAUSTED", "{v}");
}
