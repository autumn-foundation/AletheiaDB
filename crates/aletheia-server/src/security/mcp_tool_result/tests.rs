use super::*;
use serde_json::json;

fn rpc(text: &str, is_error: bool) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": { "content": [{ "type": "text", "text": text }], "isError": is_error },
    })
}

fn respond(content_type: &str, body: String) -> Response<Body> {
    Response::builder()
        .header(CONTENT_TYPE, content_type)
        .header(CONTENT_LENGTH, body.len())
        .body(Body::from(body))
        .expect("response")
}

/// The body after `flag_tool_error`, with its `Content-Length` checked.
async fn flag(content_type: &str, body: String) -> String {
    let response = flag_tool_error(respond(content_type, body)).await;
    let length = response.headers()[CONTENT_LENGTH].clone();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    assert_eq!(length, bytes.len().to_string().as_str());
    String::from_utf8(bytes.to_vec()).expect("utf-8")
}

async fn assert_untouched(content_type: &str, body: String) {
    assert_eq!(flag(content_type, body.clone()).await, body);
}

#[tokio::test]
async fn an_error_envelope_is_flagged_and_its_text_is_kept() {
    let plain = json!({"error": {"code": "NOT_FOUND", "message": "no \"x\"", "retriable": false}});
    let refusal = json!({
        "connected_edges": 2,
        "error": {"code": "FAILED_PRECONDITION", "message": "m", "retriable": false, "details": {}},
    });
    for payload in [plain, refusal] {
        let text = payload.to_string();
        let out = flag("application/json", rpc(&text, false).to_string()).await;
        let out: Value = serde_json::from_str(&out).expect("json");
        assert_eq!(out, rpc(&text, true));
    }
}

#[tokio::test]
async fn a_success_is_left_byte_identical() {
    for payload in [
        json!({"id": 1, "label": "Person"}),
        // User data that looks like an envelope is never at the top level.
        json!({"properties": {"error": {"code": "X", "message": "m", "retriable": true}}}),
        // A top-level `error` that is not the envelope.
        json!({"error": null}),
        json!({"error": {"code": "X"}}),
        json!([{"error": {"code": "X", "message": "m", "retriable": true}}]),
    ] {
        let body = rpc(&payload.to_string(), false).to_string();
        assert_untouched("application/json", body).await;
    }
}

#[tokio::test]
async fn other_bodies_are_left_byte_identical() {
    let envelope = json!({"error": {"code": "X", "message": "m", "retriable": true}}).to_string();
    // Already an error.
    assert_untouched("application/json", rpc(&envelope, true).to_string()).await;
    // A JSON-RPC protocol error has no `result`.
    let protocol =
        json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602, "message": r#""error""#}});
    assert_untouched("application/json", protocol.to_string()).await;
    // Not JSON.
    assert_untouched("application/json", format!("{{{ESCAPED_ERROR_KEY}")).await;
    // A stream is not buffered.
    assert_untouched("text/event-stream", rpc(&envelope, false).to_string()).await;
}

#[tokio::test]
async fn a_body_that_fails_to_read_is_an_internal_error() {
    let broken = tokio_stream::iter([Err::<Bytes, _>(std::io::Error::other("cut"))]);
    let response = Response::builder()
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from_stream(broken))
        .expect("response");
    let status = flag_tool_error(response).await.status();
    assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
}
