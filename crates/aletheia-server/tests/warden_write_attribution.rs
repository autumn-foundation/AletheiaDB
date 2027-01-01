//! Warden: a write through the daemon must record which API key made it.
//!
//! Threat model: a client holding a writer key for an `aletheia-daemon`
//! changes, retracts, or deletes another key's facts, and the history names
//! nobody. `docs/guides/security-quickstart.md` promises that a write made with
//! an authenticated key stamps the key's name into the version's
//! `provenance.principal`, so that "who wrote this fact" has an answer. The
//! stdio MCP server and the legacy HTTP server do it. The daemon verified the
//! key and then handed the write to an anonymous MCP server, so the version
//! carried no principal, and neither did a signed audit export of it.
//!
//! Every case runs over the REST route and over `/mcp` `tools/call`.

use std::sync::Arc;

use aletheia_server::build_server_client;
use aletheiadb::auth::{AccessClass, AuthMode, AuthStore, Role};
use aletheiadb::core::history::VersionInfo;
use aletheiadb::mcp::AletheiaMcpServer;
use aletheiadb::{AletheiaDB, EdgeId, NodeId, PropertyMapBuilder};
use autumn_web::test::TestClient;
use serde_json::{Value, json};

const MALLORY: &str = "mallory";
const MALLORY_TOKEN: &str = "warden-mallory-token-abcdefghijklmnop";

/// The write tools that store a version, and so must name the key.
const STAMPED: &[(&str, &str)] = &[
    ("create_node", "/nodes"),
    ("update_node", "/nodes/update"),
    ("delete_node", "/nodes/delete"),
    ("delete_node_cascade", "/nodes/delete_cascade"),
    ("retract_node", "/nodes/retract"),
    ("create_edge", "/edges"),
    ("update_edge", "/edges/update"),
    ("delete_edge", "/edges/delete"),
    ("retract_edge", "/edges/retract"),
    ("apply_batch", "/batch"),
];

/// The other write-class tools, each with the reason it is not in [`STAMPED`].
const NOT_STAMPED: &[(&str, &str)] = &[
    ("enable_vector_index", "stores no version"),
    ("enable_property_index", "stores no version"),
    ("drop_property_index", "stores no version"),
    ("enable_unique_constraint", "stores no version"),
    ("create_namespace", "stores no version"),
    ("create_drift_monitor", "stores no version"),
    ("delete_drift_monitor", "stores no version"),
    ("resolve_drift_alarm", "takes no provenance on any surface"),
    ("create_node_with_embedding", "needs a model to run"),
    ("update_node_embedding", "needs a model to run"),
];

#[derive(Clone, Copy, Debug)]
enum Surface {
    Rest,
    Mcp,
}

/// Two nodes and an edge, written before the attack.
struct Seed {
    db: Arc<AletheiaDB>,
    source: NodeId,
    target: NodeId,
    edge: EdgeId,
}

fn seed() -> Seed {
    let db = Arc::new(AletheiaDB::new().expect("create db"));
    let props = |v: &str| PropertyMapBuilder::new().insert("v", v).build();
    let source = db.create_node("Fact", props("a")).expect("source");
    let target = db.create_node("Fact", props("b")).expect("target");
    let edge = db
        .create_edge(source, target, "CITES", props("e"))
        .expect("edge");
    Seed {
        db,
        source,
        target,
        edge,
    }
}

fn client(db: &Arc<AletheiaDB>, mode: AuthMode) -> TestClient {
    let store = Arc::new(AuthStore::new());
    store
        .insert_bootstrap_key(MALLORY, Role::Writer, MALLORY_TOKEN)
        .expect("writer key");
    build_server_client(Arc::clone(db), store, mode)
}

/// Run one write tool as mallory and return its JSON answer.
async fn write(client: &TestClient, surface: Surface, tool: &str, args: Value) -> Value {
    let (path, body) = match surface {
        Surface::Rest => {
            let route = STAMPED.iter().find(|(name, _)| *name == tool);
            (route.expect("known tool").1, args)
        }
        Surface::Mcp => (
            "/mcp",
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": tool, "arguments": args}}),
        ),
    };
    let resp = client
        .post(path)
        .header("authorization", &format!("Bearer {MALLORY_TOKEN}"))
        .json(&body)
        .send()
        .await;
    assert_eq!(resp.status.as_u16(), 200, "{tool}: {}", resp.text());
    let answer: Value = resp.json();
    let answer = match surface {
        Surface::Rest => answer,
        Surface::Mcp => {
            let text = answer["result"]["content"][0]["text"].as_str();
            serde_json::from_str(text.expect("tool result")).expect("tool JSON")
        }
    };
    assert!(answer.get("error").is_none(), "{tool}: {answer}");
    answer
}

fn principal(version: &VersionInfo) -> Option<&str> {
    version.provenance.as_ref().and_then(|p| p.principal())
}

