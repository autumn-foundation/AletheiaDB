//! The provenance filter (Issue #3348) on the daemon (Issue #4008).
//!
//! The daemon's request types did not declare `provenance_source`,
//! `provenance_sources`, `min_confidence` and `include_unattributed`, so serde
//! dropped them and every filterable read returned unfiltered facts. Each test
//! here sends the filter over REST **and** `/mcp` and compares the answer with
//! `AletheiaMcpServer::dispatch_tool_json`, which is what stdio serves.

use std::sync::Arc;

use aletheia_server::build_server_client;
use aletheiadb::AletheiaDB;
use aletheiadb::auth::{AuthMode, AuthStore};
use aletheiadb::mcp::{AletheiaMcpServer, EnableVectorIndexRequest};
use autumn_web::test::TestClient;
use serde_json::{Map, Value, json};

struct Fixture {
    client: TestClient,
    legacy: AletheiaMcpServer,
    hub: u64,
    low: u64,
}

fn create(server: &AletheiaMcpServer, tool: &str, args: Value) -> u64 {
    let out: Value = serde_json::from_str(&server.dispatch_tool_json(tool, args)).expect("json");
    out["id"]
        .as_u64()
        .unwrap_or_else(|| panic!("{tool} must return an id: {out}"))
}

/// `hub` has one edge to and one edge from each of three `C` nodes. Both the
/// node and its edges are recorded by `rumor` at 0.2 (`low`), by `paper` at
/// 0.95 (`high`), or with no provenance (`bare`).
fn fixture() -> Fixture {
    let db = Arc::new(AletheiaDB::new().expect("create db"));
    let legacy = AletheiaMcpServer::new(db.clone());
    legacy.enable_vector_index(EnableVectorIndexRequest {
        property_name: "embedding".to_string(),
        dimensions: 2,
        distance_metric: Some("cosine".to_string()),
    });
    let hub = create(
        &legacy,
        "create_node",
        json!({ "label": "Hub", "properties": {},
                "provenance": { "source": "paper", "confidence": 1.0 } }),
    );
    let mut low = 0;
    for (name, provenance) in [
        ("low", json!({ "source": "rumor", "confidence": 0.2 })),
        ("high", json!({ "source": "paper", "confidence": 0.95 })),
        ("bare", Value::Null),
    ] {
        let node = create(
            &legacy,
            "create_node",
            json!({ "label": "C", "provenance": provenance,
                    "properties": { "n": name, "embedding": [1.0, 0.5] } }),
        );
        if name == "low" {
            low = node;
        }
        for (source, target) in [(hub, node), (node, hub)] {
            create(
                &legacy,
                "create_edge",
                json!({ "source_id": source, "target_id": target, "label": "R",
                        "properties": { "n": name }, "provenance": provenance }),
            );
        }
    }
    Fixture {
        client: build_server_client(db, Arc::new(AuthStore::new()), AuthMode::Anonymous),
        legacy,
        hub,
        low,
    }
}

/// Drop the per-request fields so two answers to one question compare.
fn normalize(v: Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(k, _)| k != "trace_id")
                .map(|(k, val)| (k, normalize(val)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(normalize).collect()),
        other => other,
    }
}

