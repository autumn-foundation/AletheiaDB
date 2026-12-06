use super::*;

#[test]
fn a_base_url_gains_the_mcp_path() {
    assert_eq!(
        DaemonClientConfig::new("http://127.0.0.1:1963").endpoint(),
        "http://127.0.0.1:1963/mcp"
    );
}

#[test]
fn a_trailing_slash_does_not_double_up() {
    assert_eq!(
        DaemonClientConfig::new("http://127.0.0.1:1963/").endpoint(),
        "http://127.0.0.1:1963/mcp"
    );
}

#[test]
fn an_explicit_mcp_endpoint_is_kept() {
    assert_eq!(
        DaemonClientConfig::new("http://127.0.0.1:1963/mcp").endpoint(),
        "http://127.0.0.1:1963/mcp"
    );
}

#[test]
fn a_reverse_proxy_path_is_respected() {
    assert_eq!(
        DaemonClientConfig::new("https://gateway.example/aletheia/mcp").endpoint(),
        "https://gateway.example/aletheia/mcp"
    );
}

#[test]
fn a_bare_authority_gets_http_and_the_mcp_path() {
    assert_eq!(
        DaemonClientConfig::new("127.0.0.1:1963").endpoint(),
        "http://127.0.0.1:1963/mcp"
    );
}

#[test]
fn https_is_preserved() {
    assert_eq!(
        DaemonClientConfig::new("https://db.internal:8443").endpoint(),
        "https://db.internal:8443/mcp"
    );
}

#[test]
fn the_flag_supplies_the_url() {
    let args = vec!["--daemon-url".to_string(), "http://d:1963".to_string()];
    let resolved = DaemonClientConfig::resolve(&args)
        .expect("valid flag")
        .expect("daemon mode");
    assert_eq!(resolved.endpoint(), "http://d:1963/mcp");
}

#[test]
fn the_inline_flag_form_supplies_the_url() {
    let args = vec!["--daemon-url=http://d:1963".to_string()];
    let resolved = DaemonClientConfig::resolve(&args)
        .expect("valid flag")
        .expect("daemon mode");
    assert_eq!(resolved.endpoint(), "http://d:1963/mcp");
}

#[test]
fn a_valueless_flag_is_an_error_not_a_silent_embedded_fallback() {
    let args = vec!["--daemon-url".to_string()];
    let error = DaemonClientConfig::resolve(&args).expect_err("must not fall back silently");
    assert!(
        error.contains("--daemon-url"),
        "actionable message: {error}"
    );
}

#[test]
fn an_empty_inline_flag_is_an_error() {
    let args = vec!["--daemon-url=".to_string()];
    assert!(DaemonClientConfig::resolve(&args).is_err());
}

#[test]
fn no_flag_and_no_env_means_embedded_mode() {
    // Explicitly ignore any ambient env by asserting only the flag path
    // when the variable is absent; `resolve` reads the process env, which
    // the test harness shares, so this asserts the flag-free branch only
    // when the operator has not opted in.
    if std::env::var(DAEMON_URL_ENV).is_ok() {
        return;
    }
    assert!(
        DaemonClientConfig::resolve(&[]).expect("no flag").is_none(),
        "without a daemon URL the caller stays embedded"
    );
}

#[test]
fn an_empty_api_key_is_not_forwarded() {
    let config = DaemonClientConfig::new("http://d:1963").with_api_key("   ");
    assert!(
        !config.has_api_key(),
        "a blank credential must not become an `Authorization: Bearer ` header"
    );
}

#[test]
fn sse_frames_become_individual_messages() {
    let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n\
                    event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n";
    let messages = parse_sse_messages(body);
    assert_eq!(messages.len(), 2, "one message per data frame");
    assert_eq!(messages[0]["id"], json!(1));
    assert_eq!(messages[1]["method"], "notifications/progress");
}

#[test]
fn sse_parsing_skips_non_data_lines_and_blank_frames() {
    let body = ": keepalive\nevent: message\ndata:\n\ndata: {\"ok\":true}\n\n";
    let messages = parse_sse_messages(body);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["ok"], json!(true));
}

#[test]
fn transport_errors_are_reported_against_the_originating_request() {
    let error = transport_error(json!(17), "daemon unreachable");
    assert_eq!(error["id"], json!(17));
    assert_eq!(error["error"]["code"], json!(JSONRPC_TRANSPORT_ERROR));
    assert_eq!(error["error"]["message"], "daemon unreachable");
}

#[test]
fn excerpts_are_bounded() {
    let long = "x".repeat(1000);
    let excerpt = excerpt(&long);
    assert!(excerpt.chars().count() <= 201, "bounded: {}", excerpt.len());
    assert!(excerpt.ends_with('…'));
}

#[tokio::test]
async fn a_client_disconnect_ends_the_relay_cleanly() {
    // EOF on stdin with no frames: the relay returns Ok, which is what makes
    // the proxy process exit 0 when its MCP client disconnects.
    let input = tokio::io::BufReader::new(std::io::Cursor::new(Vec::<u8>::new()));
    let mut output = Vec::new();
    let result = run_stdio_proxy(
        DaemonClientConfig::new("http://127.0.0.1:1"),
        input,
        &mut output,
    )
    .await;
    assert!(result.is_ok(), "client disconnect is a clean shutdown");
    assert!(output.is_empty(), "no frames in, no frames out");
}

#[tokio::test]
async fn an_unreachable_daemon_answers_with_a_jsonrpc_error_not_a_hang() {
    // Port 1 is never a live daemon. The relay must answer the request so
    // the agent sees a diagnosable failure instead of a dead pipe.
    let frame = "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/list\"}\n";
    let input = tokio::io::BufReader::new(std::io::Cursor::new(frame.as_bytes().to_vec()));
    let mut output = Vec::new();
    run_stdio_proxy(
        DaemonClientConfig::new("http://127.0.0.1:1")
            .with_connect_timeout(Duration::from_millis(500))
            .with_request_timeout(Duration::from_secs(2)),
        input,
        &mut output,
    )
    .await
    .expect("relay ends cleanly");

    let text = String::from_utf8(output).expect("utf8");
    let reply: Value = serde_json::from_str(text.trim()).expect("one JSON line");
    assert_eq!(reply["id"], json!(5), "answered against the right request");
    assert_eq!(reply["error"]["code"], json!(JSONRPC_TRANSPORT_ERROR));
    let message = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("aletheia daemon status"),
        "the error tells the operator how to diagnose it: {message}"
    );
}

#[tokio::test]
async fn an_unreachable_daemon_does_not_fabricate_a_reply_to_a_notification() {
    let frame = "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n";
    let input = tokio::io::BufReader::new(std::io::Cursor::new(frame.as_bytes().to_vec()));
    let mut output = Vec::new();
    run_stdio_proxy(
        DaemonClientConfig::new("http://127.0.0.1:1")
            .with_connect_timeout(Duration::from_millis(500))
            .with_request_timeout(Duration::from_secs(2)),
        input,
        &mut output,
    )
    .await
    .expect("relay ends cleanly");
    assert!(
        output.is_empty(),
        "a notification expects no response, even on failure"
    );
}