fn last_node_principal(db: &AletheiaDB, id: NodeId) -> Option<String> {
    let history = db.get_node_history(id).expect("node history");
    principal(history.versions.last().expect("a version")).map(str::to_owned)
}

fn last_edge_principal(db: &AletheiaDB, id: EdgeId) -> Option<String> {
    let history = db.get_edge_history(id).expect("edge history");
    principal(history.versions.last().expect("a version")).map(str::to_owned)
}

fn new_id(answer: &Value) -> u64 {
    answer["id"]
        .as_u64()
        .unwrap_or_else(|| panic!("no id in {answer}"))
}

/// Run `tool` on a fresh database and return the principal on each version that
/// it wrote.
async fn principals_after(surface: Surface, mode: AuthMode, tool: &str) -> Vec<Option<String>> {
    let Seed {
        db,
        source,
        target,
        edge,
    } = seed();
    let client = client(&db, mode);
    let node = source.as_u64();
    // The caller names someone else as the source, as a real attacker would.
    let blame = json!({"source": "alice"});

    match tool {
        "create_node" => {
            let args = json!({"label": "Fact", "properties": {"v": "x"}, "provenance": blame});
            let id = new_id(&write(&client, surface, tool, args).await);
            vec![last_node_principal(&db, NodeId::new(id).expect("id"))]
        }
        "update_node" => {
            let args = json!({"node_id": node, "properties": {"v": "x"}, "provenance": blame});
            write(&client, surface, tool, args).await;
            vec![last_node_principal(&db, source)]
        }
        "delete_node" | "retract_node" => {
            let args = json!({"node_id": node, "detach": true});
            write(&client, surface, tool, args).await;
            vec![
                last_node_principal(&db, source),
                last_edge_principal(&db, edge),
            ]
        }
        "delete_node_cascade" => {
            write(&client, surface, tool, json!({"node_id": node})).await;
            vec![
                last_node_principal(&db, source),
                last_edge_principal(&db, edge),
            ]
        }
        "create_edge" => {
            let args = json!({"source_id": node, "target_id": target.as_u64(), "label": "CITES",
                              "properties": {}, "provenance": blame});
            let id = new_id(&write(&client, surface, tool, args).await);
            vec![last_edge_principal(&db, EdgeId::new(id).expect("id"))]
        }
        "update_edge" => {
            let args = json!({"edge_id": edge.as_u64(), "properties": {"v": "x"},
                              "provenance": blame});
            write(&client, surface, tool, args).await;
            vec![last_edge_principal(&db, edge)]
        }
        "delete_edge" | "retract_edge" => {
            write(&client, surface, tool, json!({"edge_id": edge.as_u64()})).await;
            vec![last_edge_principal(&db, edge)]
        }
        "apply_batch" => {
            let args = json!({"operations": [
                {"op": "update_node", "node_id": target.as_u64(), "properties": {"v": "x"},
                 "provenance": blame},
                {"op": "delete_node", "node_id": node, "detach": true},
            ]});
            write(&client, surface, tool, args).await;
            vec![
                last_node_principal(&db, target),
                last_node_principal(&db, source),
                last_edge_principal(&db, edge),
            ]
        }
        other => panic!("no case for {other}"),
    }
}

#[tokio::test]
async fn every_daemon_write_names_the_key_that_made_it() {
    let mut unattributed = Vec::new();
    for surface in [Surface::Rest, Surface::Mcp] {
        for (tool, _) in STAMPED {
            let got = principals_after(surface, AuthMode::Required, tool).await;
            if got.iter().any(|p| p.as_deref() != Some(MALLORY)) {
                unattributed.push(format!("{surface:?} {tool}: {got:?}"));
            }
        }
    }
    assert!(
        unattributed.is_empty(),
        "writes by '{MALLORY}' that history does not attribute to '{MALLORY}':\n{}",
        unattributed.join("\n")
    );
}

/// Anonymous mode has no key to name, so the field stays absent, not
/// `"anonymous"`.
#[tokio::test]
async fn an_anonymous_daemon_write_names_nobody() {
    for surface in [Surface::Rest, Surface::Mcp] {
        for (tool, _) in STAMPED {
            let got = principals_after(surface, AuthMode::Anonymous, tool).await;
            assert!(
                got.iter().all(Option::is_none),
                "{surface:?} {tool}: {got:?}"
            );
        }
    }
}

/// A new write tool must be added to one of the two lists above.
#[test]
fn every_write_tool_is_accounted_for() {
    let mut listed: Vec<&str> = STAMPED
        .iter()
        .chain(NOT_STAMPED)
        .map(|(name, _)| *name)
        .collect();
    let mut write_tools: Vec<&str> = AletheiaMcpServer::tool_access_classes()
        .into_iter()
        .filter(|(_, class)| *class == AccessClass::Write)
        .map(|(name, _)| name)
        .collect();
    listed.sort_unstable();
    write_tools.sort_unstable();
    assert_eq!(listed, write_tools);
}
