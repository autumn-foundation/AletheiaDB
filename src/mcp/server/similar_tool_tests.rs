//! The `find_similar` tool after the move to typed `run_*` functions: the
//! shared index and dimension checks, unscoped and namespace-scoped paging,
//! the provenance filter, fused ranking, and wrapper parity.

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::db::AletheiaDB;
use crate::mcp::tools::FindSimilarRequest;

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

fn req(args: Value) -> FindSimilarRequest {
    serde_json::from_value(args).expect("req")
}

/// A cosine index on `embedding` with three nodes. Node `a` is the closest to
/// `[1, 0, 0]`, then `b`, then `c`. Only `b` carries a provenance source.
fn seeded(metric: &str) -> AletheiaMcpServer {
    let (_db, server) = setup();
    ok(
        &server,
        "enable_vector_index",
        json!({"property_name": "embedding", "dimensions": 3, "distance_metric": metric}),
    );
    for (name, vector) in [("a", json!([1.0, 0.0, 0.0])), ("c", json!([0.0, 0.0, 1.0]))] {
        ok(
            &server,
            "create_node",
            json!({"label": "Doc", "properties": {"name": name, "embedding": vector}}),
        );
    }
    ok(
        &server,
        "create_node",
        json!({
            "label": "Doc",
            "properties": {"name": "b", "embedding": [0.8, 0.6, 0.0]},
            "provenance": {"source": "crawler"},
        }),
    );
    server
}

fn names(value: &Value) -> Vec<String> {
    value["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|r| {
            r["node"]["properties"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

#[test]
fn find_similar_checks_index_dimensions_and_arguments() {
    let (_db, server) = setup();
    let v = err(
        &server,
        "find_similar",
        json!({"property_name": "embedding", "embedding": [1.0, 0.0, 0.0]}),
    );
    assert_eq!(code(&v), "FAILED_PRECONDITION", "{v}");
    assert!(v.to_string().contains("enable_vector_index"), "{v}");

    let server = seeded("cosine");
    let v = err(
        &server,
        "find_similar",
        json!({"property_name": "embedding", "embedding": [1.0, 0.0]}),
    );
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
    assert!(v.to_string().contains("dimension mismatch"), "{v}");

    let v = err(
        &server,
        "find_similar",
        json!({"property_name": "embedding"}),
    );
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");

    // The provenance filter is read before the request itself.
    let v = err(&server, "find_similar", json!({"provenance_source": 7}));
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
    assert!(v.to_string().contains("provenance_source"), "{v}");

    let v = err(
        &server,
        "find_similar",
        json!({"property_name": "embedding", "embedding": [1.0, 0.0, 0.0], "namespace": []}),
    );
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");

    let wrapper: Value = serde_json::from_str(
        &server.find_similar(req(json!({"property_name": "missing", "embedding": [1.0]}))),
    )
    .expect("json");
    assert_eq!(code(&wrapper), "FAILED_PRECONDITION", "{wrapper}");
}

#[test]
fn find_similar_pages_in_rank_order_scoped_and_unscoped() {
    let server = seeded("cosine");
    for namespace in [json!(null), json!("all")] {
        let args = |offset: usize| {
            json!({
                "property_name": "embedding",
                "embedding": [1.0, 0.0, 0.0],
                "k": 1,
                "offset": offset,
                "namespace": namespace,
            })
        };
        let first = ok(&server, "find_similar", args(0));
        assert_eq!(names(&first), ["a"], "{first}");
        assert_eq!(first["count"], 1, "{first}");
        assert_eq!(first["has_more"], true, "{first}");
        assert_eq!(first["next_offset"], 1, "{first}");

        let second = ok(&server, "find_similar", args(1));
        assert_eq!(names(&second), ["b"], "{second}");
        assert_eq!(second["has_more"], true, "{second}");

        let last = ok(&server, "find_similar", args(2));
        assert_eq!(names(&last), ["c"], "{last}");
        assert_eq!(last["has_more"], false, "{last}");

        let all = ok(
            &server,
            "find_similar",
            json!({"property_name": "embedding", "embedding": [1.0, 0.0, 0.0], "namespace": namespace}),
        );
        assert_eq!(names(&all), ["a", "b", "c"], "{all}");
        assert_eq!(all["has_more"], false, "{all}");
        // Vectors are elided unless asked for.
        assert_eq!(
            all["results"][0]["node"]["properties"]["embedding"]["elided"], true,
            "{all}"
        );

        let wrapper: Value =
            serde_json::from_str(&server.find_similar(req(args(1)))).expect("json");
        assert_eq!(wrapper, second);
    }

    let full = ok(
        &server,
        "find_similar",
        json!({
            "property_name": "embedding",
            "embedding": [1.0, 0.0, 0.0],
            "k": 1,
            "include_vectors": true,
            "namespace": "all",
        }),
    );
    assert!(
        full["results"][0]["node"]["properties"]["embedding"].is_array(),
        "{full}"
    );
}

#[test]
fn find_similar_provenance_filter_keeps_k_passing_rows() {
    let server = seeded("cosine");
    for namespace in [json!(null), json!("all")] {
        let v = ok(
            &server,
            "find_similar",
            json!({
                "property_name": "embedding",
                "embedding": [1.0, 0.0, 0.0],
                "k": 1,
                "provenance_source": "crawler",
                "namespace": namespace,
            }),
        );
        assert_eq!(names(&v), ["b"], "{v}");
        assert_eq!(v["has_more"], false, "{v}");
    }
}

#[cfg(feature = "semantic-retrieval-fusion")]
#[test]
fn fused_find_similar_attaches_breakdowns_and_checks_the_metric() {
    let server = seeded("cosine");
    for namespace in [json!(null), json!("all")] {
        let v = ok(
            &server,
            "find_similar",
            json!({
                "property_name": "embedding",
                "embedding": [1.0, 0.0, 0.0],
                "k": 2,
                "namespace": namespace,
                "fusion_policy": {"w_similarity": 1.0, "w_confidence": 0.0, "w_recency": 0.0},
            }),
        );
        assert_eq!(names(&v), ["a", "b"], "{v}");
        assert_eq!(v["has_more"], true, "{v}");
        assert!(v["results"][0]["score_breakdown"].is_object(), "{v}");

        let v = ok(
            &server,
            "find_similar",
            json!({
                "property_name": "embedding",
                "embedding": [1.0, 0.0, 0.0],
                "namespace": namespace,
                "provenance_source": "crawler",
                "fusion_policy": {},
            }),
        );
        assert_eq!(names(&v), ["b"], "{v}");
    }

    let v = err(
        &server,
        "find_similar",
        json!({"property_name": "embedding", "embedding": [1.0], "fusion_policy": {}}),
    );
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
    let v = err(
        &server,
        "find_similar",
        json!({"embedding": [1.0, 0.0, 0.0], "fusion_policy": "fast"}),
    );
    assert_eq!(code(&v), "INVALID_ARGUMENT", "{v}");
    assert!(v.to_string().contains("fusion_policy"), "{v}");

    let euclid = seeded("euclidean");
    let v = err(
        &euclid,
        "find_similar",
        json!({"property_name": "embedding", "embedding": [1.0, 0.0, 0.0], "fusion_policy": {}}),
    );
    assert_eq!(code(&v), "FAILED_PRECONDITION", "{v}");
    assert!(v.to_string().contains("Cosine"), "{v}");
}
