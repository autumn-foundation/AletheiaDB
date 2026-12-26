//! The fetch handles of a budget-cut read: each one returns the entity that its
//! row showed, in any namespace (Issue #4234). For a read of the past it is the
//! version of the row, also after a later write (Issue #4224).

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::AletheiaMcpServer;
use crate::core::id::{EdgeId, NodeId};
use crate::core::namespace::Namespace;
use crate::core::temporal::time;
use crate::core::{PropertyMap, PropertyMapBuilder};
use crate::db::AletheiaDB;

/// The rungs that put fetch handles on entities.
const RUNGS: [&str; 2] = ["elided_properties", "entity_summaries"];

/// A `Hub` node with an `R` edge to a `P` node. `P` and the edge have one bulky
/// property and many small ones, so that both rungs have a budget.
struct Graph {
    db: Arc<AletheiaDB>,
    server: AletheiaMcpServer,
    hub: NodeId,
    node: NodeId,
    edge: EdgeId,
}

#[derive(Clone, Copy, Debug)]
enum Later {
    Update,
    Delete,
}

fn properties(text: &str) -> PropertyMap {
    (0..30)
        .fold(
            PropertyMapBuilder::new().insert("bio", text.repeat(600)),
            |map, i| map.insert(&format!("small_{i}"), format!("{text} {i}")),
        )
        .build()
}

/// Now, as an argument. Every earlier write is before it, every later one is
/// after it.
fn instant() -> String {
    std::thread::sleep(Duration::from_millis(2));
    let now = AletheiaMcpServer::format_timestamp_rfc3339(time::now());
    std::thread::sleep(Duration::from_millis(2));
    now
}

impl Graph {
    fn new() -> Self {
        Self::build("Hub", Namespace::DEFAULT)
    }

    fn in_namespace(namespace: &str) -> Self {
        Self::build("Hub", namespace)
    }

    fn build(hub_label: &str, namespace: &str) -> Self {
        let db = Arc::new(AletheiaDB::new().expect("db"));
        let hub = db
            .create_node_in_namespace(hub_label, PropertyMap::new(), namespace)
            .expect("hub");
        let node = db
            .create_node_in_namespace("P", properties("old"), namespace)
            .expect("node");
        let edge = db
            .create_edge_in_namespace(hub, node, "R", properties("old"), namespace)
            .expect("edge");
        let server = AletheiaMcpServer::new(Arc::clone(&db));
        Self {
            db,
            server,
            hub,
            node,
            edge,
        }
    }

    fn write(&self, later: Later) {
        self.db
            .write(|tx| {
                use crate::api::transaction::WriteOps;
                match later {
                    Later::Update => {
                        tx.update_node(self.node, properties("new"))?;
                        tx.update_edge(self.edge, properties("new"))
                            .map(|_version| ())
                    }
                    Later::Delete => {
                        tx.delete_edge(self.edge)?;
                        tx.delete_node(self.node)
                    }
                }
            })
            .expect("later write");
    }

    fn ok(&self, tool: &str, args: Value) -> Value {
        let result = self.server.dispatch_tool(tool, args.clone());
        let is_error = result.is_error.unwrap_or(false);
        assert_eq!(result.meta, None, "{tool}: internal metadata left");
        let text = AletheiaMcpServer::extract_text(result);
        assert!(!is_error, "{tool} {args}: {text}");
        serde_json::from_str(&text).expect("JSON")
    }

    /// The response to `args` at a budget that ends at `rung`.
    fn cut(&self, tool: &str, args: &Value, rung: &str) -> Value {
        (600..8000)
            .step_by(100)
            .find_map(|bytes| {
                let mut args = args.clone();
                args["max_response_bytes"] = json!(bytes);
                let result = self.server.dispatch_tool(tool, args);
                if result.is_error.unwrap_or(false) {
                    return None;
                }
                let value: Value =
                    serde_json::from_str(&AletheiaMcpServer::extract_text(result)).expect("JSON");
                (value["budget"]["rung"] == rung).then_some(value)
            })
            .unwrap_or_else(|| panic!("{tool} {args}: no budget ends at {rung}"))
    }

