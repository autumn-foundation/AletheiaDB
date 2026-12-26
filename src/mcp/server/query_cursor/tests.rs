//! A paged query returns the rows of the unpaged query, whatever the page
//! size, the candidate cap, or the writes between pages.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::AletheiaMcpServer;
use crate::api::transaction::WriteOps;
use crate::config::{AletheiaDBConfig, HistoricalConfigBuilder};
use crate::core::PropertyMapBuilder;
use crate::core::id::NodeId;
use crate::db::AletheiaDB;
use crate::test_utils::create_test_db_with_config;

fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let text = AletheiaMcpServer::extract_text(server.dispatch_tool(tool, args));
    serde_json::from_str(&text).expect("tool output is JSON")
}

fn aql(server: &AletheiaMcpServer, query: &str, more: Value) -> Value {
    let mut args = json!({"language": "aql", "query": query});
    let more = more.as_object().expect("arguments").clone();
    args.as_object_mut().expect("arguments").extend(more);
    call(server, "query", args)
}

/// Follow a scan from `page` to its end. `between` runs before each
/// continuation. A scan that does not end fails, before its rows fill the
/// memory.
fn drain(server: &AletheiaMcpServer, mut page: Value, mut between: impl FnMut()) -> Vec<Value> {
    let mut rows = Vec::new();
    let mut pages = 0;
    loop {
        assert!(page.get("error").is_none(), "{page}");
        assert_eq!(page["paging"], "cursor", "{page}");
        let returned = page["rows"].as_array().expect("rows");
        assert_eq!(page["row_count"], returned.len(), "{page}");
        rows.extend(returned.iter().cloned());
        pages += 1;
        assert!(pages < 200, "the scan does not end: {page}");
        assert_eq!(page["has_more"], page["cursor"].is_string(), "{page}");
        assert_eq!(page["truncated"], page["has_more"], "{page}");
        let Some(token) = page["cursor"].as_str() else {
            return rows;
        };
        between();
        page = call(server, "query", json!({"cursor": token}));
    }
}

struct Graph {
    db: Arc<AletheiaDB>,
    server: AletheiaMcpServer,
    ids: Vec<NodeId>,
    _dir: tempfile::TempDir,
}

/// 12 `P` nodes, `n` = 0..12. Every third one has the property `third`. Each
/// node points to the next three over `NEXT`, twice to the first of them.
fn graph(cap: usize) -> Graph {
    let config = AletheiaDBConfig::builder()
        .historical(
            HistoricalConfigBuilder::new()
                .max_schema_as_of_entities(cap)
                .build(),
        )
        .build();
    let (dir, db) = create_test_db_with_config(config).expect("db");
    let db = Arc::new(db);
    let ids: Vec<NodeId> = (0..12_i64)
        .map(|n| {
            let mut props = PropertyMapBuilder::new().insert("n", n);
            if n % 3 == 0 {
                props = props.insert("third", true);
            }
            db.create_node("P", props.build()).expect("node")
        })
        .collect();
    for (i, &from) in ids.iter().enumerate() {
        for step in [1, 1, 2, 3] {
            if let Some(&to) = ids.get(i + step) {
                db.create_edge(from, to, "NEXT", Default::default())
                    .expect("edge");
            }
        }
    }
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    Graph {
        db,
        server,
        ids,
        _dir: dir,
    }
}

const PAGEABLE: &[&str] = &[
    "MATCH (n:P) RETURN n",
    "MATCH (n) RETURN n",
    "MATCH (n:P) WHERE n.n > 3 RETURN n",
    "MATCH (n:P) WHERE n.third = true RETURN n",
    "MATCH (n:P {n: 7}) RETURN n",
    "MATCH (n:Missing) RETURN n",
    "MATCH (n:P) RETURN n SKIP 2",
    "MATCH (n:P) RETURN n LIMIT 5",
    "MATCH (n:P) RETURN n SKIP 3 LIMIT 6",
    "MATCH (n:P) RETURN n LIMIT 0",
    "MATCH (a:P)-[:NEXT]->(b:P) RETURN b",
    "MATCH (a:P)-[:NEXT]->(b:P) RETURN a, b",
    "MATCH (a:P)-[:NEXT]->(b:P) WHERE b.third = true RETURN b SKIP 1 LIMIT 7",
    "MATCH (a:P)-[:NEXT]->(b:P)-[:NEXT]->(c:P) RETURN c",
    "MATCH (a:P)-[:NEXT*1..3]->(b:P) RETURN b",
];

