use super::*;

async fn body_json(response: Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    serde_json::from_slice(&bytes).expect("json body")
}

#[test]
fn classify_status_covers_the_table() {
    let cases = [
        (400, "INVALID_ARGUMENT", false),
        (401, "UNAUTHENTICATED", false),
        (403, "PERMISSION_DENIED", false),
        (404, "NOT_FOUND", false),
        (405, "INVALID_ARGUMENT", false),
        (408, "UNAVAILABLE", true),
        (409, "CONFLICT", false),
        (412, "FAILED_PRECONDITION", false),
        (413, "RESOURCE_EXHAUSTED", false),
        (415, "INVALID_ARGUMENT", false),
        (422, "INVALID_ARGUMENT", false),
        (429, "RESOURCE_EXHAUSTED", true),
        (431, "INVALID_ARGUMENT", false),
        (500, "INTERNAL", false),
        (501, "INTERNAL", false),
        (502, "UNAVAILABLE", true),
        (503, "UNAVAILABLE", true),
        (504, "UNAVAILABLE", true),
    ];
    for (status, code, retriable) in cases {
        let s = StatusCode::from_u16(status).expect("status");
        assert_eq!(classify_status(s), (code, retriable), "status {status}");
    }
}

#[tokio::test]
async fn problem_json_detail_becomes_the_message() {
    let r = plain(
        StatusCode::NOT_FOUND,
        Some("application/problem+json"),
        r#"{"title":"Not Found","detail":"No route matches /x","status":404}"#,
    );
    let out = rewrite(r, None, "/x").await;
    assert_eq!(out.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        out.headers()[header::CONTENT_TYPE],
        "application/json",
        "the envelope is plain JSON"
    );
    let v = body_json(out).await;
    assert_eq!(v["error"]["code"], "NOT_FOUND");
    assert_eq!(v["error"]["message"], "No route matches /x");
    assert_eq!(v["error"]["retriable"], false);
}

#[tokio::test]
async fn axum_text_rejection_becomes_invalid_argument() {
    let r = plain(
        StatusCode::UNPROCESSABLE_ENTITY,
        Some("text/plain; charset=utf-8"),
        "Failed to deserialize the JSON body into the target type: missing field `label`",
    );
    let v = body_json(rewrite(r, None, "/x").await).await;
    assert_eq!(v["error"]["code"], "INVALID_ARGUMENT");
    assert_eq!(
        v["error"]["message"],
        "Failed to deserialize the JSON body into the target type: missing field `label`"
    );
}

#[tokio::test]
async fn empty_405_gets_reason_phrase_and_allowed_methods() {
    let mut r = plain(StatusCode::METHOD_NOT_ALLOWED, None, "");
    r.headers_mut()
        .insert(header::ALLOW, "GET,HEAD".parse().expect("allow"));
    let out = rewrite(r, None, "/x").await;
    assert_eq!(out.headers()[header::ALLOW], "GET,HEAD", "Allow survives");
    let v = body_json(out).await;
    assert_eq!(v["error"]["code"], "INVALID_ARGUMENT");
    assert_eq!(v["error"]["message"], "method not allowed");
    assert_eq!(
        v["error"]["details"]["allowed_methods"],
        json!(["GET", "HEAD"])
    );
}

#[tokio::test]
async fn rate_limit_429_keeps_its_headers_and_is_retriable() {
    let mut r = plain(
        StatusCode::TOO_MANY_REQUESTS,
        Some("application/problem+json"),
        r#"{"title":"Too Many Requests","detail":"Rate limit exceeded"}"#,
    );
    let h = r.headers_mut();
    h.insert(header::RETRY_AFTER, "7".parse().expect("hv"));
    h.insert("x-ratelimit-limit", "20".parse().expect("hv"));
    h.insert("x-ratelimit-remaining", "0".parse().expect("hv"));
    let out = rewrite(r, None, "/x").await;
    assert_eq!(out.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        out.headers()[header::RETRY_AFTER],
        "7",
        "the limiter's Retry-After wins over the envelope's 1 s default"
    );
    assert_eq!(out.headers()["x-ratelimit-limit"], "20");
    let v = body_json(out).await;
    assert_eq!(v["error"]["code"], "RESOURCE_EXHAUSTED");
    assert_eq!(v["error"]["retriable"], true);
    assert_eq!(v["error"]["details"]["reason"], "rate_limit");
    assert_eq!(v["error"]["details"]["retry_after_secs"], 7);
}

