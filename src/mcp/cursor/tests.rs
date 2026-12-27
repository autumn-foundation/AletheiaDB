use super::*;

fn seed(tool: &str) -> CursorPayload {
    CursorPayload::seed(
        tool,
        (Timestamp::from(1_000), Timestamp::from(2_000)),
        10,
        serde_json::json!({"label": "Person"}),
    )
}

#[test]
fn round_trips_a_valid_token() {
    let mgr = CursorManager::new();
    let (token, _) = mgr.issue(seed("list_nodes")).expect("issue");
    let decoded = mgr.decode(&token, "list_nodes").expect("decode");
    assert_eq!(decoded.tool, "list_nodes");
    assert_eq!(decoded.svt, 1_000);
    assert_eq!(decoded.stt, 2_000);
    assert_eq!(decoded.limit, 10);
    assert_eq!(decoded.filters["label"], "Person");
    assert!(!decoded.cid.is_empty(), "issue stamps a cursor id");
    assert!(decoded.iat > 0, "issue stamps an issued-at");
}

#[test]
fn token_is_printable_bounded_and_escape_free() {
    let mgr = CursorManager::new();
    let (token, _) = mgr.issue(seed("list_nodes")).expect("issue");
    assert!(token.starts_with(TOKEN_PREFIX));
    assert!(token.len() < MAX_TOKEN_LEN);
    // base64url + '.' + prefix chars only: safe to embed verbatim in JSON,
    // URLs, and shell without escaping.
    assert!(
        token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "token must be printable and escape-free, got {token}"
    );
}

#[test]
fn tampered_payload_is_rejected_as_invalid_argument() {
    let mgr = CursorManager::new();
    let (token, _) = mgr.issue(seed("list_nodes")).expect("issue");
    // Flip a character in the payload segment.
    let body = token.strip_prefix(TOKEN_PREFIX).unwrap();
    let (payload_b64, sig_b64) = body.split_once('.').unwrap();
    let mut chars: Vec<char> = payload_b64.chars().collect();
    // Mutate a middle char to a different valid base64url char.
    let idx = chars.len() / 2;
    chars[idx] = if chars[idx] == 'A' { 'B' } else { 'A' };
    let mutated: String = chars.into_iter().collect();
    let tampered = format!("{TOKEN_PREFIX}{mutated}.{sig_b64}");

    let err = mgr
        .decode(&tampered, "list_nodes")
        .expect_err("must reject");
    assert_eq!(err.code(), McpErrorCode::InvalidArgument);
    assert!(!err.is_retriable());
}

#[test]
fn garbage_and_wrong_prefix_tokens_are_invalid_argument() {
    let mgr = CursorManager::new();
    for bad in [
        "",
        "not-a-cursor",
        "aletheiadb.cursor.v1.@@@.@@@",
        TOKEN_PREFIX,
    ] {
        let err = mgr.decode(bad, "list_nodes").expect_err("must reject");
        assert_eq!(
            err.code(),
            McpErrorCode::InvalidArgument,
            "token {bad:?} should be INVALID_ARGUMENT"
        );
    }
}

#[test]
fn cursor_from_another_server_fails_signature() {
    let a = CursorManager::new();
    let b = CursorManager::new();
    let (token, _) = a.issue(seed("list_nodes")).expect("issue");
    // A different process/secret cannot verify a's token.
    let err = b.decode(&token, "list_nodes").expect_err("must reject");
    assert_eq!(err.code(), McpErrorCode::InvalidArgument);
}

#[test]
fn cursor_replayed_against_wrong_tool_is_rejected() {
    let mgr = CursorManager::new();
    let (token, _) = mgr.issue(seed("list_nodes")).expect("issue");
    let err = mgr
        .decode(&token, "find_nodes_at_time")
        .expect_err("must reject cross-tool replay");
    assert_eq!(err.code(), McpErrorCode::InvalidArgument);
}

#[test]
fn expired_cursor_is_failed_precondition() {
    // Zero TTL -> any token is already expired on decode.
    let mgr = CursorManager::with_config(Duration::from_secs(0), 128);
    let (token, _) = mgr.issue(seed("list_nodes")).expect("issue");
    let err = mgr.decode(&token, "list_nodes").expect_err("must reject");
    assert_eq!(err.code(), McpErrorCode::FailedPrecondition);
    assert!(!err.is_retriable());
}

#[test]
fn exceeding_live_cursor_cap_is_failed_precondition() {
    let mgr = CursorManager::with_config(DEFAULT_CURSOR_TTL, 2);
    mgr.issue(seed("list_nodes")).expect("first");
    mgr.issue(seed("list_nodes")).expect("second");
    let err = mgr.issue(seed("list_nodes")).expect_err("cap exceeded");
    assert_eq!(err.code(), McpErrorCode::FailedPrecondition);
    assert_eq!(err.to_json()["details"]["max_live_cursors"], 2);
}

#[test]
fn continuation_pages_reuse_the_scan_slot_and_do_not_consume_the_cap() {
    // Cap of 1: a single scan must be able to page many times without
    // tripping the cap, because continuation reuses the scan's cursor id.
    let mgr = CursorManager::with_config(DEFAULT_CURSOR_TTL, 1);
    let (first, _) = mgr.issue(seed("list_nodes")).expect("first page");
    let mut decoded = mgr.decode(&first, "list_nodes").expect("decode first");
    for page in 0..50u64 {
        decoded.after = Some(page + 1);
        let (token, _) = mgr
            .issue(decoded.clone())
            .expect("continuation must not trip the cap");
        decoded = mgr
            .decode(&token, "list_nodes")
            .expect("decode continuation");
    }
    assert_eq!(mgr.live_count(), 1, "one scan holds exactly one slot");
}

#[test]
fn expired_cursors_are_reclaimed_and_do_not_pin_the_cap() {
    // TTL 0: every issued cursor is immediately expired, so the registry
    // prunes it on the next issue and the cap is never actually reached --
    // proving expired cursors reclaim their slot (no indefinite pinning).
    let mgr = CursorManager::with_config(Duration::from_secs(0), 2);
    for _ in 0..10 {
        mgr.issue(seed("list_nodes"))
            .expect("expired cursors must not pin the cap");
    }
    assert_eq!(mgr.live_count(), 0, "expired cursors reclaimed");
}

/// A set of parallel cursors opens whole or not at all.
#[test]
fn a_set_of_cursors_that_passes_the_cap_opens_none() {
    let mgr = CursorManager::with_config(Duration::from_secs(60), 3);
    let set = |n| vec![seed("list_nodes"); n];
    mgr.issue_new(set(1)).expect("room for one");
    let error = mgr.issue_new(set(3)).expect_err("only two slots left");
    assert_eq!(error.code(), McpErrorCode::FailedPrecondition);
    assert_eq!(mgr.live_count(), 1);

    let tokens = mgr.issue_new(set(2)).expect("room for two");
    assert_eq!(mgr.live_count(), 3);
    let cid = |token: &String| mgr.decode(token, "list_nodes").expect("live").cid;
    assert_ne!(cid(&tokens[0]), cid(&tokens[1]));

    let mut long = seed("query");
    long.filters = serde_json::json!("x".repeat(9_000));
    let mgr = CursorManager::new();
    let error = mgr
        .issue_new(vec![seed("query"), long])
        .expect_err("too long");
    assert_eq!(error.code(), McpErrorCode::InvalidArgument);
    assert_eq!(mgr.live_count(), 0);
}
