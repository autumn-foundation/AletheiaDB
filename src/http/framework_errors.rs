//! Render framework-answered HTTP errors in the #3234 error envelope.
//!
//! autumn-web and axum answer some requests before an AletheiaDB handler
//! produces a response: an unknown route (404), a wrong method (405), an
//! oversized body (413), a body that is not JSON or has the wrong shape
//! (400 / 415 / 422), a bad `Host` header (400), the native rate limiter (429),
//! load shedding or a request deadline (503). Left alone, these come back as
//! `application/problem+json` (autumn), `text/plain` (axum extractor
//! rejections), or an empty body (405). An LLM or SDK that branches on
//! `error.code` / `error.retriable` (Issue #3234) then has nothing to branch on.
//!
//! Both HTTP servers (the legacy `aletheiadb::http` server and the
//! `aletheia-server` daemon) install two pieces that share one status table,
//! [`classify_status`] (Issue #3915):
//!
//! - [`FrameworkErrorLayer`], a tower layer in autumn's app-wide user-layer
//!   slot. That slot is outside the rate limiter, body limit, load shedding,
//!   trusted-host check, and the handlers, so the layer sees all of their
//!   errors. It rewrites an error response whose body is not `application/json`
//!   into the envelope. Responses that are already `application/json` (our own
//!   envelopes, MCP JSON-RPC bodies) and every success response pass through
//!   untouched. The legacy server's plain-axum test router mounts the same
//!   layer, so the parity suites see the production shape.
//! - [`EnvelopeExceptionFilter`], an autumn `ExceptionFilter` for the few errors
//!   produced *outside* that slot, such as the request-deadline 503. autumn runs
//!   user filters after its own `ProblemDetailsFilter`, so this filter has the
//!   last word.
//!
//! The rewritten response keeps the original status and the original headers
//! (`Retry-After`, `X-RateLimit-*`, `Allow`, `X-Request-Id`, CORS), except the
//! ones that describe the old body.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use autumn_web::middleware::{AutumnErrorInfo, ExceptionFilter};
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::http::error::AletheiaHttpError;

/// The most bytes of a framework error body read to recover its message.
/// Framework error bodies are a few hundred bytes; a longer one is cut short.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// The most characters of a framework message carried into `error.message`.
const MAX_MESSAGE_CHARS: usize = 512;

/// The #3234 code and retriable flag for a framework-answered HTTP status.
///
/// This is the single table both servers use for errors that no AletheiaDB
/// handler classified. (Database errors use `Error::classify` in
/// `src/core/error_code.rs`; this table only covers HTTP statuses.)
///
/// | Status | Code | Retriable |
/// |---|---|---|
/// | 401 | `UNAUTHENTICATED` | no |
/// | 403 | `PERMISSION_DENIED` | no |
/// | 404 | `NOT_FOUND` | no |
/// | 408 | `UNAVAILABLE` | yes |
/// | 409 | `CONFLICT` | no |
/// | 412 | `FAILED_PRECONDITION` | no |
/// | 413 | `RESOURCE_EXHAUSTED` | no |
/// | 429 | `RESOURCE_EXHAUSTED` | yes |
/// | other 4xx (400, 405, 415, 422, ...) | `INVALID_ARGUMENT` | no |
/// | 502, 503, 504 | `UNAVAILABLE` | yes |
/// | other 5xx | `INTERNAL` | no |
#[must_use]
pub fn classify_status(status: StatusCode) -> (&'static str, bool) {
    match status {
        StatusCode::UNAUTHORIZED => ("UNAUTHENTICATED", false),
        StatusCode::FORBIDDEN => ("PERMISSION_DENIED", false),
        StatusCode::NOT_FOUND => ("NOT_FOUND", false),
        StatusCode::REQUEST_TIMEOUT => ("UNAVAILABLE", true),
        StatusCode::CONFLICT => ("CONFLICT", false),
        StatusCode::PRECONDITION_FAILED => ("FAILED_PRECONDITION", false),
        // A size limit, like the result-byte cap (#3368): not retriable as is.
        StatusCode::PAYLOAD_TOO_LARGE => ("RESOURCE_EXHAUSTED", false),
        StatusCode::TOO_MANY_REQUESTS => ("RESOURCE_EXHAUSTED", true),
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT => {
            ("UNAVAILABLE", true)
        }
        s if s.is_server_error() => ("INTERNAL", false),
        _ => ("INVALID_ARGUMENT", false),
    }
}

