//! Vector tools search the index of the property the caller names (Issue
//! #4117), not the alphabetically first one.

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::db::AletheiaDB;

fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let result = server.dispatch_tool(tool, args);
    let is_error = result.is_error.unwrap_or(false);
    let text = AletheiaMcpServer::extract_text(result);
    assert!(!is_error, "{tool}: {text}");
    serde_json::from_str(&text).expect("tool output is JSON")
}

/// A server with one index per `(property, dimensions)`.
fn server(indexes: &[(&str, usize)]) -> AletheiaMcpServer {
    let server = AletheiaMcpServer::new(Arc::new(AletheiaDB::new().expect("db init")));
    for (property, dimensions) in indexes {
        call(
            &server,
            "enable_vector_index",
            json!({"property_name": property, "dimensions": dimensions}),
        );
    }
    server
}

fn create(server: &AletheiaMcpServer, properties: Value) -> u64 {
    call(
        server,
        "create_node",
        json!({
            "label": "Doc",
            "properties": properties,
            "provenance": {"source": "crawler", "confidence": 0.9},
        }),
    )["id"]
        .as_u64()
        .expect("id")
}

/// Node `A` matches `[1, 0]` by title and node `B` matches it by body.
fn title_and_body() -> AletheiaMcpServer {
    let server = server(&[("body_emb", 2), ("title_emb", 2)]);
    create(
        &server,
        json!({"name": "A", "title_emb": [1.0, 0.0], "body_emb": [0.0, 1.0]}),
    );
    create(
        &server,
        json!({"name": "B", "title_emb": [0.0, 1.0], "body_emb": [1.0, 0.0]}),
    );
    server
}

fn top_name(response: &Value) -> &str {
    response["results"][0]["node"]["properties"]["name"]
        .as_str()
        .unwrap_or_else(|| panic!("no top result: {response}"))
}

/// Asserts that `tool` ranks `A` first by title and `B` first by body.
/// `property_key` is the tool's name for the property argument.
fn assert_follows_property(tool: &str, property_key: &str, args: &Value) {
    let server = title_and_body();
    for (property, expected) in [("title_emb", "A"), ("body_emb", "B")] {
        let mut args = args.clone();
        args[property_key] = json!(property);
        let response = call(&server, tool, args.clone());
        assert_eq!(top_name(&response), expected, "{tool} {args}: {response}");
    }
}

#[test]
fn find_similar_searches_the_named_property() {
    let embedding = json!([1.0, 0.0]);
    for args in [
        json!({"embedding": embedding, "k": 1}),
        json!({"embedding": embedding, "k": 1, "namespace": "all"}),
        json!({"embedding": embedding, "k": 1, "provenance": {"source": "crawler"}}),
        json!({
            "embedding": embedding,
            "k": 1,
            "namespace": "all",
            "provenance": {"source": "crawler"},
        }),
    ] {
        assert_follows_property("find_similar", "property_name", &args);
    }
}

#[cfg(feature = "semantic-retrieval-fusion")]
#[test]
fn fused_find_similar_searches_the_named_property() {
    let policy = json!({"w_similarity": 1.0, "w_confidence": 0.0, "w_recency": 0.0});
    for namespace in ["default", "all"] {
        assert_follows_property(
            "find_similar",
            "property_name",
            &json!({
                "embedding": [1.0, 0.0],
                "k": 1,
                "namespace": namespace,
                "fusion_policy": policy,
            }),
        );
    }
}

#[test]
fn find_similar_searches_an_index_with_its_own_dimensions() {
    let server = server(&[("body_emb", 2), ("title_emb", 3)]);
    create(&server, json!({"name": "A", "title_emb": [1.0, 0.0, 0.0]}));
    for namespace in ["default", "all"] {
        let response = call(
            &server,
            "find_similar",
            json!({
                "property_name": "title_emb",
                "embedding": [1.0, 0.0, 0.0],
                "namespace": namespace,
            }),
        );
        assert_eq!(top_name(&response), "A");
    }
}

#[test]
fn hybrid_query_searches_the_named_property() {
    for namespace in ["default", "all"] {
        assert_follows_property(
            "hybrid_query",
            "vector_property",
            &json!({"query_embedding": [1.0, 0.0], "top_k": 1, "namespace": namespace}),
        );
    }
}

/// Without `vector_property`, `hybrid_query` reports and searches `embedding`,
/// even when another index sorts before it.
#[test]
fn hybrid_query_defaults_to_the_embedding_property() {
    let server = server(&[("body_emb", 2), ("embedding", 2)]);
    create(
        &server,
        json!({"name": "A", "embedding": [1.0, 0.0], "body_emb": [0.0, 1.0]}),
    );
    create(
        &server,
        json!({"name": "B", "embedding": [0.0, 1.0], "body_emb": [1.0, 0.0]}),
    );
    let response = call(
        &server,
        "hybrid_query",
        json!({"query_embedding": [1.0, 0.0], "top_k": 1, "namespace": "all"}),
    );
    assert_eq!(top_name(&response), "A", "{response}");
    assert_eq!(response["vector_property"], "embedding");
}

#[cfg(feature = "semantic-search")]
#[test]
fn find_duplicate_candidates_compares_the_named_property() {
    let server = server(&[("body_emb", 2), ("title_emb", 2)]);
    let target = create(
        &server,
        json!({"name": "T", "title_emb": [1.0, 0.0], "body_emb": [1.0, 0.0]}),
    );
    let same_title = create(
        &server,
        json!({"name": "A", "title_emb": [1.0, 0.0], "body_emb": [0.0, 1.0]}),
    );
    let same_body = create(
        &server,
        json!({"name": "B", "title_emb": [0.0, 1.0], "body_emb": [1.0, 0.0]}),
    );
    for (property, expected) in [("title_emb", same_title), ("body_emb", same_body)] {
        let response = call(
            &server,
            "find_duplicate_candidates",
            json!({"node_id": target, "property_name": property}),
        );
        assert_eq!(response["count"], 1, "{property}: {response}");
        assert_eq!(response["candidates"][0]["node_id"], expected, "{property}");
    }
}