    /// Follow every handle of the budgeted response, at each rung, and compare
    /// what it returns with the same entity of the response without a budget.
    /// Returns the text of each entity.
    fn follow_handles(&self, tool: &str, args: Value) -> Vec<String> {
        let full_response = self.ok(tool, args.clone());
        let mut full = Vec::new();
        entities(&full_response, &mut full);
        for rung in RUNGS {
            let cut_response = self.cut(tool, &args, rung);
            let mut cut = Vec::new();
            entities(&cut_response, &mut cut);
            assert_eq!(cut.len(), full.len(), "{tool} {rung}");
            for (cut, full) in cut.iter().zip(&full) {
                let properties = cut["properties"].as_object().expect("properties");
                for fetch in properties.values().filter_map(|v| v.get("fetch")) {
                    let handle = fetch["tool"].as_str().expect("tool");
                    let fetched = self.ok(handle, fetch["arguments"].clone());
                    let mut found = Vec::new();
                    entities(&fetched, &mut found);
                    assert_eq!(found.len(), 1, "{fetched}");
                    assert_eq!(found[0]["id"], full["id"], "{tool} {rung} {fetch}");
                    assert!(
                        found[0]["properties"] == full["properties"],
                        "{tool} {rung} {fetch}: got another version"
                    );
                }
            }
            assert!(
                cut_response.to_string().contains("\"fetch\""),
                "{tool} {rung}: no handle to follow"
            );
        }
        full.iter()
            .filter_map(|e| e["properties"]["small_0"].as_str())
            .map(str::to_owned)
            .collect()
    }
}

/// Every entity in `value`, in document order.
fn entities<'a>(value: &'a Value, out: &mut Vec<&'a Map<String, Value>>) {
    match value {
        Value::Object(map) => {
            if map.get("properties").is_some_and(Value::is_object) {
                out.push(map);
            } else {
                map.values().for_each(|v| entities(v, out));
            }
        }
        Value::Array(items) => items.iter().for_each(|v| entities(v, out)),
        _ => {}
    }
}

/// One read of the past for each way a tool takes the time.
fn past_reads(graph: &Graph, at: &str) -> Vec<(&'static str, Value)> {
    let hub = graph.hub.as_u64();
    let aql = |query: String| ("query", json!({"language": "aql", "query": query}));
    let mut reads = vec![
        (
            "find_nodes_at_time",
            json!({"label": "P", "valid_time": at, "transaction_time": at}),
        ),
        (
            "find_nodes_at_time",
            json!({"label": "P", "valid_time": at, "transaction_time": at, "use_cursor": true}),
        ),
        (
            "traverse",
            json!({"start_node_id": hub, "edge_label": "R", "as_of_valid_time": at,
                   "as_of_transaction_time": at}),
        ),
        (
            "traverse",
            json!({"start_node_id": hub, "edge_label": "R", "as_of_valid_time": at,
                   "as_of_transaction_time": at, "namespace": ["default", "agent"]}),
        ),
        (
            "traverse",
            json!({"start_node_id": hub, "edge_label": "R", "as_of_valid_time": at,
                   "as_of_transaction_time": at, "use_cursor": true}),
        ),
        (
            "hybrid_query",
            json!({"filter_label": "P", "valid_time": at, "transaction_time": at}),
        ),
        aql(format!("AS OF '{at}', '{at}' MATCH (n:P) RETURN n")),
        aql(format!(
            "AS OF '{at}', '{at}' MATCH (h:Hub)-[r:R]->(n:P) RETURN n"
        )),
        aql(format!(
            "AS OF '{at}', '{at}' MATCH (h:Hub)-[r:R]->(n:P) RETURN r"
        )),
    ];
    if cfg!(feature = "cypher") {
        for clause in ["TIMESTAMP", "SYSTEM_TIME"] {
            reads.push((
                "query",
                json!({"language": "cypher",
                       "query": format!("MATCH (n:P) AS OF {clause} '{at}' RETURN n")}),
            ));
        }
    }
    reads
}

const WRITES_AND_NAMESPACES: [(Later, &str); 4] = [
    (Later::Update, Namespace::DEFAULT),
    (Later::Delete, Namespace::DEFAULT),
    (Later::Update, "agent"),
    (Later::Delete, "agent"),
];

#[test]
fn a_handle_of_a_past_read_returns_the_past_version() {
    for (later, namespace) in WRITES_AND_NAMESPACES {
        let graph = Graph::in_namespace(namespace);
        graph.ok(
            "create_node",
            json!({"label": "Other", "properties": {}, "namespace": "agent"}),
        );
        let at = instant();
        graph.write(later);
        for (tool, mut args) in past_reads(&graph, &at) {
            if namespace != Namespace::DEFAULT && args.get("namespace").is_none() {
                args["namespace"] = json!("all");
            }
            // After the delete, two of the reads have no row: the one whose
            // valid time is now, and the scoped `traverse`, which looks for
            // past edges among the current ones.
            let no_row = args.to_string().contains("SYSTEM_TIME") || args["namespace"].is_array();
            if matches!(later, Later::Delete) && no_row {
                continue;
            }
            let texts = graph.follow_handles(tool, args.clone());
            assert_eq!(texts, ["old 0"], "{later:?} {namespace} {tool} {args}");
        }
    }
}