/// Build the envelope response for a framework error.
///
/// `message` is the framework's own text (an autumn `detail`, an axum
/// rejection), or `None` to use the status's reason phrase. A 5xx other than
/// 502 / 503 / 504 always says `internal server error`, so no framework
/// internals reach the client. `original` supplies the headers to keep.
fn envelope_response(
    status: StatusCode,
    message: Option<&str>,
    original: &HeaderMap,
    body_limit: Option<usize>,
) -> Response {
    let (code, retriable) = classify_status(status);
    let message = if code == "INTERNAL" {
        "internal server error".to_owned()
    } else {
        match message.map(str::trim).filter(|m| !m.is_empty()) {
            Some(m) => truncate_chars(m, MAX_MESSAGE_CHARS),
            None => status.canonical_reason().unwrap_or("error").to_lowercase(),
        }
    };
    let details = framework_details(status, original, body_limit);
    let mut response = AletheiaHttpError::Structured {
        code,
        status,
        retriable,
        message,
        details,
    }
    .into_response();
    // Keep the framework's headers (its `Retry-After` replaces the default 1 s
    // hint the envelope sets), but never the ones that describe the old body.
    let headers = response.headers_mut();
    for (name, value) in original {
        if !is_body_header(name) {
            headers.insert(name.clone(), value.clone());
        }
    }
    response
}

/// `true` for headers that describe the replaced body.
fn is_body_header(name: &header::HeaderName) -> bool {
    name == header::CONTENT_TYPE
        || name == header::CONTENT_LENGTH
        || name == header::CONTENT_ENCODING
        || name == header::TRANSFER_ENCODING
        || name == header::CONTENT_RANGE
}

/// Structured `error.details` for the statuses where the framework response
/// carries something a caller can act on.
fn framework_details(
    status: StatusCode,
    headers: &HeaderMap,
    body_limit: Option<usize>,
) -> Option<Value> {
    match status {
        StatusCode::PAYLOAD_TOO_LARGE => Some(match body_limit {
            Some(limit) => json!({ "reason": "request_body_too_large", "limit_bytes": limit }),
            None => json!({ "reason": "request_body_too_large" }),
        }),
        StatusCode::TOO_MANY_REQUESTS => {
            let mut d = json!({ "reason": "rate_limit" });
            if let Some(secs) = header_u64(headers, header::RETRY_AFTER) {
                d["retry_after_secs"] = json!(secs);
            }
            Some(d)
        }
        StatusCode::METHOD_NOT_ALLOWED => headers
            .get(header::ALLOW)
            .and_then(|v| v.to_str().ok())
            .map(|allow| {
                let methods: Vec<&str> = allow
                    .split(',')
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .collect();
                json!({ "allowed_methods": methods })
            }),
        _ => None,
    }
}

fn header_u64(headers: &HeaderMap, name: header::HeaderName) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((idx, _)) => format!("{}…", &s[..idx]),
        None => s.to_owned(),
    }
}

/// `true` when an error response's body is not already JSON, so it is a
/// framework error that needs the envelope. Our own envelopes and MCP JSON-RPC
/// bodies are `application/json` and pass through.
fn needs_envelope(response: &Response) -> bool {
    if !(response.status().is_client_error() || response.status().is_server_error()) {
        return false;
    }
    let media_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        });
    !matches!(media_type.as_deref(), Some("application/json"))
}

/// The message inside a framework error body: an RFC 9457 `detail` (or
/// `title`) for problem+json, the text itself for anything else.
fn message_from_body(headers: &HeaderMap, body: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    let is_problem = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.to_ascii_lowercase()
                .starts_with("application/problem+json")
        });
    if is_problem {
        let value: Value = serde_json::from_str(text).ok()?;
        let detail = value.get("detail").and_then(Value::as_str);
        let title = value.get("title").and_then(Value::as_str);
        return detail.or(title).map(str::to_owned);
    }
    Some(text.to_owned())
}

