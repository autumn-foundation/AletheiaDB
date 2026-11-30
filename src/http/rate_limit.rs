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
mod tests {
    use super::*;
    use crate::auth::Role;
    use std::convert::Infallible;
    use tower::{Layer, Service, ServiceExt};

    #[test]
    fn unset_rate_means_off() {
        assert_eq!(parse_rate_limit(None, None), Ok(None));
        assert_eq!(parse_rate_limit(Some("  "), None), Ok(None));
    }

    #[test]
    fn rate_with_and_without_burst() {
        assert_eq!(parse_rate_limit(Some("10"), None), Ok(Some((10, 20))));
        assert_eq!(parse_rate_limit(Some(" 5 "), Some("7")), Ok(Some((5, 7))));
        assert_eq!(
            parse_rate_limit(Some("4000000000"), None),
            Ok(Some((4_000_000_000, u32::MAX))),
            "the default burst saturates"
        );
    }

    #[test]
    fn bad_values_are_refused_not_ignored() {
        for (rps, burst) in [
            (Some("0"), None),
            (Some("-3"), None),
            (Some("ten"), None),
            (Some("10"), Some("0")),
            (Some("10"), Some("x")),
            (None, Some("5")),
        ] {
            let err = parse_rate_limit(rps, burst).expect_err("refused");
            assert!(err.contains("ALETHEIADB_RATE_LIMIT"), "{err}");
        }
    }

    #[test]
    fn limiter_keys_on_the_authenticated_principal() {
        let rl = limiter_config(7, 3);
        assert!(rl.enabled);
        assert!((rl.requests_per_second - 7.0).abs() < f64::EPSILON);
        assert_eq!(rl.burst, 3);
        assert_eq!(rl.key_strategy, KeyStrategy::AuthenticatedPrincipal);
    }

    /// Run one request through the layer and return the principal it recorded.
    async fn recorded_principal(store: Arc<AuthStore>, headers: &[(&str, &str)]) -> Option<String> {
        let inner = tower::service_fn(|req: Request| async move {
            Ok::<_, Infallible>(
                req.extensions()
                    .get::<RateLimitPrincipal>()
                    .map(|p| p.0.clone()),
            )
        });
        let mut svc = RateLimitPrincipalLayer::new(store).layer(inner);
        let mut builder = axum::http::Request::builder().uri("/x");
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let req = builder.body(axum::body::Body::empty()).expect("request");
        svc.ready()
            .await
            .expect("ready")
            .call(req)
            .await
            .expect("call")
    }

    #[tokio::test]
    async fn a_valid_key_records_its_principal() {
        let store = Arc::new(AuthStore::new());
        let (principal, key) = store.create_key("alice", Role::Reader).expect("key");
        let bearer = format!("Bearer {}", key.as_str());
        assert_eq!(
            recorded_principal(Arc::clone(&store), &[("authorization", &bearer)]).await,
            Some(principal.id.clone())
        );
        assert_eq!(
            recorded_principal(store, &[("x-api-key", key.as_str())]).await,
            Some(principal.id),
            "x-api-key counts, as it does for the handlers"
        );
    }

    #[tokio::test]
    async fn unknown_missing_or_revoked_keys_record_nothing() {
        let store = Arc::new(AuthStore::new());
        let (principal, key) = store.create_key("bob", Role::Writer).expect("key");
        assert_eq!(recorded_principal(Arc::clone(&store), &[]).await, None);
        assert_eq!(
            recorded_principal(
                Arc::clone(&store),
                &[("authorization", "Bearer made-up-token-0123456789")]
            )
            .await,
            None,
            "a made-up token falls back to the IP bucket"
        );
        store.revoke(&principal.id).expect("revoke");
        assert_eq!(
            recorded_principal(
                store,
                &[("authorization", &format!("Bearer {}", key.as_str()))]
            )
            .await,
            None,
            "a revoked key falls back to the IP bucket"
        );
    }

    fn parts(peer: &str) -> Parts {
        let mut req = axum::http::Request::builder()
            .uri("/mcp")
            .body(())
            .expect("request");
        let addr: std::net::SocketAddr = peer.parse().expect("peer");
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
        req.into_parts().0
    }

    #[tokio::test]
    async fn check_takes_tokens_until_the_bucket_is_empty() {
        let layer = NativeRateLimitLayer::new(Arc::new(AuthStore::new()), 1, 2);
        let p = parts("10.9.0.1:1");
        assert!(layer.check(&p, None).await.is_none());
        assert!(layer.check(&p, None).await.is_none());
        let throttled = layer.check(&p, None).await.expect("429");
        assert_eq!(
            throttled.status(),
            axum::http::StatusCode::TOO_MANY_REQUESTS
        );
        assert!(throttled.headers().contains_key("retry-after"));
        let body = axum::body::to_bytes(throttled.into_body(), usize::MAX)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(v["error"]["code"], "RESOURCE_EXHAUSTED", "{v}");
        assert_eq!(v["error"]["retriable"], true, "{v}");
    }

    #[tokio::test]
    async fn check_keys_on_the_principal_or_the_address() {
        let layer = NativeRateLimitLayer::new(Arc::new(AuthStore::new()), 1, 1);
        let p = parts("10.9.0.2:1");
        assert!(layer.check(&p, Some("alice")).await.is_none());
        assert!(
            layer.check(&p, Some("alice")).await.is_some(),
            "alice is spent"
        );
        assert!(
            layer.check(&p, Some("bob")).await.is_none(),
            "bob has his own"
        );
        assert!(
            layer.check(&p, None).await.is_none(),
            "the address has its own"
        );
        let moved = parts("10.9.0.3:1");
        assert!(
            layer.check(&moved, Some("alice")).await.is_some(),
            "alice's bucket follows her"
        );
    }

    #[tokio::test]
    async fn check_shares_buckets_with_clones() {
        let layer = NativeRateLimitLayer::new(Arc::new(AuthStore::new()), 1, 1);
        let clone = layer.clone();
        let p = parts("10.9.0.4:1");
        assert!(layer.check(&p, Some("carol")).await.is_none());
        assert!(clone.check(&p, Some("carol")).await.is_some());
    }

    #[tokio::test]
    async fn check_ignores_a_forged_principal_when_none_is_given() {
        let layer = NativeRateLimitLayer::new(Arc::new(AuthStore::new()), 1, 1);
        let mut p = parts("10.9.0.5:1");
        p.extensions.insert(RateLimitPrincipal("alice".to_owned()));
        // Keyed on the address, not on the forged principal.
        assert!(layer.check(&p, None).await.is_none());
        let clean = parts("10.9.0.6:1");
        assert!(
            layer.check(&clean, Some("alice")).await.is_none(),
            "alice's own bucket is untouched"
        );
    }

    #[tokio::test]
    async fn check_ignores_credential_headers_without_a_principal() {
        let layer = NativeRateLimitLayer::new(Arc::new(AuthStore::new()), 1, 1);
        let mut req = axum::http::Request::builder()
            .uri("/mcp")
            .header("authorization", "Bearer anything")
            .body(())
            .expect("request");
        let addr: std::net::SocketAddr = "10.9.0.7:1".parse().expect("peer");
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
        let p = req.into_parts().0;
        assert!(layer.check(&p, None).await.is_none());
        assert!(layer.check(&p, None).await.is_some(), "the address bucket");
    }
}
