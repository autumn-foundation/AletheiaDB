//! `HttpShardClient` against a local fake shard over real HTTP.
//!
//! The fake answers each request from a fixed route table and records what it
//! received, so the tests check both what the client sends (path, JSON body)
//! and how it maps the shard's answer (success, HTTP error, bad JSON,
//! unhealthy status, refused connection) into `NetworkResult`.

use super::*;
use crate::storage::sharding::network::MigrationBatch;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

/// One recorded request: method, path, body.
type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

/// Start a fake shard. `routes` maps a path to `(status, JSON body)`.
/// Returns the endpoint URL and the record of requests.
fn fake_shard(routes: &[(&str, u16, &str)]) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let routes: HashMap<String, (u16, String)> = routes
        .iter()
        .map(|(p, s, b)| ((*p).to_string(), (*s, (*b).to_string())))
        .collect();
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() || request_line.is_empty() {
                continue;
            }
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let path = parts.next().unwrap_or_default().to_string();
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body).unwrap();
            record.lock().unwrap().push((
                method,
                path.clone(),
                String::from_utf8_lossy(&body).into_owned(),
            ));

            let (status, reply) = routes
                .get(&path)
                .cloned()
                .unwrap_or((404, "{\"error\":\"no route\"}".to_string()));
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (endpoint, seen)
}

fn client(endpoint: String, max_retries: usize) -> HttpShardClient {
    HttpShardClient::new(
        ShardId::new(2).unwrap(),
        RpcConfig {
            endpoint,
            timeout: Duration::from_secs(5),
            max_retries,
            retry_base_delay: Duration::from_millis(1),
            retry_max_delay: Duration::from_millis(2),
            ..RpcConfig::default()
        },
    )
    .unwrap()
}

fn body_json(seen: &Seen, index: usize) -> serde_json::Value {
    serde_json::from_str(&seen.lock().unwrap()[index].2).unwrap()
}