/// Rewrite one framework error response into the envelope. Responses that do
/// not need it are returned unchanged. `path` is the request path, used for an
/// empty-bodied 404 (plain axum's unmatched route), so it reads like autumn's.
pub(crate) async fn rewrite(response: Response, body_limit: Option<usize>, path: &str) -> Response {
    if !needs_envelope(&response) {
        return response;
    }
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_ERROR_BODY_BYTES)
        .await
        .unwrap_or_default();
    let message = message_from_body(&parts.headers, &bytes).or_else(|| {
        // autumn's own wording for an unmatched route, so both servers (and the
        // legacy server's plain-axum test router) say the same thing.
        (parts.status == StatusCode::NOT_FOUND).then(|| format!("No route matches {path}"))
    });
    // A fresh response: autumn's `AutumnErrorInfo` extension does not ride
    // along, so its outer `ProblemDetailsFilter` leaves the envelope alone.
    envelope_response(parts.status, message.as_deref(), &parts.headers, body_limit)
}

/// Tower layer that renders framework-answered errors in the #3234 envelope.
/// See the module docs for where it sits and what it rewrites.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameworkErrorLayer {
    body_limit: Option<usize>,
}

impl FrameworkErrorLayer {
    /// A layer that reports `body_limit` (the configured request-body cap, in
    /// bytes) in a 413's `details.limit_bytes`.
    #[must_use]
    pub const fn new(body_limit: usize) -> Self {
        Self {
            body_limit: Some(body_limit),
        }
    }
}

impl<S> tower::Layer<S> for FrameworkErrorLayer {
    type Service = FrameworkErrorService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        FrameworkErrorService {
            inner,
            body_limit: self.body_limit,
        }
    }
}

/// The service [`FrameworkErrorLayer`] produces.
#[derive(Debug, Clone)]
pub struct FrameworkErrorService<S> {
    inner: S,
    body_limit: Option<usize>,
}

impl<S> tower::Service<Request> for FrameworkErrorService<S>
where
    S: tower::Service<Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        // Take the service that was polled ready and leave a fresh clone.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let body_limit = self.body_limit;
        // A `Uri` clone is a reference-count bump, not a copy.
        let uri = req.uri().clone();
        Box::pin(async move {
            let response = inner.call(req).await?;
            Ok(rewrite(response, body_limit, uri.path()).await)
        })
    }
}

/// autumn `ExceptionFilter` that renders errors raised outside the user-layer
/// slot (for example the request-deadline 503) in the #3234 envelope.
///
/// autumn applies it to every response that carries an `AutumnErrorInfo`;
/// responses that [`FrameworkErrorLayer`] already rewrote no longer carry one.
#[derive(Debug, Clone, Copy, Default)]
pub struct EnvelopeExceptionFilter {
    body_limit: Option<usize>,
}

impl EnvelopeExceptionFilter {
    /// A filter that reports `body_limit` in a 413's `details.limit_bytes`.
    #[must_use]
    pub const fn new(body_limit: usize) -> Self {
        Self {
            body_limit: Some(body_limit),
        }
    }
}

impl ExceptionFilter for EnvelopeExceptionFilter {
    fn filter(&self, error: &AutumnErrorInfo, response: Response) -> Response {
        if !needs_envelope(&response) {
            return response;
        }
        envelope_response(
            error.status,
            Some(&error.message),
            response.headers(),
            self.body_limit,
        )
    }
}

/// A hand-built framework response, for the tests.
#[cfg(test)]
fn plain(status: StatusCode, content_type: Option<&str>, body: &str) -> Response {
    let mut r = Response::new(axum::body::Body::from(body.to_owned()));
    *r.status_mut() = status;
    if let Some(ct) = content_type {
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            ct.parse().expect("valid content type"),
        );
    }
    r
}

#[cfg(test)]
mod tests {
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
}