/// The entity ids and bindings of a row. The rest of a row (its timestamp)
/// names the read coordinate, which a paged and an unpaged run do not share.
fn identity(row: &Value) -> String {
    fn ids(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    if key == "id" {
                        out.push(value.to_string());
                    }
                    ids(value, out);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| ids(item, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    ids(row, &mut out);
    assert!(!out.is_empty(), "row without an id: {row}");
    out.join(",")
}

fn identities(rows: &[Value]) -> Vec<String> {
    rows.iter().map(identity).collect()
}

/// The rows of `query` without paging, read as of now so that the order is
/// that of the node scan.
fn unpaged(server: &AletheiaMcpServer, query: &str) -> Vec<String> {
    let page = aql(server, query, json!({"use_cursor": true, "limit": 10_000}));
    assert!(page["cursor"].is_null(), "{page}");
    let rows = identities(page["rows"].as_array().expect("rows"));

    // The same rows as the plain query, whose order can differ.
    let plain = aql(server, query, json!({"limit": 10_000}));
    let mut plain = identities(plain["rows"].as_array().expect("rows"));
    if !query.contains("LIMIT") && !query.contains("SKIP") {
        let mut sorted = rows.clone();
        sorted.sort();
        plain.sort();
        assert_eq!(sorted, plain, "{query}");
    }
    assert_eq!(rows.len(), plain.len(), "{query}");
    rows
}

#[test]
fn every_page_size_returns_the_rows_of_the_unpaged_query() {
    let Graph { server, _dir, .. } = graph(1_000);
    let capped = graph(5);
    for query in PAGEABLE {
        let expected = unpaged(&server, query);
        for limit in 1..=7 {
            for server in [&server, &capped.server] {
                let first = aql(server, query, json!({"use_cursor": true, "limit": limit}));
                let rows = drain(server, first, || {});
                assert_eq!(identities(&rows), expected, "{query} by {limit}");
            }
        }
    }
}

#[test]
fn writes_between_pages_are_not_seen() {
    for query in [
        "MATCH (n:P) RETURN n",
        "MATCH (a:P)-[:NEXT]->(b:P) RETURN a, b",
    ] {
        let Graph {
            db,
            server,
            ids,
            _dir,
        } = graph(1_000);
        let expected = unpaged(&server, query);
        let first = aql(&server, query, json!({"use_cursor": true, "limit": 2}));
        let mut victims = ids[1..].iter().rev();
        let rows = drain(&server, first, || {
            let new = db
                .create_node("P", PropertyMapBuilder::new().insert("n", 99_i64).build())
                .expect("node");
            db.create_edge(ids[0], new, "NEXT", Default::default())
                .expect("edge");
            if let Some(&victim) = victims.next() {
                db.write(|tx| tx.delete_node_cascade(victim))
                    .expect("delete");
            }
        });
        assert_eq!(identities(&rows), expected, "{query}");
    }
}

#[test]
fn an_as_of_query_pages_at_its_own_time() {
    let Graph {
        db,
        server,
        ids,
        _dir,
    } = graph(1_000);
    let at = crate::core::temporal::time::now().wallclock();
    std::thread::sleep(Duration::from_millis(2));
    for &id in &ids {
        db.write(|tx| tx.delete_node_cascade(id)).expect("delete");
    }
    let query = format!("AS OF {at}, {at} MATCH (n:P) RETURN n");
    let first = aql(&server, &query, json!({"use_cursor": true, "limit": 5}));
    assert_eq!(drain(&server, first, || {}).len(), 12);
    let now = aql(&server, "MATCH (n:P) RETURN n", json!({"use_cursor": true}));
    assert_eq!(now["row_count"], 0, "{now}");
}

/// A transaction time ahead of now is not a closed moment, so the scan pins
/// the last closed one and later commits stay out of it (Issue #4225).
#[test]
fn an_as_of_time_ahead_of_now_does_not_let_later_writes_in() {
    let ahead = crate::core::temporal::time::now().wallclock() + 3_600_000_000;
    for query in [
        format!("AS OF {ahead}, {ahead} MATCH (n:P) RETURN n"),
        format!("AS OF {ahead}, {ahead} MATCH (n:P)-[:NEXT]->(m) RETURN m"),
    ] {
        let Graph {
            db,
            server,
            ids,
            _dir,
        } = graph(1_000);
        let expected = unpaged(&server, &query);
        let first = aql(&server, &query, json!({"use_cursor": true, "limit": 2}));
        let mut victims = ids[1..].iter().rev();
        let rows = drain(&server, first, || {
            let new = db.create_node("P", Default::default()).expect("node");
            db.create_edge(new, ids[0], "NEXT", Default::default())
                .expect("edge");
            if let Some(&victim) = victims.next() {
                db.write(|tx| tx.delete_node_cascade(victim))
                    .expect("delete");
            }
        });
        assert_eq!(identities(&rows), expected, "{query}");
    }
}

#[test]
fn a_query_that_cannot_resume_is_refused() {
    let Graph { server, _dir, .. } = graph(1_000);
    for query in [
        "MATCH (n:P) RETURN n ORDER BY n.n",
        "MATCH (n:P) RETURN DISTINCT n",
        "MATCH (n:P) RETURN count(*)",
        "BETWEEN 1 AND 2 MATCH (n:P) RETURN n",
    ] {
        let page = aql(&server, query, json!({"use_cursor": true}));
        assert_eq!(page["error"]["kind"], "unsupported_construct", "{page}");
        assert_eq!(page["error"]["code"], "INVALID_ARGUMENT", "{page}");
    }
    let params = aql(
        &server,
        "MATCH (n:P) RETURN n",
        json!({"use_cursor": true, "params": {"x": 1}}),
    );
    assert_eq!(params["error"]["kind"], "invalid_request", "{params}");
    let write = aql(&server, "CREATE (n:P)", json!({"use_cursor": true}));
    assert_eq!(write["error"]["kind"], "read_only_violation", "{write}");
}

#[test]
fn a_page_size_of_zero_still_advances() {
    let Graph { server, _dir, .. } = graph(1_000);
    let query = "MATCH (n:P) RETURN n";
    let first = aql(&server, query, json!({"use_cursor": true, "limit": 0}));
    assert_eq!(first["row_count"], 1, "{first}");
    assert_eq!(drain(&server, first, || {}).len(), 12);
}

#[test]
fn the_request_limits_and_namespace_hold_on_every_page() {
    let Graph {
        db, server, _dir, ..
    } = graph(1_000);
    let query = "MATCH (n:P) RETURN n";
    let options = json!({"use_cursor": true, "limit": 9, "limits": {"max_result_rows": 4}});
    let first = aql(&server, query, options);
    assert_eq!(first["row_count"], 4, "{first}");
    let second = call(&server, "query", json!({"cursor": first["cursor"]}));
    assert_eq!(second["row_count"], 4, "{second}");

    db.create_namespace("side", None).expect("namespace");
    for _ in 0..3 {
        db.create_node_in_namespace("P", Default::default(), "side")
            .expect("node");
    }
    for (namespace, count) in [("side", 3), ("default", 12), ("all", 15)] {
        let options = json!({"use_cursor": true, "limit": 2, "namespace": namespace});
        let first = aql(&server, query, options);
        assert_eq!(drain(&server, first, || {}).len(), count, "{namespace}");
    }
    let unknown = json!({"use_cursor": true, "namespace": "nowhere"});
    let unknown = aql(&server, query, unknown);
    assert_eq!(unknown["error"]["code"], "NOT_FOUND", "{unknown}");
}

#[test]
fn a_bad_token_is_a_structured_query_error() {
    let Graph { server, _dir, .. } = graph(1_000);
    let list = call(
        &server,
        "list_nodes",
        json!({"label": "P", "use_cursor": true, "limit": 1}),
    );
    for token in [json!("garbage"), list["cursor"].clone()] {
        let page = call(&server, "query", json!({"cursor": token}));
        assert_eq!(page["error"]["kind"], "invalid_request", "{page}");
        assert_eq!(page["error"]["code"], "INVALID_ARGUMENT", "{page}");
    }

    let server = server.with_cursor_config(Duration::ZERO, 8);
    let query = "MATCH (n:P) RETURN n";
    let first = aql(&server, query, json!({"use_cursor": true, "limit": 1}));
    let page = call(&server, "query", json!({"cursor": first["cursor"]}));
    assert_eq!(page["error"]["kind"], "runtime_error", "{page}");
    assert_eq!(page["error"]["code"], "FAILED_PRECONDITION", "{page}");
}

#[test]
fn a_statement_too_long_for_a_token_is_refused() {
    let Graph { server, _dir, .. } = graph(1_000);
    let server = server.with_cursor_config(Duration::from_secs(60), 1);
    let query = format!(
        "MATCH (n:P) WHERE n.n >= 0 OR n.name = '{}' RETURN n",
        "x".repeat(9_000)
    );
    let page = aql(&server, &query, json!({"use_cursor": true, "limit": 1}));
    assert_eq!(page["error"]["code"], "INVALID_ARGUMENT", "{page}");
    // The refused scan does not keep the only slot.
    let query = "MATCH (n:P) RETURN n";
    let page = aql(&server, query, json!({"use_cursor": true, "limit": 1}));
    assert!(page["cursor"].is_string(), "{page}");
}

#[cfg(feature = "cypher")]
#[test]
fn cypher_queries_page_with_their_parameters() {
    let Graph { server, _dir, .. } = graph(5);
    let cypher = |query: &str, params: Value| {
        call(
            &server,
            "query",
            json!({"language": "cypher", "query": query, "params": params,
                   "use_cursor": true, "limit": 2}),
        )
    };
    let first = cypher("MATCH (n:P) WHERE n.n >= $min RETURN n", json!({"min": 5}));
    assert_eq!(drain(&server, first, || {}).len(), 7);

    let pairs = cypher("MATCH (a:P), (b:P) RETURN a, b", json!({}));
    assert_eq!(pairs["error"]["kind"], "unsupported_construct", "{pairs}");
    let unwind = cypher("UNWIND [1, 2] AS x RETURN x", json!({}));
    assert_eq!(unwind["error"]["kind"], "unsupported_construct", "{unwind}");
    let bad = cypher("MATCH (n:P) RETURN n", json!({"x": {"a": 1}}));
    assert_eq!(bad["error"]["kind"], "invalid_params", "{bad}");
}

/// A token budget that cuts a page hands out a cursor to the first dropped
/// row, also inside the rows of one start node and with a `SKIP` and `LIMIT`.
#[test]
fn a_budget_cut_page_resumes_at_the_first_dropped_row() {
    let Graph { server, _dir, .. } = graph(1_000);
    for query in [
        "MATCH (a:P)-[:NEXT]->(b:P) RETURN a, b",
        "MATCH (a:P)-[:NEXT]->(b:P) RETURN b SKIP 4 LIMIT 21",
    ] {
        let expected = unpaged(&server, query);
        for limit in [15, 100] {
            let first = json!({"use_cursor": true, "limit": limit, "max_response_bytes": 4_000});
            let mut page = aql(&server, query, first);
            let (mut seen, mut cuts) = (Vec::new(), 0);
            loop {
                let rows = page["rows"].as_array().unwrap_or_else(|| panic!("{page}"));
                assert!(!rows.is_empty(), "{query}: no progress: {page}");
                seen.extend(identities(rows));
                assert!(
                    seen.len() <= expected.len(),
                    "{query}: repeated rows: {page}"
                );
                cuts += usize::from(
                    page["budget"]["sections"]
                        .to_string()
                        .contains("omitted_count"),
                );
                let Some(token) = page["cursor"].as_str() else {
                    break;
                };
                let next = json!({"cursor": token, "max_response_bytes": 4_000});
                page = call(&server, "query", next);
            }
            assert_eq!(seen, expected, "{query} by {limit}");
            assert!(cuts > 0, "{query} by {limit}: no page was cut");
        }
    }
}
