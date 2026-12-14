//! The typed tool wrappers and `tools/call` over the real MCP protocol
//! (Issue #3948).
//!
//! Every typed wrapper must answer exactly what the name-keyed dispatch
//! answers for the same arguments: a client that calls through the rmcp
//! router and one that calls `dispatch_tool_json` see one contract.

use std::sync::Arc;

use super::AletheiaMcpServer;
use crate::db::AletheiaDB;
use crate::mcp::tools::{
    CreateNodeWithEmbeddingRequest, DesignateSubjectRequest, DesignationTargetInput,
    EmbedQueryRequest, EmbedTextRequest, EraseSubjectRequest, UpdateNodeEmbeddingRequest,
};

fn make_server() -> AletheiaMcpServer {
    AletheiaMcpServer::new(Arc::new(AletheiaDB::new().expect("db init")))
}

fn parse(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("tool output is not JSON ({e}): {text}"))
}

/// The four embedding wrappers equal the dispatched tools. Without a
/// configured model each answers the same structured error; with the
/// `embeddings` feature and a model they answer the same embedding.
#[test]
fn embedding_wrappers_match_dispatch() {
    let server = make_server();
    let created = parse(&server.dispatch_tool_json(
        "create_node",
        serde_json::json!({"label": "Doc", "properties": {"title": "a"}}),
    ));
    let node_id = created["id"].as_u64().expect("node id");

    let query = EmbedQueryRequest {
        text: "hello".into(),
        model: Some("advisory".into()),
    };
    assert_eq!(
        parse(&server.embed_query(query.clone())),
        parse(&server.dispatch_tool_json(
            "embed_query",
            serde_json::to_value(&query).expect("serialize")
        ))
    );

    let texts = EmbedTextRequest {
        texts: vec!["one".into(), "two".into()],
        model: None,
        max_chunks: Some(4),
    };
    assert_eq!(
        parse(&server.embed_text(texts.clone())),
        parse(&server.dispatch_tool_json(
            "embed_text",
            serde_json::to_value(&texts).expect("serialize")
        ))
    );

    let update = UpdateNodeEmbeddingRequest {
        node_id,
        text: "updated".into(),
        embedding_property: "embedding".into(),
        valid_time: None,
    };
    let typed_update = parse(&server.update_node_embedding(update.clone()));
    assert_eq!(
        typed_update,
        parse(&server.dispatch_tool_json(
            "update_node_embedding",
            serde_json::to_value(&update).expect("serialize")
        ))
    );

    // Creation is not idempotent, so compare shapes: both fail the same way
    // without a model, or both create a node.
    let create = CreateNodeWithEmbeddingRequest {
        label: "Doc".into(),
        text: "body".into(),
        embedding_property: "embedding".into(),
        properties: None,
        valid_time: None,
        provenance: None,
    };
    let typed = parse(&server.create_node_with_embedding(create.clone()));
    let dispatched = parse(&server.dispatch_tool_json(
        "create_node_with_embedding",
        serde_json::to_value(&create).expect("serialize"),
    ));
    assert_eq!(
        typed["error"], dispatched["error"],
        "{typed} vs {dispatched}"
    );
    assert_eq!(
        typed.get("id").is_some(),
        dispatched.get("id").is_some(),
        "{typed} vs {dispatched}"
    );
}

/// The crypto-shred wrappers equal the dispatched tools. A database without
/// encryption refuses both with `FAILED_PRECONDITION`.
#[test]
fn subject_wrappers_match_dispatch_and_refuse_without_encryption() {
    let server = make_server();
    let created = parse(&server.dispatch_tool_json(
        "create_node",
        serde_json::json!({"label": "Person", "properties": {"email": "x"}}),
    ));
    let node_id = created["id"].as_u64().expect("node id");

    let designate = DesignateSubjectRequest {
        subject_id: "subject-1".into(),
        targets: vec![DesignationTargetInput {
            entity_kind: "node".into(),
            id: node_id,
            keys: Some(vec!["email".into()]),
        }],
    };
    let typed = parse(&server.designate_subject(designate.clone()));
    assert_eq!(
        typed,
        parse(&server.dispatch_tool_json(
            "designate_subject",
            serde_json::to_value(&designate).expect("serialize")
        ))
    );
    assert_eq!(typed["error"]["code"], "FAILED_PRECONDITION", "{typed}");

    let erase = EraseSubjectRequest {
        subject_id: "subject-1".into(),
    };
    let typed = parse(&server.erase_subject(erase.clone()));
    assert_eq!(
        typed,
        parse(&server.dispatch_tool_json(
            "erase_subject",
            serde_json::to_value(&erase).expect("serialize")
        ))
    );
    assert_eq!(typed["error"]["code"], "FAILED_PRECONDITION", "{typed}");
}

/// A line-delimited JSON-RPC client over an in-memory duplex.
struct ProtocolClient {
    lines: tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    write: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    next_id: u64,
    server: tokio::task::JoinHandle<()>,
}

