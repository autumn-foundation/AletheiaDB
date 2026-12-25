//! `hybrid_query` reads every argument it accepts (Issue #4118): `top_k`,
//! `filter_label`, `query_embedding` and the as-of time apply on each entry
//! point, and an argument that no entry point can use is refused.

use std::sync::Arc;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::db::AletheiaDB;
use crate::index::vector::{DistanceMetric, HnswConfig};

const BEFORE: &str = "2010-01-01T00:00:00Z";
const AFTER: &str = "2021-01-01T00:00:00Z";
const FAR_FUTURE: &str = "2100-01-01T00:00:00Z";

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

fn error_code(server: &AletheiaMcpServer, args: Value) -> (String, String) {
    let (value, is_error) = call(server, "hybrid_query", args.clone());
    assert!(is_error, "{args} should fail: {value}");
    let field = |key: &str| value["error"][key].as_str().unwrap_or_default().to_string();
    (field("code"), field("message"))
}

/// The `n` property of each result, in response order.
fn order(value: &Value) -> Vec<&str> {
    value["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|r| r["node"]["properties"]["n"].as_str().unwrap_or_default())
        .collect()
}

fn create(server: &AletheiaMcpServer, label: &str, properties: Value, valid_time: &str) -> u64 {
    ok(
        server,
        "create_node",
        json!({"label": label, "properties": properties, "valid_time": valid_time}),
    )["id"]
        .as_u64()
        .expect("id")
}

struct Fixture {
    db: Arc<AletheiaDB>,
    server: AletheiaMcpServer,
    hub: u64,
    far: u64,
}

/// The graph of the report: `hub` (valid from 2000) `-HAS->` `far` (label `A`,
/// `[0, 1]`) and `near` (label `B`, `[1, 0]`), both valid from 2020.
fn fixture_with(metric: &str) -> Fixture {
    fixture_on(AletheiaDB::new().expect("db init"), metric)
}

fn fixture_on(db: AletheiaDB, metric: &str) -> Fixture {
    let db = Arc::new(db);
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    ok(
        &server,
        "enable_vector_index",
        json!({"property_name": "embedding", "dimensions": 2, "distance_metric": metric}),
    );
    let hub = create(&server, "Hub", json!({"n": "hub"}), "2000-01-01T00:00:00Z");
    let mut leaves = Vec::new();
    for (name, label, vector) in [("far", "A", [0.0, 1.0]), ("near", "B", [1.0, 0.0])] {
        let id = create(
            &server,
            label,
            json!({"n": name, "embedding": vector}),
            "2020-01-01T00:00:00Z",
        );
        ok(
            &server,
            "create_edge",
            json!({
                "source_id": hub, "target_id": id, "label": "HAS",
                "valid_time": "2020-01-01T00:00:00Z",
            }),
        );
        leaves.push(id);
    }
    Fixture {
        db,
        server,
        hub,
        far: leaves[0],
    }
}

fn fixture() -> Fixture {
    fixture_with("cosine")
}

impl Fixture {
    fn hybrid(&self, args: Value) -> Value {
        ok(&self.server, "hybrid_query", args)
    }

    /// `args` plus `start_node_id: hub, traverse_edge: "HAS"`.
    fn neighbours(&self, mut args: Value) -> Value {
        args["start_node_id"] = json!(self.hub);
        args["traverse_edge"] = json!("HAS");
        self.hybrid(args)
    }
}

#[test]
fn top_k_bounds_a_vector_search_in_every_scope() {
    let f = fixture();
    for args in [
        json!({"query_embedding": [1.0, 0.0], "top_k": 1}),
        json!({"query_embedding": [1.0, 0.0], "top_k": 1, "namespace": "all"}),
        json!({"query_embedding": [1.0, 0.0], "top_k": 1, "limit": 50}),
        json!({"query_embedding": [1.0, 0.0], "top_k": 5, "limit": 1}),
        // Zero is raised to one, as in `find_similar`.
        json!({"query_embedding": [1.0, 0.0], "top_k": 0}),
    ] {
        let v = f.hybrid(args.clone());
        assert_eq!(order(&v), ["near"], "{args}: {v}");
    }
}

#[test]
fn filter_label_restricts_a_vector_search() {
    let f = fixture();
    let v = f.hybrid(json!({"query_embedding": [1.0, 0.0], "filter_label": "A", "top_k": 1}));
    // `far` is the best match with the label, although `near` is closer.
    assert_eq!(order(&v), ["far"], "{v}");
    for label in ["Nope", "a label never written by any test"] {
        let v = f.hybrid(json!({"query_embedding": [1.0, 0.0], "filter_label": label}));
        assert_eq!(v["count"], 0, "{v}");
    }
}

/// The label filter runs inside the index search, so nearer nodes with
/// another label do not use up the `top_k`.
#[test]
fn a_label_filtered_vector_search_is_filter_complete() {
    let f = fixture();
    for i in 0..40 {
        create(
            &f.server,
            "Noise",
            json!({"n": format!("noise{i}"), "embedding": [1.0, 0.001 * f64::from(i)]}),
            "2020-01-01T00:00:00Z",
        );
    }
    let v = f.hybrid(json!({"query_embedding": [1.0, 0.0], "filter_label": "A", "top_k": 1}));
    assert_eq!(order(&v), ["far"], "{v}");
}

#[test]
fn a_traversal_ranks_by_the_query_embedding() {
    let f = fixture();
    let v = f.neighbours(json!({"query_embedding": [1.0, 0.0]}));
    assert_eq!(order(&v), ["near", "far"], "{v}");
    let score = |i: usize| v["results"][i]["similarity_score"].as_f64().expect("score");
    assert!((score(0) - 1.0).abs() < 1e-6, "{v}");
    assert!(score(1).abs() < 1e-6, "{v}");
    assert_eq!(v["vector_property"], "embedding", "{v}");

    let v = f.neighbours(json!({"query_embedding": [1.0, 0.0], "top_k": 1}));
    assert_eq!(order(&v), ["near"], "{v}");
    let v = f.neighbours(json!({"query_embedding": [1.0, 0.0], "filter_label": "A"}));
    assert_eq!(order(&v), ["far"], "{v}");
}

#[test]
fn a_traversal_ranks_with_the_metric_of_the_index() {
    let f = fixture_with("dot_product");
    let long = create(
        &f.server,
        "B",
        json!({"n": "long", "embedding": [5.0, 5.0]}),
        "2020-01-01T00:00:00Z",
    );
    ok(
        &f.server,
        "create_edge",
        json!({"source_id": f.hub, "target_id": long, "label": "HAS"}),
    );
    // Cosine would put `near` first.
    let v = f.neighbours(json!({"query_embedding": [1.0, 0.0], "top_k": 1}));
    assert_eq!(order(&v), ["long"], "{v}");
}

#[test]
fn a_traversal_refuses_a_metric_that_only_the_index_computes() {
    let hamming = HnswConfig::new(2, DistanceMetric::Hamming);
    let custom = HnswConfig::new(2, DistanceMetric::Cosine).with_custom_metric("l1", |a, b| {
        a.iter().zip(b).map(|(x, y)| (x - y).abs()).sum()
    });
    for (config, expected) in [
        (hamming, "FAILED_PRECONDITION"),
        (custom, "INVALID_ARGUMENT"),
    ] {
        let f = fixture();
        f.db.enable_vector_index("other", config).expect("index");
        let args = json!({
            "start_node_id": f.hub, "traverse_edge": "HAS",
            "query_embedding": [1.0, 0.0], "vector_property": "other",
        });
        let (code, message) = error_code(&f.server, args);
        assert_eq!(code, expected, "{message}");
    }
}

#[test]
fn a_traversal_checks_the_vector_arguments() {
    let f = fixture();
    for (extra, expected) in [
        (json!({"query_embedding": [1.0]}), "INVALID_ARGUMENT"),
        (
            json!({"query_embedding": [1.0, 0.0], "vector_property": "other"}),
            "FAILED_PRECONDITION",
        ),
    ] {
        let mut args = extra;
        args["start_node_id"] = json!(f.hub);
        args["traverse_edge"] = json!("HAS");
        let (code, message) = error_code(&f.server, args.clone());
        assert_eq!(code, expected, "{args}: {message}");
    }
}

#[test]
fn filter_label_restricts_a_traversal() {
    let f = fixture();
    let v = f.neighbours(json!({"filter_label": "A"}));
    assert_eq!(order(&v), ["far"], "{v}");
    let v = f.neighbours(json!({"filter_label": "Nope"}));
    assert_eq!(v["count"], 0, "{v}");
}

#[test]
fn a_lone_start_node_is_filtered_and_scored() {
    let f = fixture();
    let v = f.hybrid(json!({"start_node_id": f.far, "query_embedding": [0.0, 1.0]}));
    assert_eq!(order(&v), ["far"], "{v}");
    let score = v["results"][0]["similarity_score"].as_f64();
    assert!(score.is_some_and(|s| (s - 1.0).abs() < 1e-6), "{v}");
    assert_eq!(v["results"][0]["traversal_path"], json!([f.far]), "{v}");

    let v = f.hybrid(json!({"start_node_id": f.far, "filter_label": "B"}));
    assert_eq!(v["count"], 0, "{v}");
    // The hub has no embedding, so it is no match for a vector query.
    let v = f.hybrid(json!({"start_node_id": f.hub, "query_embedding": [0.0, 1.0]}));
    assert_eq!(v["count"], 0, "{v}");
}

/// Every entry point reads the past, with one time or both.
#[test]
fn an_as_of_time_applies_to_every_entry_point() {
    let f = fixture();
    let shapes = [
        json!({"query_embedding": [1.0, 0.0]}),
        json!({"query_embedding": [1.0, 0.0], "filter_label": "A"}),
        json!({"start_node_id": f.hub, "traverse_edge": "HAS"}),
        json!({"start_node_id": f.hub, "traverse_edge": "HAS", "query_embedding": [1.0, 0.0]}),
        json!({"filter_label": "A"}),
    ];
    for shape in shapes {
        let now = order(&f.hybrid(shape.clone())).join(",");
        assert!(!now.is_empty(), "{shape}");
        for both in [false, true] {
            let at = |valid_time: &str| {
                let mut args = shape.clone();
                args["valid_time"] = json!(valid_time);
                if both {
                    args["transaction_time"] = json!(FAR_FUTURE);
                }
                f.hybrid(args)
            };
            let v = at(BEFORE);
            assert_eq!(v["count"], 0, "{shape} both={both}: {v}");
            let v = at(AFTER);
            assert_eq!(order(&v).join(","), now, "{shape} both={both}: {v}");
            assert_eq!(v["temporal_query"]["valid_time"], AFTER, "{v}");
            assert!(v["results"][0]["timestamp"].is_string(), "{v}");
        }
        // Nothing was recorded in 2010, whatever the valid time.
        let mut args = shape.clone();
        args["transaction_time"] = json!(BEFORE);
        let (value, is_error) = call(&f.server, "hybrid_query", args);
        if shape.get("start_node_id").is_some() {
            assert!(is_error, "{shape}: {value}");
            assert_eq!(value["error"]["code"], "NOT_FOUND", "{shape}: {value}");
        } else {
            assert_eq!(value["count"], 0, "{shape}: {value}");
        }
    }
}

/// One as-of time on a lone start node reads the past too.
#[test]
fn a_lone_start_node_reads_a_single_as_of_time() {
    let f = fixture();
    let v = f.hybrid(json!({"start_node_id": f.far, "valid_time": AFTER}));
    assert_eq!(order(&v), ["far"], "{v}");
    let (code, message) = error_code(
        &f.server,
        json!({"start_node_id": f.far, "valid_time": BEFORE}),
    );
    assert_eq!(code, "NOT_FOUND", "{message}");
}

/// The ranking uses the embedding of the as-of version, and finds a node that
/// has been deleted since.
#[test]
fn an_as_of_vector_search_scores_the_past_version() {
    let f = fixture();
    let before = crate::core::temporal::time::now().wallclock().to_string();
    std::thread::sleep(std::time::Duration::from_millis(2));
    ok(
        &f.server,
        "update_node",
        json!({"node_id": f.far, "properties": {"n": "moved", "embedding": [1.0, 0.0]}}),
    );
    let near = crate::core::NodeId::new(f.far + 1).expect("id");
    f.db.write(|tx| {
        use crate::api::transaction::WriteOps;
        tx.delete_node_cascade(near)
    })
    .expect("delete");

    let v = f.hybrid(json!({"query_embedding": [1.0, 0.0]}));
    assert_eq!(order(&v), ["moved"], "{v}");
    for shape in [
        json!({"query_embedding": [1.0, 0.0]}),
        json!({"query_embedding": [1.0, 0.0], "start_node_id": f.hub, "traverse_edge": "HAS"}),
    ] {
        let mut args = shape;
        args["transaction_time"] = json!(before);
        args["valid_time"] = json!(AFTER);
        let v = f.hybrid(args);
        assert_eq!(order(&v), ["near", "far"], "{v}");
        let last = v["results"][1]["similarity_score"].as_f64().expect("score");
        assert!(last.abs() < 1e-6, "{v}");
    }
}

/// `vector_property` names the index that is searched.
#[test]
fn vector_property_selects_the_index() {
    let f = fixture();
    ok(
        &f.server,
        "enable_vector_index",
        json!({"property_name": "title", "dimensions": 2}),
    );
    let both = |n: &str, title: [f64; 2], embedding: [f64; 2]| {
        create(
            &f.server,
            "Doc",
            json!({"n": n, "title": title, "embedding": embedding}),
            "2020-01-01T00:00:00Z",
        );
    };
    both("by title", [1.0, 0.0], [0.0, 1.0]);
    both("by embedding", [0.0, 1.0], [1.0, 0.0]);
    for as_of in [None, Some(AFTER)] {
        let mut args = json!({
            "query_embedding": [1.0, 0.0], "vector_property": "title", "top_k": 1,
        });
        if let Some(t) = as_of {
            args["valid_time"] = json!(t);
        }
        let v = f.hybrid(args);
        assert_eq!(order(&v), ["by title"], "{v}");
        assert_eq!(v["vector_property"], "title", "{v}");
    }
}

/// The provenance filter runs before the page is cut, also without a vector.
#[test]
fn a_provenance_filter_sees_every_row_before_the_limit() {
    let f = fixture();
    let sourced = ok(
        &f.server,
        "create_node",
        json!({
            "label": "A", "properties": {"n": "sourced", "embedding": [-1.0, 0.0]},
            "provenance": {"source": "crawler"},
        }),
    )["id"]
        .clone();
    ok(
        &f.server,
        "create_edge",
        json!({"source_id": f.hub, "target_id": sourced, "label": "HAS"}),
    );
    for args in [
        json!({"filter_label": "A", "limit": 1}),
        json!({"start_node_id": f.hub, "traverse_edge": "HAS", "limit": 1}),
        json!({"query_embedding": [1.0, 0.0], "top_k": 1}),
        json!({
            "start_node_id": f.hub, "traverse_edge": "HAS",
            "query_embedding": [1.0, 0.0], "top_k": 1,
        }),
    ] {
        let mut args = args;
        args["provenance_source"] = json!("crawler");
        let v = f.hybrid(args.clone());
        assert_eq!(order(&v), ["sourced"], "{args}: {v}");
    }
}

/// An as-of scan that hits the entity cap says that it is incomplete.
#[test]
fn a_capped_as_of_scan_is_marked_sampled() {
    let args = json!({"query_embedding": [1.0, 0.0], "valid_time": AFTER});
    let v = fixture().hybrid(args.clone());
    assert_eq!(v["sampled"], false, "{v}");

    let config = crate::config::AletheiaDBConfig::builder()
        .historical(
            crate::config::HistoricalConfigBuilder::new()
                .max_schema_as_of_entities(2)
                .build(),
        )
        .build();
    let (_dir, db) = crate::test_utils::create_test_db_with_config(config).expect("db init");
    let v = fixture_on(db, "cosine").hybrid(args);
    assert_eq!(v["sampled"], true, "{v}");
}

#[test]
fn an_argument_that_nothing_reads_is_refused() {
    let f = fixture();
    for (args, field) in [
        (
            json!({"filter_label": "A", "traverse_edge": "HAS"}),
            "traverse_edge",
        ),
        (
            json!({"query_embedding": [1.0, 0.0], "traverse_edge": "HAS"}),
            "traverse_edge",
        ),
        (
            json!({"start_node_id": f.hub, "traverse_depth": 2}),
            "traverse_depth",
        ),
        (json!({"filter_label": "A", "top_k": 1}), "top_k"),
        (
            json!({"start_node_id": f.hub, "vector_property": "embedding"}),
            "vector_property",
        ),
    ] {
        let (code, message) = error_code(&f.server, args.clone());
        assert_eq!(code, "INVALID_ARGUMENT", "{args}");
        assert!(message.contains(field), "{args}: {message}");
    }
}

#[cfg(feature = "semantic-retrieval-fusion")]
#[test]
fn fusion_ranks_a_traversal_and_keeps_top_k() {
    let f = fixture();
    let policy = json!({"w_similarity": 1.0, "w_confidence": 0.0, "w_recency": 0.0});
    for extra in [
        json!({}),
        json!({"start_node_id": f.hub, "traverse_edge": "HAS"}),
        json!({"valid_time": AFTER}),
    ] {
        let mut args = extra;
        args["query_embedding"] = json!([1.0, 0.0]);
        args["top_k"] = json!(1);
        args["fusion_policy"] = policy.clone();
        let v = f.hybrid(args);
        assert_eq!(order(&v), ["near"], "{v}");
        assert!(v["results"][0]["score_breakdown"].is_object(), "{v}");
    }
    let euclid = fixture_with("euclidean");
    let (code, _) = error_code(
        &euclid.server,
        json!({
            "start_node_id": euclid.hub, "traverse_edge": "HAS",
            "query_embedding": [1.0, 0.0], "fusion_policy": policy,
        }),
    );
    assert_eq!(code, "FAILED_PRECONDITION");
}

/// Results are nodes, so a second edge to a node does not repeat it or take
/// its place on the page (Issue #4100).
#[test]
fn parallel_edges_give_a_neighbour_once() {
    let f = fixture();
    let hub = crate::core::id::NodeId::new(f.hub).expect("hub");
    let before = f.neighbours(json!({}));
    for edge in f.db.get_outgoing_edges(hub) {
        let target = f.db.get_edge(edge).expect("edge").target;
        let props = crate::PropertyMapBuilder::new().build();
        f.db.create_edge(hub, target, "HAS", props)
            .expect("parallel edge");
    }
    let mut want = order(&before);
    let after = f.neighbours(json!({}));
    let mut got = order(&after);
    want.sort_unstable();
    got.sort_unstable();
    assert_eq!(got, want, "{after}");
}
