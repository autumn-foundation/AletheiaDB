//! A set of parallel cursors returns the rows of the one-cursor scan, each
//! once, however the cursors are read and whatever is written meanwhile.

use std::sync::Arc;

use serde_json::{Value, json};

use super::*;
use crate::api::transaction::WriteOps;
use crate::config::{AletheiaDBConfig, HistoricalConfigBuilder};
use crate::core::PropertyMapBuilder;
use crate::core::id::NodeId;
use crate::db::AletheiaDB;
use crate::test_utils::create_test_db_with_config;

const HOP: &str = "MATCH (a:P)-[:NEXT]->(b:P) RETURN a, b";

struct Graph {
    db: Arc<AletheiaDB>,
    server: AletheiaMcpServer,
    ids: Vec<NodeId>,
    _dir: tempfile::TempDir,
}

/// 23 nodes, every fourth one `Other` and the rest `P`. Each points to the
/// next two over `NEXT`.
fn graph(cap: usize) -> Graph {
    let config = AletheiaDBConfig::builder()
        .historical(
            HistoricalConfigBuilder::new()
                .max_schema_as_of_entities(cap)
                .build(),
        )
        .build();
    let (_dir, db) = create_test_db_with_config(config).expect("db");
    let db = Arc::new(db);
    let ids: Vec<NodeId> = (0..23)
        .map(|n| {
            let label = if n % 4 == 0 { "Other" } else { "P" };
            let props = PropertyMapBuilder::new()
                .insert("n", n as i64)
                .insert("odd", n % 2 == 1)
                .insert("text", "x".repeat(200))
                .build();
            db.create_node(label, props).expect("node")
        })
        .collect();
    for hop in [1, 2] {
        for pair in ids.windows(hop + 1) {
            db.create_edge(pair[0], pair[hop], "NEXT", Default::default())
                .expect("edge");
        }
    }
    let server = AletheiaMcpServer::new(Arc::clone(&db));
    Graph {
        db,
        server,
        ids,
        _dir,
    }
}

fn call(server: &AletheiaMcpServer, tool: &str, args: Value) -> Value {
    let text = AletheiaMcpServer::extract_text(server.dispatch_tool(tool, args));
    serde_json::from_str(&text).expect("tool output is JSON")
}

fn aql(query: &str) -> Value {
    json!({"language": "aql", "query": query})
}

/// The scans that can be split.
fn scans() -> Vec<(&'static str, Value)> {
    let past = "2100-01-01T00:00:00Z";
    vec![
        ("list_nodes", json!({"label": "P"})),
        (
            "list_nodes",
            json!({"label": "P", "property_key": "odd", "property_value": true}),
        ),
        ("list_nodes", json!({"label": "Missing"})),
        (
            "find_nodes_at_time",
            json!({"label": "P", "valid_time": past}),
        ),
        ("query", aql("MATCH (n:P) RETURN n")),
        ("query", aql("MATCH (n:P) WHERE n.n > 9 RETURN n")),
        ("query", aql(HOP)),
    ]
}

fn with(mut args: Value, key: &str, value: Value) -> Value {
    args[key] = value;
    args
}

fn row_ids(page: &Value) -> Vec<String> {
    fn ids(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => map.iter().for_each(|(key, value)| match value {
                Value::Number(id) if key == "id" => out.push(id.to_string()),
                _ => ids(value, out),
            }),
            Value::Array(items) => items.iter().for_each(|item| ids(item, out)),
            _ => {}
        }
    }
    let rows = page["nodes"].as_array().or(page["rows"].as_array());
    rows.unwrap_or_else(|| panic!("no rows: {page}"))
        .iter()
        .map(|row| {
            let mut out = Vec::new();
            ids(row, &mut out);
            out.join(",")
        })
        .collect()
}

/// Read a cursor to its end. `extra` is added to each call.
fn drain(server: &AletheiaMcpServer, tool: &str, token: &str, extra: &Value) -> Vec<String> {
    let mut token = token.to_string();
    let mut rows = Vec::new();
    for _ in 0..200 {
        let mut args = extra.clone();
        args["cursor"] = json!(token);
        let page = call(server, tool, args);
        rows.extend(row_ids(&page));
        match page["cursor"].as_str() {
            Some(next) => token = next.to_string(),
            None => return rows,
        }
    }
    panic!("{tool}: the scan does not end");
}