/// A cursor scan of the current state reads the snapshot of its first page.
#[test]
fn a_handle_of_a_cursor_page_returns_the_version_of_the_snapshot() {
    for (later, namespace) in WRITES_AND_NAMESPACES {
        for (tool, args) in [
            ("list_nodes", json!({"label": "P"})),
            (
                "query",
                json!({"language": "aql", "query": "MATCH (n:P) RETURN n"}),
            ),
        ] {
            // The hub is the first page, and the node with the text the second.
            let graph = Graph::build("P", namespace);
            let mut args = args;
            args["use_cursor"] = json!(true);
            args["limit"] = json!(1);
            args["namespace"] = json!("all");
            instant();
            let first = graph.ok(tool, args);
            instant();
            graph.write(later);
            let texts = graph.follow_handles(tool, json!({"cursor": first["cursor"]}));
            assert_eq!(texts, ["old 0"], "{later:?} {namespace} {tool}");
        }

        // A one-page edge scan: the write comes after the page, before its
        // handle is followed.
        let graph = Graph::in_namespace(namespace);
        instant();
        let args = json!({"node_id": graph.hub.as_u64(), "use_cursor": true});
        let full = graph.ok("get_outgoing_edges", args.clone());
        let cut = graph.cut("get_outgoing_edges", &args, RUNGS[1]);
        instant();
        graph.write(later);
        let fetch = &cut["edges"][0]["properties"]["_budget_omitted"]["fetch"];
        assert_eq!(fetch["tool"], "get_edge_at_time", "{cut}");
        let fetched = graph.ok("get_edge_at_time", fetch["arguments"].clone());
        assert_eq!(
            fetched["edge"]["properties"], full["edges"][0]["properties"],
            "{later:?}"
        );
    }
}

/// A range read shows an entity once for each version in the range.
#[test]
fn a_handle_of_a_range_row_returns_the_version_of_the_row() {
    let graph = Graph::new();
    let from = "2000-01-01T00:00:00Z";
    instant();
    graph.write(Later::Update);
    let to = instant();
    let range = format!("BETWEEN '{from}' AND '{to}'");
    let mut queries = vec![("aql", format!("{range} MATCH (n:P) RETURN n"))];
    if cfg!(feature = "cypher") {
        queries.push(("cypher", format!("MATCH (n:P) {range} RETURN n")));
    }
    for (language, query) in queries {
        let args = json!({"language": language, "query": query});
        let mut texts = graph.follow_handles("query", args);
        texts.sort();
        assert_eq!(texts, ["new 0", "old 0"], "{language}");
    }
}

/// A read of the current state is not pinned: its handles stay `get_node`.
#[test]
fn a_handle_of_a_current_read_is_a_current_read() {
    let graph = Graph::new();
    for (tool, args) in [
        ("list_nodes", json!({"label": "P"})),
        (
            "traverse",
            json!({"start_node_id": graph.hub.as_u64(), "edge_label": "R"}),
        ),
        ("hybrid_query", json!({"filter_label": "P"})),
        (
            "query",
            json!({"language": "aql", "query": "MATCH (n:P) RETURN n"}),
        ),
    ] {
        let cut = graph.cut(tool, &args, RUNGS[1]).to_string();
        assert!(cut.contains("\"get_node\""), "{tool}: {cut}");
        assert!(!cut.contains("at_time"), "{tool}: {cut}");
        assert!(!cut.contains("namespace"), "{tool}: {cut}");
    }
}

/// Reads of the current state that show the node or the edge.
fn current_reads(graph: &Graph) -> Vec<(&'static str, Value)> {
    let (hub, node) = (graph.hub.as_u64(), graph.node.as_u64());
    let aql = |query: &str| ("query", json!({"language": "aql", "query": query}));
    vec![
        ("get_node", json!({"node_id": node})),
        ("get_edge", json!({"edge_id": graph.edge.as_u64()})),
        ("list_nodes", json!({"label": "P"})),
        ("get_outgoing_edges", json!({"node_id": hub})),
        ("get_incoming_edges", json!({"node_id": node})),
        ("traverse", json!({"start_node_id": hub, "edge_label": "R"})),
        ("hybrid_query", json!({"filter_label": "P"})),
        aql("MATCH (n:P) RETURN n"),
        aql("MATCH (h:Hub)-[r:R]->(n:P) RETURN r"),
        aql("MATCH (h:Hub)-[r:R]->(n:P) RETURN r, n"),
    ]
}

