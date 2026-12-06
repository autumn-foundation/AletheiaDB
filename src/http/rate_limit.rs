//! Native per-principal rate limiting for both HTTP servers (Issue #3915).
//!
//! Both the legacy `aletheiadb::http` server and the `aletheia-server` daemon
//! mount [`NativeRateLimitLayer`]: autumn-web 0.11's own token-bucket limiter
//! (`autumn_web::security::RateLimitLayer`, a bounded in-memory LRU of 10,000
//! keys, with `Retry-After` and `X-RateLimit-*` headers) behind
//! [`RateLimitPrincipalLayer`]. Its 429 is rendered in the #3234 envelope by
//! [`FrameworkErrorLayer`](crate::http::FrameworkErrorLayer)
//! (`RESOURCE_EXHAUSTED`, `retriable: true`, `details.retry_after_secs`).
//!
//! # Keying
//!
//! The limiter keys on [`KeyStrategy::AuthenticatedPrincipal`]: a request
//! carrying a **valid** API key gets the bucket of that key's principal; every
//! other request (no key, a malformed key, or an unknown or revoked one) gets
//! the bucket of its TCP peer address. So one caller's quota follows its key
//! across addresses, and a caller cannot get a fresh bucket by sending made-up
//! tokens. The limiter runs before any handler, so [`RateLimitPrincipalLayer`]
//! first checks the presented key against the shared [`AuthStore`] (the same
//! constant-time check the handlers use) and records the principal as autumn's
//! `RateLimitPrincipal`. The handlers still authenticate and authorize every
//! request themselves.
//!
//! # Why a mounted layer, not `[security.rate_limit]`
//!
//! autumn's config-driven limiter also guards the `/mcp` envelope, but that
//! envelope has its own fixed middleware stack with no user layers and no
//! exception filters: its limiter keys MCP clients by IP and answers with
//! `application/problem+json`. A mounted layer sits in the app's user-layer
//! slot instead, inside [`FrameworkErrorLayer`](crate::http::FrameworkErrorLayer).
//! It covers every HTTP route and every MCP `tools/call` (the call is replayed
//! through the app stack with the caller's `Authorization` header, so it is
//! charged once, to the principal). The `/mcp` gate covers the rest with
//! [`NativeRateLimitLayer::check`] (Issue #3919): non-tool methods and refused
//! requests, from a clone of this layer, so the buckets are shared.
//!
//! # Opt-in
//!
//! Rate limiting is off unless the operator turns it on, on both servers:
//! [`RATE_LIMIT_RPS_ENV`] (and optionally [`RATE_LIMIT_BURST_ENV`]) for the
//! binaries, or the servers' own config types in code.

use std::convert::Infallible;
use std::sync::Arc;
use std::task::{Context, Poll};

use autumn_web::security::{KeyStrategy, RateLimitConfig, RateLimitLayer, RateLimitPrincipal};
use axum::body::Body;
use axum::extract::Request;
use axum::http::request::Parts;
use axum::response::Response;
use tower::{Layer, ServiceExt};

use crate::auth::AuthStore;
use crate::http::auth::extract_credential_headers;

/// Env var that turns rate limiting on: sustained requests per second per key.
pub const RATE_LIMIT_RPS_ENV: &str = "ALETHEIADB_RATE_LIMIT_RPS";

/// Env var for the burst (bucket size) per key. Defaults to twice the rate.
pub const RATE_LIMIT_BURST_ENV: &str = "ALETHEIADB_RATE_LIMIT_BURST";

/// Read the rate-limit settings from [`RATE_LIMIT_RPS_ENV`] and
/// [`RATE_LIMIT_BURST_ENV`].
///
/// Returns `Ok(None)` when [`RATE_LIMIT_RPS_ENV`] is unset or empty (rate
/// limiting off), or `Ok(Some((requests_per_second, burst)))`.
///
/// # Errors
///
/// Returns a message naming the variable when a value is not a positive
/// integer. The binaries refuse to start then, rather than run unlimited.
pub fn rate_limit_from_env() -> Result<Option<(u32, u32)>, String> {
    parse_rate_limit(
        std::env::var(RATE_LIMIT_RPS_ENV).ok().as_deref(),
        std::env::var(RATE_LIMIT_BURST_ENV).ok().as_deref(),
    )
}

/// The parsing behind [`rate_limit_from_env`], over the two raw values.
fn parse_rate_limit(rps: Option<&str>, burst: Option<&str>) -> Result<Option<(u32, u32)>, String> {
    let Some(rps) = rps.map(str::trim).filter(|v| !v.is_empty()) else {
        if burst.map(str::trim).is_some_and(|v| !v.is_empty()) {
            return Err(format!(
                "{RATE_LIMIT_BURST_ENV} is set but {RATE_LIMIT_RPS_ENV} is not; \
                 set {RATE_LIMIT_RPS_ENV} to turn rate limiting on"
            ));
        }
        return Ok(None);
    };
    let rps = positive(RATE_LIMIT_RPS_ENV, rps)?;
    let burst = match burst.map(str::trim).filter(|v| !v.is_empty()) {
        Some(b) => positive(RATE_LIMIT_BURST_ENV, b)?,
        None => rps.saturating_mul(2),
    };
    Ok(Some((rps, burst)))
}