fn open(server: &AletheiaMcpServer, tool: &str, args: Value, parallel: usize) -> Vec<String> {
    let set = call(server, tool, with(args, "parallel", json!(parallel)));
    assert_eq!(set["paging"], "parallel_cursors", "{set}");
    assert_eq!(set["has_more"], true, "{set}");
    assert!(row_ids(&set).is_empty(), "{set}");
    assert!(set["cursor"].is_null(), "{set}");
    assert!(set["cursor_ttl_seconds"].is_u64(), "{set}");
    assert!(set["snapshot_transaction_time"].is_string(), "{set}");
    serde_json::from_value(set["cursors"].clone()).expect("cursors")
}

fn one_cursor(server: &AletheiaMcpServer, tool: &str, args: Value) -> Vec<String> {
    let args = with(args, "limit", json!(10_000));
    let page = call(server, tool, with(args, "use_cursor", json!(true)));
    assert!(page["cursor"].is_null(), "{page}");
    row_ids(&page)
}

#[test]
fn the_cursors_of_a_set_return_every_row_once() {
    let whole = graph(1_000);
    let capped = graph(3);
    for (tool, args) in scans() {
        let expected = one_cursor(&whole.server, tool, args.clone());
        assert_eq!(expected.is_empty(), args["label"] == "Missing", "{args}");
        for (server, limit) in [
            (&whole.server, 100),
            (&whole.server, 2),
            (&capped.server, 2),
        ] {
            let args = with(args.clone(), "limit", json!(limit));
            for parallel in [1, 2, 5, 23, 64] {
                let tokens = open(server, tool, args.clone(), parallel);
                assert_eq!(tokens.len(), parallel.min(23), "{tool}");
                // Id order across the set, so the order of the one scan.
                let rows: Vec<String> = tokens
                    .iter()
                    .flat_map(|token| drain(server, tool, token, &json!({})))
                    .collect();
                assert_eq!(rows, expected, "{tool} {args} by {parallel}");
                assert_eq!(server.cursors.live_count(), 0, "every scan ended");
            }
        }
    }
}

#[test]
fn the_cursors_can_be_read_at_the_same_time_during_writes() {
    let Graph {
        db,
        server,
        ids,
        _dir,
    } = graph(1_000);
    for (tool, args) in scans() {
        let expected = one_cursor(&server, tool, args.clone());
        let tokens = open(&server, tool, with(args, "limit", json!(1)), 4);
        let mut rows: Vec<String> = std::thread::scope(|scope| {
            let readers: Vec<_> = tokens
                .iter()
                .map(|token| scope.spawn(|| drain(&server, tool, token, &json!({}))))
                .collect();
            for &id in &ids {
                let props = PropertyMapBuilder::new().insert("odd", true).build();
                db.write(|tx| tx.update_node(id, props)).expect("update");
                let new = db.create_node("P", Default::default()).expect("node");
                db.create_edge(id, new, "NEXT", Default::default())
                    .expect("edge");
            }
            readers
                .into_iter()
                .flat_map(|reader| reader.join().expect("reader"))
                .collect()
        });
        let mut expected = expected;
        rows.sort();
        expected.sort();
        assert_eq!(rows, expected, "{tool}");
    }
}

/// The token budget signs its own cursor for a cut page. It must keep the end
/// of the range.
#[test]
fn a_budget_cut_page_stays_in_its_range() {
    let Graph { server, _dir, .. } = graph(1_000);
    let budget = json!({"max_response_bytes": 5_000});
    for (tool, args) in [("list_nodes", json!({"label": "P"})), ("query", aql(HOP))] {
        let expected = one_cursor(&server, tool, args.clone());
        let tokens = open(&server, tool, args, 2);
        let first = with(budget.clone(), "cursor", json!(tokens[0]));
        let page = call(&server, tool, first);
        let sections = page["budget"]["sections"].to_string();
        assert!(
            sections.contains("omitted_count"),
            "{tool}: not cut: {page}"
        );
        let rows: Vec<String> = tokens
            .iter()
            .flat_map(|token| drain(&server, tool, token, &budget))
            .collect();
        assert_eq!(rows, expected, "{tool}");
    }
}