impl ProtocolClient {
    async fn connect(server: AletheiaMcpServer) -> Self {
        use rmcp::ServiceExt;
        use tokio::io::AsyncBufReadExt;

        let (client_io, server_io) = tokio::io::duplex(1 << 22);
        let server = tokio::spawn(async move {
            let running = server
                .serve(tokio::io::split(server_io))
                .await
                .expect("serve");
            let _ = running.waiting().await;
        });
        let (read, write) = tokio::io::split(client_io);
        let mut client = Self {
            lines: tokio::io::BufReader::new(read).lines(),
            write,
            next_id: 1,
            server,
        };
        client
            .request(
                "initialize",
                serde_json::json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "0"}
                }),
            )
            .await;
        client
            .send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        client
    }

    async fn send(&mut self, frame: serde_json::Value) {
        use tokio::io::AsyncWriteExt;
        let mut line = frame.to_string();
        line.push('\n');
        self.write.write_all(line.as_bytes()).await.expect("write");
    }

    async fn request(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
        .await;
        loop {
            let line = self
                .lines
                .next_line()
                .await
                .expect("read")
                .expect("server closed the stream");
            let frame: serde_json::Value = serde_json::from_str(&line).expect("json frame");
            if frame["id"] == id {
                return frame;
            }
        }
    }

    /// `tools/call`, returning the tool's JSON payload.
    async fn call(&mut self, name: &str, arguments: serde_json::Value) -> serde_json::Value {
        let frame = self
            .request(
                "tools/call",
                serde_json::json!({"name": name, "arguments": arguments}),
            )
            .await;
        let text = frame["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("no text content: {frame}"));
        parse(text)
    }
}

impl Drop for ProtocolClient {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// `tools/call` reaches the same dispatch as the in-process API: a node
/// created over the protocol reads back over the protocol, and an unknown tool
/// is a structured error rather than a protocol failure.
#[tokio::test]
async fn tools_call_over_the_protocol_dispatches_tools() {
    let mut client = ProtocolClient::connect(make_server()).await;

    let created = client
        .call(
            "create_node",
            serde_json::json!({"label": "Person", "properties": {"name": "Ada"}}),
        )
        .await;
    let node_id = created["id"]
        .as_u64()
        .unwrap_or_else(|| panic!("{created}"));

    let read = client
        .call("get_node", serde_json::json!({"node_id": node_id}))
        .await;
    assert_eq!(read["label"], "Person", "{read}");
    assert_eq!(read["properties"]["name"], "Ada", "{read}");

    let unknown = client.call("no_such_tool", serde_json::json!({})).await;
    assert!(unknown.get("error").is_some(), "{unknown}");
}

/// `await_changes` takes the async long-poll path in `call_tool`: with no
/// change it returns at its timeout, and a write committed before the call
/// is delivered from a token taken before that write.
#[tokio::test]
async fn await_changes_over_the_protocol_uses_the_async_path() {
    let server = make_server();
    let mut client = ProtocolClient::connect(server.clone()).await;

    let idle = client
        .call("await_changes", serde_json::json!({"timeout_ms": 50}))
        .await;
    assert_eq!(idle["timed_out"], true, "{idle}");
    let token = idle["resume_token"]
        .as_str()
        .unwrap_or_else(|| panic!("no resume_token: {idle}"))
        .to_string();
    assert_eq!(idle["changes"].as_array().map(Vec::len), Some(0), "{idle}");

    server.dispatch_tool_json(
        "create_node",
        serde_json::json!({"label": "Event", "properties": {}}),
    );
    let delivered = client
        .call(
            "await_changes",
            serde_json::json!({"from_token": token, "timeout_ms": 2000}),
        )
        .await;
    let changes = delivered["changes"]
        .as_array()
        .unwrap_or_else(|| panic!("no changes: {delivered}"));
    assert!(!changes.is_empty(), "{delivered}");

    // Malformed arguments are answered on the async path too.
    let bad = client
        .call("await_changes", serde_json::json!({"timeout_ms": "soon"}))
        .await;
    assert_eq!(bad["error"]["code"], "INVALID_ARGUMENT", "{bad}");
}

/// A stdio session whose key is revoked while `await_changes` waits gets the
/// uniform `UNAUTHENTICATED` error, not the changes committed after the
/// revocation ("revocation is immediate", `security-quickstart.md`). Both the
/// async `tools/call` path and the sync dispatch path re-check the key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn await_changes_after_key_revocation_is_unauthenticated() {
    use crate::auth::{AuthMode, AuthStore, Role, SecretString};
    use crate::mcp::McpAuthConfig;

    let store = Arc::new(AuthStore::new());
    let (principal, key) = store.create_key("agent", Role::Reader).expect("key");
    let db = Arc::new(AletheiaDB::new().expect("db init"));
    let server = AletheiaMcpServer::with_auth(
        Arc::clone(&db),
        McpAuthConfig::new(AuthMode::Required, Arc::clone(&store))
            .with_credential(SecretString::new(key.as_str())),
    );
    let mut client = ProtocolClient::connect(server.clone()).await;

    // Control: while the key is valid the long-poll answers normally.
    let idle = client
        .call("await_changes", serde_json::json!({"timeout_ms": 20}))
        .await;
    assert_eq!(idle["timed_out"], true, "{idle}");

    let revoke_then_write = {
        let store = Arc::clone(&store);
        let db = Arc::clone(&db);
        let id = principal.id.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert!(store.revoke(&id).expect("revoke"));
            db.create_node("RevokedSentinel", crate::PropertyMap::new())
                .expect("write");
        }
    };
    let (answer, ()) = tokio::join!(
        client.call(
            "await_changes",
            serde_json::json!({"timeout_ms": 10000, "namespace": "all"}),
        ),
        revoke_then_write,
    );
    assert!(
        !answer.to_string().contains("RevokedSentinel"),
        "a change committed after revocation reached the revoked session: {answer}"
    );
    assert_eq!(answer["error"]["code"], "UNAUTHENTICATED", "{answer}");

    // The sync dispatch path answers the same once the key is gone.
    let sync =
        parse(&server.dispatch_tool_json("await_changes", serde_json::json!({"timeout_ms": 20})));
    assert_eq!(sync["error"]["code"], "UNAUTHENTICATED", "{sync}");
}