fn positive(name: &str, raw: &str) -> Result<u32, String> {
    match raw.parse::<u32>() {
        Ok(0) => Err(format!("{name} must be greater than 0, got '{raw}'")),
        Ok(n) => Ok(n),
        Err(e) => Err(format!(
            "{name} must be a positive integer, got '{raw}': {e}"
        )),
    }
}

/// The autumn limiter configuration both servers use: per authenticated
/// principal, falling back to the peer address.
fn limiter_config(requests_per_second: u32, burst: u32) -> RateLimitConfig {
    RateLimitConfig {
        enabled: true,
        requests_per_second: f64::from(requests_per_second),
        burst,
        key_strategy: KeyStrategy::AuthenticatedPrincipal,
        ..RateLimitConfig::default()
    }
}

/// Tower layer for the app's user-layer slot: [`RateLimitPrincipalLayer`]
/// around autumn's native limiter. See the module docs.
///
/// Clones share one set of buckets.
#[derive(Clone)]
pub struct NativeRateLimitLayer {
    principal: RateLimitPrincipalLayer,
    limiter: RateLimitLayer,
}

impl NativeRateLimitLayer {
    /// Limit each key to `requests_per_second` sustained, with bursts of up to
    /// `burst`, checking API keys against `store`.
    #[must_use]
    pub fn new(store: Arc<AuthStore>, requests_per_second: u32, burst: u32) -> Self {
        Self {
            principal: RateLimitPrincipalLayer::new(store),
            limiter: RateLimitLayer::from_config(&limiter_config(requests_per_second, burst)),
        }
    }

    /// Take one token from the bucket of a request, without running a handler.
    ///
    /// For code that runs before the app stack, such as the `/mcp` gate
    /// (Issue #3919). Clones of the layer share buckets, so the token comes
    /// from the same bucket the app-wide layer uses.
    ///
    /// `principal` is the id of a caller whose key the caller has already
    /// verified. `None` keys the bucket on the peer address.
    ///
    /// Returns `None` when the request may go on. Returns the `429` in the
    /// #3234 envelope, with `Retry-After`, when the bucket is empty.
    pub async fn check(&self, parts: &Parts, principal: Option<&str>) -> Option<Response> {
        let mut probe = Request::new(Body::empty());
        *probe.method_mut() = parts.method.clone();
        *probe.uri_mut() = parts.uri.clone();
        *probe.headers_mut() = parts.headers.clone();
        *probe.extensions_mut() = parts.extensions.clone();
        match principal {
            Some(id) => {
                probe
                    .extensions_mut()
                    .insert(RateLimitPrincipal(id.to_owned()));
            }
            None => {
                probe.extensions_mut().remove::<RateLimitPrincipal>();
            }
        }
        let admit = tower::service_fn(|_req: Request| async {
            Ok::<_, Infallible>(Response::new(Body::empty()))
        });
        let Ok(response) = self.limiter.layer(admit).oneshot(probe).await;
        if response.status().is_success() {
            return None;
        }
        Some(crate::http::framework_errors::rewrite(response, None, parts.uri.path()).await)
    }
}

impl std::fmt::Debug for NativeRateLimitLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeRateLimitLayer")
            .finish_non_exhaustive()
    }
}

impl<S> tower::Layer<S> for NativeRateLimitLayer
where
    RateLimitLayer: tower::Layer<S>,
{
    type Service = RateLimitPrincipalService<<RateLimitLayer as tower::Layer<S>>::Service>;

    fn layer(&self, inner: S) -> Self::Service {
        self.principal.layer(self.limiter.layer(inner))
    }
}

/// Tower layer that verifies the presented API key and records its principal
/// for autumn's rate limiter. See the module docs.
#[derive(Clone)]
pub struct RateLimitPrincipalLayer {
    store: Arc<AuthStore>,
}

impl RateLimitPrincipalLayer {
    /// A layer that checks keys against `store`.
    #[must_use]
    pub fn new(store: Arc<AuthStore>) -> Self {
        Self { store }
    }
}

impl std::fmt::Debug for RateLimitPrincipalLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimitPrincipalLayer")
            .finish_non_exhaustive()
    }
}

impl<S> tower::Layer<S> for RateLimitPrincipalLayer {
    type Service = RateLimitPrincipalService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        RateLimitPrincipalService {
            inner,
            store: Arc::clone(&self.store),
        }
    }
}

/// The service [`RateLimitPrincipalLayer`] produces.
#[derive(Clone)]
pub struct RateLimitPrincipalService<S> {
    inner: S,
    store: Arc<AuthStore>,
}

impl<S> std::fmt::Debug for RateLimitPrincipalService<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimitPrincipalService")
            .finish_non_exhaustive()
    }
}

impl<S> tower::Service<Request> for RateLimitPrincipalService<S>
where
    S: tower::Service<Request>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request) -> Self::Future {
        if let Some(principal) =
            extract_credential_headers(req.headers()).and_then(|key| self.store.verify(&key))
        {
            req.extensions_mut()
                .insert(RateLimitPrincipal(principal.id));
        }
        self.inner.call(req)
    }
}

#[cfg(test)]
mod tests;
