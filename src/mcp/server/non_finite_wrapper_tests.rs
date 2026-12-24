//! The typed wrappers take `f32`/`f64` fields, so a Rust caller can pass NaN
//! or an infinity that no JSON client can send. Each wrapper must answer with
//! an `INVALID_ARGUMENT` envelope: it must not panic and must not search or
//! write with the value (Issue #3926).

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::db::AletheiaDB;

const NON_FINITE: [f32; 3] = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY];

fn parse(text: &str) -> Value {
    serde_json::from_str(text).expect("wrapper output is JSON")
}

fn req<T: serde::de::DeserializeOwned>(args: Value) -> T {
    serde_json::from_value(args).expect("request")
}

fn assert_invalid_argument(text: &str, wrapper: &str, bad: f32) {
    let value = parse(text);
    assert_eq!(
        value["error"]["code"], "INVALID_ARGUMENT",
        "{wrapper} with {bad}: {value}"
    );
    assert_eq!(value["error"]["retriable"], false, "{wrapper}: {value}");
}

/// A cosine index on `embedding` with one indexed node.
fn server() -> AletheiaMcpServer {
    let server = AletheiaMcpServer::new(Arc::new(AletheiaDB::new().expect("db init")));
    let enabled = parse(&server.enable_vector_index(req(
        json!({"property_name": "embedding", "dimensions": 2, "distance_metric": "cosine"}),
    )));
    assert!(enabled.get("error").is_none(), "{enabled}");
    let node = parse(&server.create_node(req(
        json!({"label": "Doc", "properties": {"embedding": [1.0, 0.0]}}),
    )));
    assert!(node["id"].is_u64(), "{node}");
    server
}

#[test]
fn find_similar_rejects_a_non_finite_embedding() {
    let server = server();
    for bad in NON_FINITE {
        for scope in [Value::Null, json!("all")] {
            let mut r: crate::mcp::tools::FindSimilarRequest = req(
                json!({"property_name": "embedding", "embedding": [1.0, 0.0], "namespace": scope}),
            );
            r.embedding[1] = bad;
            assert_invalid_argument(&server.find_similar(r), "find_similar", bad);
        }
    }
}

#[test]
fn hybrid_query_rejects_a_non_finite_embedding() {
    let server = server();
    for bad in NON_FINITE {
        let mut r: crate::mcp::tools::HybridQueryRequest =
            req(json!({"vector_property": "embedding", "top_k": 1}));
        r.query_embedding = Some(vec![1.0, bad]);
        assert_invalid_argument(&server.hybrid_query(r), "hybrid_query", bad);
    }
}

/// JSON has no NaN: a round trip through it turns the value into `null`, and
/// the write would succeed with the confidence missing.
#[test]
fn create_node_rejects_a_non_finite_confidence_and_writes_nothing() {
    let server = server();
    for bad in NON_FINITE {
        let mut r: crate::mcp::tools::CreateNodeRequest =
            req(json!({"label": "Refused", "provenance": {"source": "test"}}));
        r.provenance.as_mut().expect("provenance").confidence = Some(f64::from(bad));
        assert_invalid_argument(&server.create_node(r), "create_node", bad);
    }
    assert_eq!(server.db().node_count(), 1);
}