#[tokio::test]
async fn payload_too_large_reports_the_configured_limit() {
    let r = plain(
        StatusCode::PAYLOAD_TOO_LARGE,
        Some("text/plain"),
        "Failed to buffer the request body: length limit exceeded",
    );
    let v = body_json(rewrite(r, Some(4096), "/x").await).await;
    assert_eq!(v["error"]["code"], "RESOURCE_EXHAUSTED");
    assert_eq!(v["error"]["retriable"], false);
    assert_eq!(v["error"]["details"]["reason"], "request_body_too_large");
    assert_eq!(v["error"]["details"]["limit_bytes"], 4096);
}

#[tokio::test]
async fn internal_errors_never_leak_framework_text() {
    let r = plain(
        StatusCode::INTERNAL_SERVER_ERROR,
        Some("text/plain"),
        "panicked at src/secret.rs:42: db password is hunter2",
    );
    let v = body_json(rewrite(r, None, "/x").await).await;
    assert_eq!(v["error"]["code"], "INTERNAL");
    assert_eq!(v["error"]["message"], "internal server error");
}

#[tokio::test]
async fn json_error_bodies_and_successes_pass_through() {
    let ours = plain(
        StatusCode::BAD_REQUEST,
        Some("application/json"),
        r#"{"error":{"code":"INVALID_ARGUMENT","message":"m","retriable":false}}"#,
    );
    let out = rewrite(ours, None, "/x").await;
    let v = body_json(out).await;
    assert_eq!(
        v["error"]["message"], "m",
        "an existing envelope is untouched"
    );

    let ok = plain(StatusCode::OK, Some("text/plain"), "fine");
    let out = rewrite(ok, None, "/x").await;
    assert_eq!(out.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(out.into_body(), usize::MAX)
        .await
        .expect("body");
    assert_eq!(&bytes[..], b"fine");
}

#[tokio::test]
async fn empty_404_names_the_path_like_autumn() {
    let r = plain(StatusCode::NOT_FOUND, None, "");
    let v = body_json(rewrite(r, None, "/no/such").await).await;
    assert_eq!(v["error"]["code"], "NOT_FOUND");
    assert_eq!(v["error"]["message"], "No route matches /no/such");
}

#[test]
fn long_messages_are_cut_short() {
    let long = "x".repeat(MAX_MESSAGE_CHARS + 50);
    let cut = truncate_chars(&long, MAX_MESSAGE_CHARS);
    assert_eq!(
        cut.chars().count(),
        MAX_MESSAGE_CHARS + 1,
        "plus the ellipsis"
    );
}

#[test]
fn exception_filter_rewrites_problem_json_from_the_error_info() {
    let filter = EnvelopeExceptionFilter::default();
    let info = AutumnErrorInfo {
        status: StatusCode::SERVICE_UNAVAILABLE,
        message: "request timed out".to_owned(),
        details: None,
        problem_type: None,
        backtrace_string: None,
    };
    let r = plain(
        StatusCode::SERVICE_UNAVAILABLE,
        Some("application/problem+json"),
        "{}",
    );
    let out = filter.filter(&info, r);
    assert_eq!(out.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(out.headers()[header::CONTENT_TYPE], "application/json");
    assert!(out.headers().contains_key(header::RETRY_AFTER));
}

#[test]
fn exception_filter_leaves_json_alone() {
    let filter = EnvelopeExceptionFilter::default();
    let info = AutumnErrorInfo {
        status: StatusCode::BAD_REQUEST,
        message: "x".to_owned(),
        details: None,
        problem_type: None,
        backtrace_string: None,
    };
    let r = plain(StatusCode::BAD_REQUEST, Some("application/json"), "{}");
    let out = filter.filter(&info, r);
    assert_eq!(out.headers()[header::CONTENT_TYPE], "application/json");
}