/// How the daemon takes a tool's arguments.
enum Route {
    /// `GET`: the id (if any) rides in the path, the rest in the query string.
    Get {
        path: String,
        path_arg: Option<(&'static str, u64)>,
    },
    /// `POST`: a JSON body.
    Post(&'static str),
}

/// One filterable read: the tool, its stdio arguments, and its daemon route.
struct Read {
    tool: &'static str,
    /// Arguments besides the filter and the path id.
    args: Value,
    /// The stdio name and value of the id the daemon takes in the path.
    stdio_id: Option<(&'static str, u64)>,
    route: Route,
}

fn reads(fx: &Fixture) -> Vec<Read> {
    let (hub, low) = (fx.hub, fx.low);
    let by_id = |tool, path: String, path_name, id| Read {
        tool,
        args: json!({}),
        stdio_id: Some(("node_id", id)),
        route: Route::Get {
            path,
            path_arg: Some((path_name, id)),
        },
    };
    vec![
        by_id("get_node", format!("/nodes/{low}"), "id", low),
        by_id(
            "get_outgoing_edges",
            format!("/nodes/{hub}/edges/outgoing"),
            "node_id",
            hub,
        ),
        by_id(
            "get_incoming_edges",
            format!("/nodes/{hub}/edges/incoming"),
            "node_id",
            hub,
        ),
        Read {
            tool: "list_nodes",
            args: json!({ "label": "C" }),
            stdio_id: None,
            route: Route::Get {
                path: "/nodes".to_string(),
                path_arg: None,
            },
        },
        Read {
            tool: "traverse",
            args: json!({ "start_node_id": hub, "edge_label": "R" }),
            stdio_id: None,
            route: Route::Get {
                path: "/traverse".to_string(),
                path_arg: None,
            },
        },
        Read {
            tool: "find_similar",
            args: json!({ "property_name": "embedding", "embedding": [1.0, 0.5], "k": 10 }),
            stdio_id: None,
            route: Route::Post("/find_similar"),
        },
        Read {
            tool: "hybrid_query",
            args: json!({ "vector_property": "embedding", "query_embedding": [1.0, 0.5],
                          "top_k": 10 }),
            stdio_id: None,
            route: Route::Post("/hybrid_query"),
        },
    ]
}

fn merged(base: &Value, extra: &Value) -> Map<String, Value> {
    let mut out = base.as_object().expect("object").clone();
    out.extend(extra.as_object().expect("object").clone());
    out
}

/// Render arguments as a query string: a list becomes a repeated key.
fn query_string(args: &Map<String, Value>) -> String {
    let scalar = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    let mut pairs = Vec::new();
    for (key, value) in args {
        match value {
            Value::Array(items) => {
                pairs.extend(items.iter().map(|item| format!("{key}={}", scalar(item))));
            }
            other => pairs.push(format!("{key}={}", scalar(other))),
        }
    }
    pairs.join("&")
}

async fn http_get(client: &TestClient, uri: &str) -> (u16, Value) {
    let resp = client.get(uri).send().await;
    let status = resp.status.as_u16();
    let body = serde_json::from_str(&resp.text()).expect("body is JSON");
    (status, normalize(body))
}

async fn rest(client: &TestClient, read: &Read, filter: &Value) -> Value {
    let args = merged(&read.args, filter);
    match &read.route {
        Route::Get { path, .. } => {
            http_get(client, &format!("{path}?{}", query_string(&args)))
                .await
                .1
        }
        Route::Post(path) => {
            let resp = client.post(path).json(&Value::Object(args)).send().await;
            normalize(serde_json::from_str(&resp.text()).expect("body is JSON"))
        }
    }
}

async fn mcp(client: &TestClient, read: &Read, filter: &Value) -> Value {
    let args = Value::Object(merged(&read.args, filter));
    let arguments = match &read.route {
        Route::Get { path_arg, .. } => {
            let mut out = Map::new();
            if let Some((name, id)) = path_arg {
                out.insert((*name).to_string(), json!(id));
            }
            out.insert("query".to_string(), args);
            Value::Object(out)
        }
        Route::Post(_) => json!({ "body": args }),
    };
    call_tool(client, read.tool, arguments).await
}

/// The stdio argument shape, which `/mcp` advertises and takes as is.
async fn mcp_flat(client: &TestClient, read: &Read, filter: &Value) -> Value {
    let args = stdio_args(read, filter);
    call_tool(client, read.tool, args).await
}

async fn call_tool(client: &TestClient, tool: &str, arguments: Value) -> Value {
    let rpc = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": { "name": tool, "arguments": arguments } });
    let body: Value = client.post("/mcp").json(&rpc).send().await.json();
    let text = body["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{tool} tool text: {body}"));
    normalize(serde_json::from_str(text).expect("tool text is JSON"))
}

fn stdio_args(read: &Read, filter: &Value) -> Value {
    let mut args = merged(&read.args, filter);
    if let Some((name, id)) = read.stdio_id {
        args.insert(name.to_string(), json!(id));
    }
    Value::Object(args)
}

fn stdio(fx: &Fixture, read: &Read, filter: &Value) -> Value {
    let args = stdio_args(read, filter);
    let out = fx.legacy.dispatch_tool_json(read.tool, args);
    normalize(serde_json::from_str(&out).expect("json"))
}

/// Every filter shape, on every filterable read, answers what stdio answers,
/// and the filter changes the answer.
#[tokio::test]
async fn every_filterable_read_matches_stdio_over_rest_and_mcp() {
    let fx = fixture();
    for read in reads(&fx) {
        let unfiltered = stdio(&fx, &read, &json!({}));
        for filter in [
            json!({ "min_confidence": 0.9 }),
            json!({ "provenance_source": "paper" }),
            json!({ "provenance_sources": ["paper"] }),
            json!({ "provenance_sources": ["paper", "crm"], "min_confidence": 0.5 }),
            json!({ "min_confidence": 0.9, "include_unattributed": true }),
            json!({ "min_confidence": 5.0 }),
        ] {
            let want = stdio(&fx, &read, &filter);
            assert_ne!(
                want, unfiltered,
                "{} {filter}: the fixture must make the filter visible",
                read.tool
            );
            assert_eq!(
                rest(&fx.client, &read, &filter).await,
                want,
                "REST {} {filter}",
                read.tool
            );
            assert_eq!(
                mcp(&fx.client, &read, &filter).await,
                want,
                "/mcp {} {filter}",
                read.tool
            );
            assert_eq!(
                mcp_flat(&fx.client, &read, &filter).await,
                want,
                "/mcp flat {} {filter}",
                read.tool
            );
        }
    }
}

fn names(body: &Value) -> Vec<&str> {
    let mut out: Vec<&str> = body["nodes"]
        .as_array()
        .unwrap_or_else(|| panic!("nodes array: {body}"))
        .iter()
        .map(|n| n["properties"]["n"].as_str().expect("n"))
        .collect();
    out.sort_unstable();
    out
}

/// The answers themselves, without the stdio server as the reference.
#[tokio::test]
async fn list_nodes_returns_only_facts_that_pass_the_filter() {
    let fx = fixture();
    for (query, want) in [
        ("min_confidence=0.9", vec!["high"]),
        ("provenance_source=rumor", vec!["low"]),
        // One value is a comma-separated list, as `namespace` is.
        ("provenance_sources=rumor,%20paper", vec!["high", "low"]),
        (
            "min_confidence=0.9&include_unattributed=true",
            vec!["bare", "high"],
        ),
        ("include_unattributed=true", vec!["bare", "high", "low"]),
    ] {
        let (status, body) = http_get(&fx.client, &format!("/nodes?label=C&{query}")).await;
        assert_eq!(status, 200, "{query}: {body}");
        assert_eq!(names(&body), want, "{query}");
    }
}

/// An invalid filter is an error that names the field, never an unfiltered or
/// empty page. JSON has no NaN, so a query-string NaN must not turn into null.
#[tokio::test]
async fn invalid_filters_fail_closed_on_the_query_string() {
    let fx = fixture();
    for (query, field) in [
        ("min_confidence=5", "min_confidence"),
        ("min_confidence=NaN", "min_confidence"),
        ("min_confidence=inf", "min_confidence"),
        ("provenance_sources=", "provenance_sources"),
        ("provenance_sources=,", "provenance_sources"),
        // The cursor token does not carry the filter.
        ("min_confidence=0.9&use_cursor=true", "cursor"),
    ] {
        let (_, body) = http_get(&fx.client, &format!("/nodes?label=C&{query}")).await;
        assert_eq!(
            body["error"]["code"], "INVALID_ARGUMENT",
            "{query} must be rejected: {body}"
        );
        assert_eq!(body["error"]["details"]["field"], field, "{query}: {body}");
    }
    let (status, _) = http_get(&fx.client, "/nodes?label=C&min_confidence=high").await;
    assert_eq!(status, 400, "a non-number is a bad request");
}

/// A list sent as a list is taken verbatim: a comma is part of the source.
#[tokio::test]
async fn a_source_that_contains_a_comma_is_matched_exactly() {
    let fx = fixture();
    for (name, source) in [("comma", "Smith, J"), ("part", "Smith")] {
        create(
            &fx.legacy,
            "create_node",
            json!({ "label": "D", "properties": { "n": name },
                    "provenance": { "source": source, "confidence": 0.5 } }),
        );
    }
    for query in [
        "provenance_source=Smith,%20J",
        "provenance_sources[]=Smith,%20J",
        "provenance_sources=Smith,%20J&provenance_sources=paper",
    ] {
        let (_, body) = http_get(&fx.client, &format!("/nodes?label=D&{query}")).await;
        assert_eq!(names(&body), ["comma"], "{query}");
    }
}