#[test]
fn a_handle_finds_an_entity_outside_the_default_namespace() {
    let graph = Graph::in_namespace("agent");
    for (tool, mut args) in current_reads(&graph) {
        args["namespace"] = json!("all");
        let texts = graph.follow_handles(tool, args.clone());
        assert!(!texts.is_empty(), "{tool} {args}");
    }
    let named = [
        ("list_nodes", json!({"label": "P", "namespace": "agent"})),
        (
            "query",
            json!({"language": "aql", "query": "MATCH (n:P) RETURN n",
                   "namespace": ["default", "agent"]}),
        ),
        (
            "query",
            json!({"language": "aql", "query": "USE NAMESPACE agent MATCH (n:P) RETURN n"}),
        ),
    ];
    for (tool, args) in named {
        assert_eq!(graph.follow_handles(tool, args), ["old 0"], "{tool}");
    }
}

/// `RETURN n.bio` shows a node with that property alone. Its handle returns the
/// whole node.
#[test]
fn a_handle_of_a_projected_row_finds_an_entity_outside_the_default_namespace() {
    let graph = Graph::in_namespace("agent");
    for query in [
        "MATCH (n:P) RETURN n.bio",
        "MATCH (h:Hub)-[r:R]->(n:P) RETURN n.bio",
        "MATCH (h:Hub)-[r:R]->(n:P) RETURN r.bio",
    ] {
        let args = json!({"language": "aql", "query": query, "namespace": "all"});
        let full = graph.ok("query", args.clone());
        let bio = &full["rows"][0]["entity"]["properties"]["bio"];
        assert!(bio.is_string(), "{full}");
        let cut = graph.cut("query", &args, RUNGS[0]);
        let fetch = &cut["rows"][0]["entity"]["properties"]["bio"]["fetch"];
        let tool = fetch["tool"].as_str().expect("tool");
        let fetched = graph.ok(tool, fetch["arguments"].clone());
        let mut found = Vec::new();
        entities(&fetched, &mut found);
        assert_eq!(&found[0]["properties"]["bio"], bio, "{query}");
    }
}

/// An entity can be in a namespace that has no registry entry. A read that
/// names the namespace is then refused, so a handle must not name it.
#[test]
fn a_handle_finds_an_entity_of_an_unregistered_namespace() {
    let graph = Graph::in_namespace("agent");
    graph.db.delete_namespace("agent").expect("delete");
    for (tool, mut args) in current_reads(&graph) {
        args["namespace"] = json!("all");
        graph.follow_handles(tool, args);
    }
}

/// Each version of a history, also after the entity is deleted.
#[test]
fn a_handle_finds_a_history_version_outside_the_default_namespace() {
    let graph = Graph::in_namespace("agent");
    instant();
    graph.write(Later::Update);
    instant();
    graph.write(Later::Delete);
    let args = json!({"node_id": graph.node.as_u64()});
    let full = graph.ok("get_node_history", args.clone());
    assert_eq!(full["namespace"], "agent");
    for rung in RUNGS {
        let cut = graph.cut("get_node_history", &args, rung);
        let mut followed = 0;
        for (cut, full) in cut["versions"]
            .as_array()
            .expect("versions")
            .iter()
            .zip(full["versions"].as_array().expect("versions"))
        {
            // The mark of the delete is valid at no time, so no read finds it.
            if full["valid_from"] == full["valid_to"] {
                continue;
            }
            let properties = cut["properties"].as_object().expect("properties");
            for fetch in properties.values().filter_map(|v| v.get("fetch")) {
                let fetched = graph.ok("get_node_at_time", fetch["arguments"].clone());
                assert!(
                    fetched["node"]["properties"] == full["properties"],
                    "{rung} {fetch}: got another version"
                );
                followed += 1;
            }
        }
        assert!(followed >= 2, "{rung}: {cut}");
    }
}

/// A `query` row and a history name a namespace only when it is not `default`,
/// as the other reads do.
#[test]
fn query_rows_and_histories_show_the_namespace() {
    let query = json!({"language": "aql", "query": "MATCH (h:Hub)-[r:R]->(n:P) RETURN r, n",
                       "namespace": "all"});
    for (namespace, shown) in [("agent", json!("agent")), (Namespace::DEFAULT, Value::Null)] {
        let graph = Graph::in_namespace(namespace);
        let response = graph.ok("query", query.clone());
        assert_eq!(response["rows"][0]["r"]["namespace"], shown);
        assert_eq!(response["rows"][0]["n"]["namespace"], shown);
        for (tool, args) in [
            ("get_node_history", json!({"node_id": graph.node.as_u64()})),
            ("get_edge_history", json!({"edge_id": graph.edge.as_u64()})),
        ] {
            assert_eq!(graph.ok(tool, args)["namespace"], shown, "{tool}");
        }
    }
}