#[test]
fn two_phase_commit_round_trip_sends_the_documented_requests() {
    let (endpoint, seen) = fake_shard(&[
        (
            "/api/v1/2pc/prepare",
            200,
            r#"{"ready":false,"reason":"lock held"}"#,
        ),
        ("/api/v1/2pc/commit", 200, r#"{"success":true}"#),
        ("/api/v1/2pc/abort", 200, r#"{"acknowledged":true}"#),
    ]);
    let client = client(endpoint, 0);
    let ts = HybridTimestamp::new(1_000, 4).ok();

    let prepared = client.prepare(TxId::new(41), &[1, 2, 3], ts).unwrap();
    assert!(!prepared.ready);
    assert_eq!(prepared.reason.as_deref(), Some("lock held"));
    assert!(client.commit(TxId::new(41), ts).unwrap().success);
    assert!(client.abort(TxId::new(41)).unwrap().acknowledged);

    let prepare = body_json(&seen, 0);
    assert_eq!(prepare["tx_id"], 41);
    assert_eq!(prepare["operations"], serde_json::json!([1, 2, 3]));
    assert_eq!(prepare["timestamp"]["wallclock"], 1_000);
    assert_eq!(prepare["timestamp"]["logical"], 4);
    assert_eq!(body_json(&seen, 1)["timestamp"]["logical"], 4);
    assert_eq!(body_json(&seen, 2)["tx_id"], 41);

    let stats = client.stats();
    assert_eq!((stats.request_count, stats.failure_count), (3, 0));
    assert!(stats.healthy && stats.last_success.is_some());
}

#[test]
fn query_state_and_health_map_the_shard_answers() {
    let (endpoint, seen) = fake_shard(&[
        ("/api/v1/query", 200, r#"{"data":[9,8,7]}"#),
        (
            "/api/v1/state",
            200,
            r#"{"shard_id":2,"node_count":10,"edge_count":20,"storage_bytes":30}"#,
        ),
        ("/api/v1/health", 200, r#"{"status":"healthy"}"#),
    ]);
    let client = client(endpoint, 0);

    assert_eq!(client.query(5, b"q").unwrap(), vec![9, 8, 7]);
    let state = client.get_state().unwrap();
    assert_eq!(state.shard_id, ShardId::new(2).unwrap());
    assert_eq!(
        (state.node_count, state.edge_count, state.storage_bytes),
        (10, 20, 30)
    );
    client.health_check().unwrap();

    let seen = seen.lock().unwrap();
    assert_eq!(
        (seen[1].0.as_str(), seen[1].1.as_str()),
        ("GET", "/api/v1/state")
    );
    assert_eq!(seen[2].0, "GET");
}

#[test]
fn migration_calls_send_batch_metadata_and_read_the_reply() {
    let (endpoint, seen) = fake_shard(&[
        (
            "/api/v1/migration/receive",
            200,
            r#"{"accepted":true,"nodes_written":3,"edges_written":1,"error":null}"#,
        ),
        (
            "/api/v1/migration/extract",
            200,
            r#"{"migration_id":6,"batch_number":2,"is_last":true,
                "node_count":0,"edge_count":0,"checksum":77}"#,
        ),
    ]);
    let client = client(endpoint, 0);

    let reply = client
        .receive_migration_batch(MigrationBatch {
            migration_id: 6,
            batch_number: 1,
            is_last: false,
            nodes: Vec::new(),
            edges: Vec::new(),
            checksum: 55,
        })
        .unwrap();
    assert!(reply.accepted);
    assert_eq!((reply.nodes_written, reply.edges_written), (3, 1));

    let batch = client
        .extract_migration_batch(6, &["Person".to_string()], 100, 200)
        .unwrap();
    assert_eq!((batch.migration_id, batch.batch_number), (6, 2));
    assert!(batch.is_last);
    assert_eq!(batch.checksum, 77);

    let sent = body_json(&seen, 0);
    assert_eq!(
        (sent["migration_id"].clone(), sent["checksum"].clone()),
        (6.into(), 55.into())
    );
    let extract = body_json(&seen, 1);
    assert_eq!(extract["labels"], serde_json::json!(["Person"]));
    assert_eq!(
        (extract["batch_size"].clone(), extract["offset"].clone()),
        (100.into(), 200.into())
    );
}

#[test]
fn http_error_status_is_a_protocol_error_and_is_not_retried() {
    let (endpoint, seen) = fake_shard(&[("/api/v1/2pc/abort", 503, r#"{"error":"draining"}"#)]);
    let client = client(endpoint, 3);

    let err = client.abort(TxId::new(1)).unwrap_err();
    assert!(
        matches!(&err, NetworkError::ProtocolError(m) if m.contains("503") && m.contains("draining")),
        "{err:?}"
    );
    assert_eq!(seen.lock().unwrap().len(), 1, "a protocol error is final");
    assert!(!client.is_healthy());
    assert_eq!(client.stats().failure_count, 1);
}

#[test]
fn malformed_reply_is_a_serialization_error() {
    let (endpoint, _) = fake_shard(&[
        ("/api/v1/query", 200, r#"{"rows":[]}"#),
        ("/api/v1/state", 200, "not json"),
    ]);
    let client = client(endpoint, 0);

    assert!(matches!(
        client.query(1, b"").unwrap_err(),
        NetworkError::SerializationError(_)
    ));
    assert!(matches!(
        client.get_state().unwrap_err(),
        NetworkError::SerializationError(_)
    ));
}

#[test]
fn out_of_range_shard_id_in_state_is_a_protocol_error() {
    let (endpoint, _) = fake_shard(&[(
        "/api/v1/state",
        200,
        r#"{"shard_id":65535,"node_count":0,"edge_count":0,"storage_bytes":0}"#,
    )]);
    let err = client(endpoint, 0).get_state().unwrap_err();
    assert!(
        matches!(&err, NetworkError::ProtocolError(m) if m.contains("Invalid shard ID")),
        "{err:?}"
    );
}

/// An unhealthy status is retryable (`ShardUnavailable`): the client retries
/// up to `max_retries` and then reports the shard unavailable.
#[test]
fn unhealthy_status_is_retried_then_reported() {
    let (endpoint, seen) = fake_shard(&[("/api/v1/health", 200, r#"{"status":"degraded"}"#)]);
    let client = client(endpoint, 2);

    let err = client.health_check().unwrap_err();
    assert!(matches!(err, NetworkError::ShardUnavailable(_)), "{err:?}");
    assert_eq!(seen.lock().unwrap().len(), 3, "first try plus two retries");
    assert!(!client.is_healthy());
}

#[test]
fn refused_connection_is_connection_failed_for_post_and_get() {
    // Bind then drop, so the port is closed.
    let endpoint = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let client = client(endpoint, 0);
    assert!(matches!(
        client.commit(TxId::new(1), None).unwrap_err(),
        NetworkError::ConnectionFailed { .. }
    ));
    assert!(matches!(
        client.get_state().unwrap_err(),
        NetworkError::ConnectionFailed { .. }
    ));
}

/// A shard that accepts the connection but never answers trips the client
/// timeout, which surfaces as `Timeout` naming the operation path.
#[test]
fn silent_shard_is_a_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let held = std::thread::spawn(move || {
        let conns: Vec<_> = listener.incoming().take(2).collect();
        std::thread::sleep(Duration::from_secs(2));
        drop(conns);
    });
    let client = HttpShardClient::new(
        ShardId::new(2).unwrap(),
        RpcConfig {
            endpoint,
            timeout: Duration::from_millis(200),
            max_retries: 0,
            ..RpcConfig::default()
        },
    )
    .unwrap();

    let err = client.abort(TxId::new(1)).unwrap_err();
    assert!(
        matches!(&err, NetworkError::Timeout { operation, .. } if operation == "/api/v1/2pc/abort"),
        "{err:?}"
    );
    let err = client.health_check().unwrap_err();
    assert!(matches!(err, NetworkError::Timeout { .. }), "{err:?}");
    held.join().unwrap();
}
