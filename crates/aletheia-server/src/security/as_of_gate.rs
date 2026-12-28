//! Refuses `as_of_*` arguments on the plain HTTP routes (Issue #4150).
//!
//! A route deserializes its query string and body into typed structs, which
//! drop unknown keys. A caller who sends `as_of_valid_time` to a tool that does
//! not take it would then read the current state as history, with no error.
//!
//! [`guard_tool_routes`] therefore puts one check in front of every tool route,
//! on the raw query string and body. The tool's input schema decides, through
//! [`AletheiaMcpServer::unsupported_as_of`], so a new route needs no entry here.
//!
//! The gate also refuses any other argument that a create or update tool does
//! not take, through [`AletheiaMcpServer::unknown_write_argument`]: the write
//! would commit a fact that differs from the one the caller sent.
//!
//! The check runs only for a caller that may use the tool. Any other request
//! goes on unread to the route, whose [`Authorized`](super::Authorized)
//! extractor answers 401 or 403.

use std::sync::Arc;

use aletheiadb::auth::{AuthMode, AuthStore, Principal};
use aletheiadb::mcp::AletheiaMcpServer;
use autumn_web::Route;
use axum::RequestExt;
use axum::body::{Body, Bytes};
use axum::extract::{Query, Request};
use axum::http::Uri;
use axum::http::header::CONTENT_TYPE;
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

use super::{SecurityConfig, extract_credential_headers, rbac};

/// Put the `as_of_*` check in front of each tool route in `routes`.
#[must_use]
pub fn guard_tool_routes(routes: Vec<Route>, cfg: &SecurityConfig) -> Vec<Route> {
    routes
        .into_iter()
        .map(|mut route| {
            if route.api_doc.mcp_tool {
                let gate = Arc::new(AsOfGate {
                    tool: route.api_doc.operation_id,
                    reads_body: route.api_doc.request_body.is_some(),
                    store: Arc::clone(&cfg.store),
                    mode: cfg.mode,
                });
                route.handler = route.handler.layer(from_fn(move |request, next| {
                    let gate = Arc::clone(&gate);
                    async move { gate.handle(request, next).await }
                }));
            }
            route
        })
        .collect()
}

/// The check for one route.
struct AsOfGate {
    tool: &'static str,
    /// Whether the route takes a JSON body.
    reads_body: bool,
    store: Arc<AuthStore>,
    mode: AuthMode,
}

impl AsOfGate {
    async fn handle(&self, mut request: Request, next: Next) -> Response {
        let Some(principal) = self.authenticate(&request) else {
            return next.run(request).await;
        };
        let permitted = rbac::authorize_tool(principal.role, self.tool).is_ok();
        // `Authorized` reuses the principal, so the key is verified once.
        request.extensions_mut().insert(principal);
        if !permitted {
            return next.run(request).await;
        }

        if let Some(refusal) = query_arguments(request.uri()).and_then(|args| self.refuse(&args)) {
            return refusal;
        }
        if self.reads_body {
            let (parts, body) = request.with_limited_body().into_parts();
            // The `Bytes` extractor gives the same 413 as the route's own.
            let bytes = match Request::new(body).extract::<Bytes, _>().await {
                Ok(bytes) => bytes,
                Err(rejection) => return rejection.into_response(),
            };
            if let Some(args) = body_arguments(self.tool, &bytes)
                && let Some(refusal) = self.refuse(&args).or_else(|| self.refuse_unknown(&args))
            {
                return refusal;
            }
            request = Request::from_parts(parts, Body::from(bytes));
        }
        next.run(request).await
    }

    /// The caller, or `None` when the route must answer 401.
    fn authenticate(&self, request: &Request) -> Option<Principal> {
        if let Some(principal) = request.extensions().get::<Principal>() {
            return Some(principal.clone());
        }
        match self.mode {
            AuthMode::Anonymous => Some(Principal::anonymous()),
            AuthMode::Required => self
                .store
                .verify(&extract_credential_headers(request.headers())?),
        }
    }

    /// The refusal, with status 200 like every other in-band tool error.
    fn refuse(&self, args: &Value) -> Option<Response> {
        AletheiaMcpServer::unsupported_as_of(self.tool, args).map(in_band)
    }

    /// The refusal of a write with an argument that the tool does not take.
    fn refuse_unknown(&self, args: &Value) -> Option<Response> {
        AletheiaMcpServer::unknown_write_argument(self.tool, args).map(in_band)
    }
}

/// The query string as an arguments object.
fn query_arguments(uri: &Uri) -> Option<Value> {
    uri.query()?;
    let Query(pairs) = Query::<Vec<(String, String)>>::try_from_uri(uri).ok()?;
    let args: Map<_, _> = pairs
        .into_iter()
        .map(|(key, value)| (key, Value::String(value)))
        .collect();
    Some(Value::Object(args))
}

/// The JSON body, if it can hold a key that `tool` refuses.
///
/// Most bodies of the other tools have no `as_of_*` key, and an embedding is
/// long, so they are not parsed twice. A key can also be written with `\u`
/// escapes.
fn body_arguments(tool: &str, bytes: &[u8]) -> Option<Value> {
    let has = |needle: &[u8]| bytes.windows(needle.len()).any(|window| window == needle);
    if AletheiaMcpServer::takes_only_known_arguments(tool) || has(b"as_of_") || has(b"\\u") {
        serde_json::from_slice(bytes).ok()
    } else {
        None
    }
}

/// An in-band tool error as an HTTP response.
fn in_band(error: String) -> Response {
    ([(CONTENT_TYPE, "application/json")], error).into_response()
}

#[cfg(test)]
mod tests;