/// A page with no room for a row is an error that names a budget with room for
/// one. An empty page would carry the cursor it was read with.
#[test]
fn a_budget_with_no_room_for_a_row_is_refused() {
    let Graph { server, _dir, .. } = graph(1_000);
    for (tool, args) in [("list_nodes", json!({"label": "P"})), ("query", aql(HOP))] {
        let expected = one_cursor(&server, tool, args.clone());
        let tokens = open(&server, tool, args, 2);
        let read = |bytes: u64| {
            let args = json!({"cursor": tokens[0], "max_response_bytes": bytes});
            call(&server, tool, args)
        };
        let refused = read(1_500);
        assert_eq!(refused["error"]["code"], "INVALID_ARGUMENT", "{refused}");
        let min = refused["error"]["details"]["min_viable_bytes"]
            .as_u64()
            .expect("min_viable_bytes");
        assert!(!row_ids(&read(min)).is_empty(), "{tool}");

        // Tokens, ids and times get longer along the scan.
        let budget = json!({"max_response_bytes": min + 100});
        let rows: Vec<String> = tokens
            .iter()
            .flat_map(|token| drain(&server, tool, token, &budget))
            .collect();
        assert_eq!(rows, expected, "{tool}");
    }
}

#[test]
fn a_query_that_starts_at_given_nodes_gets_one_cursor() {
    let Graph {
        server, ids, _dir, ..
    } = graph(1_000);
    let query = aql(&format!(
        "MATCH (n {{id: {}}})-[:NEXT]->(m) RETURN m",
        ids[5].as_u64()
    ));
    let tokens = open(&server, "query", query, 8);
    assert_eq!(tokens.len(), 1);
    assert_eq!(drain(&server, "query", &tokens[0], &json!({})).len(), 2);
}

#[test]
fn what_cannot_be_split_is_refused() {
    let Graph {
        server, ids, _dir, ..
    } = graph(1_000);
    let hub = ids[0].as_u64();
    let split = |args| with(args, "parallel", json!(4));
    for query in [
        "MATCH (n:P) RETURN n LIMIT 5",
        "MATCH (n:P) RETURN n SKIP 5",
        "MATCH (n:P) RETURN n ORDER BY n.n",
        "MATCH (n:P) RETURN count(*)",
    ] {
        let refused = call(&server, "query", split(aql(query)));
        assert_eq!(refused["error"]["kind"], "unsupported_construct", "{query}");
    }
    for tool in ["get_outgoing_edges", "get_incoming_edges"] {
        let refused = call(&server, tool, split(json!({"node_id": hub})));
        assert_eq!(refused["error"]["code"], "INVALID_ARGUMENT", "{refused}");
    }
    let walk = json!({"start_node_id": hub, "edge_label": "NEXT"});
    let refused = call(&server, "traverse", split(walk));
    assert_eq!(refused["error"]["code"], "INVALID_ARGUMENT", "{refused}");

    for (tool, args) in scans() {
        for bad in [json!(0), json!(65), json!(-1), json!(1.5), json!("4")] {
            let refused = call(&server, tool, with(args.clone(), "parallel", bad.clone()));
            assert_eq!(refused["error"]["code"], "INVALID_ARGUMENT", "{tool} {bad}");
        }
    }
    let bad_value = json!({"label": "P", "property_key": "n", "property_value": {"a": {}}});
    let refused = call(&server, "list_nodes", split(bad_value));
    assert_eq!(refused["error"]["code"], "INVALID_ARGUMENT", "{refused}");
    assert_eq!(server.cursors.live_count(), 0);
}

/// `parallel: null` asks for nothing.
#[test]
fn a_null_parallel_is_the_plain_call() {
    let Graph { server, _dir, .. } = graph(1_000);
    let plain = call(
        &server,
        "list_nodes",
        json!({"label": "P", "parallel": null}),
    );
    assert!(plain["paging"].is_null(), "{plain}");
    assert_eq!(row_ids(&plain).len(), 17);
}
