// OWNED BY LANE B (security). Scaffold only — do not implement here.
//
//! Security seam for the production autumn-web 0.5 server (Issue #3524).
//!
//! This module tree is the **security boundary** Lane A stands up as a set of
//! compiling, minimally-behaving scaffolds and Lane B fills in. Lane A's
//! [`crate::app`] calls exactly three seam functions from here —
//! [`apply_security`], [`init_state`], and [`validate_startup`] — so Lane B can
//! flesh out authentication, RBAC-class enforcement, rate limiting, resource
//! limits, and cursor signing behind those signatures without touching the app
//! assembly again.
//!
//! Current PR1 behavior (deliberately minimal):
//! - [`apply_security`] gates `/mcp` with the native `RequireApiToken` layer in
//!   [`AuthMode::Required`] (auth-on-by-default parity), pass-through otherwise.
//! - [`init_state`] installs the shared [`ServerAuthState`] extension.
//! - [`validate_startup`] refuses required-mode startup with zero credentials.
//! - [`auth::Authorized`] **authenticates and enforces the RBAC class** via
//!   [`authorize`] (Lane B): a role that does not permit the handler's
//!   declared `C::CLASS` gets a byte-identical 403.
//! - [`resource_limits`], [`rate_limit`], [`cursor`], [`concurrency`] carry the
//!   Lane B security **primitives** — per-query timeout/row/byte caps + bounded
//!   in-flight guard (#3542 / #3550), the default-off `tower-governor`
//!   rate-limit layer (#3561 §8), signed opaque cursor tokens (#3360), and the
//!   default-off inbound HTTP + MCP-over-HTTP concurrency budgets with
//!   backpressure (#3561 §8 AC1/AC5). They are the building blocks
//!   [`apply_security`] mounts.

pub mod auth;
pub mod concurrency;
pub mod cursor;
pub mod mcp_gate;
pub mod rate_limit;
pub mod rbac;
pub mod resource_limits;

use aletheiadb::auth::{AuthMode, AuthStore};
use autumn_web::config::AutumnConfig;
use autumn_web::prelude::AppState as AutumnAppState;
use autumn_web::test::TestApp;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceBuilder;

pub use auth::{
    AccessClassMarker, AdminClass, ApiKeyStore, AuthStoreTokenAdapter, Authorized, MetricsClass,
    RateLimitSettings, ReadClass, ServerAuthState, WriteClass, authorize, authorize_class,
    extract_credential, extract_credential_headers,
};
pub use cursor::{CursorSecret, LiveCursorRegistry};
pub use mcp_gate::{
    McpSecurityLayer, mcp_payload_too_large_response, mcp_permission_denied_response,
    mcp_unauthenticated_response, mcp_unroutable_tool_call_response,
};
pub use resource_limits::{InFlightLimiter, ResourceLimits};

/// Security configuration for the server surface.
///
/// **Lane-B-owned.** PR1 carries only the auth essentials (the shared
/// credential store and the auth mode) — enough for the three seam functions to
/// compile and for the node-read proof slice + parity to run. Lane B extends
/// this with rate-limit, in-flight/resource, and cursor-signing configuration.
#[derive(Clone)]
pub struct SecurityConfig {
    /// The shared, constant-time-verified API-key store.
    pub store: Arc<AuthStore>,
    /// Whether authentication is required or explicitly anonymous.
    pub mode: AuthMode,
    /// Rate-limit settings (Issue #3915). `None` = **off** (the default).
    /// `Some` turns on autumn's native limiter, per authenticated principal and
    /// per client IP otherwise; see [`rate_limit`].
    pub rate_limit: Option<RateLimitSettings>,
    /// Per-query wall-clock timeout (Lane B2, #3542). Generous default (30 s)
    /// so no existing behavior changes; `Duration::ZERO` = unlimited.
    pub query_timeout: Duration,
    /// Cap on rows/entities returned by a single query (Lane B2, #3542). `0` =
    /// unlimited. Generous default (10_000) mirroring the HTTP `/query`
    /// surface's `DEFAULT_MAX_RESULT_ROWS`.
    pub max_result_rows: usize,
    /// Cap on serialized response bytes of a single query (Lane B2, #3542).
    /// `0` = unlimited. Generous default (8 MiB) mirroring
    /// `DEFAULT_MAX_RESPONSE_BYTES`.
    pub max_response_bytes: usize,
    /// Max concurrent in-flight timed queries (Lane B2 DoS guard, #3550). `0` =
    /// unbounded. The cap the [`resource_limits`] in-flight limiter enforces.
    pub max_in_flight_queries: usize,
    /// Cursor time-to-live (Lane B4, #3360 default 300 s). Wired at B4.
    pub cursor_ttl: Duration,
    /// Max concurrently-live cursors per connection (Lane B4, #3360 default
    /// 128). Wired at B4.
    pub max_live_cursors_per_conn: usize,
    /// App-wide HTTP concurrency budget (Issue #3561 §8 AC1). `None` = **off**
    /// (default, parity with today); `Some(n)` mounts a global
    /// [`tower::limit::GlobalConcurrencyLimitLayer`] admitting at most `n`
    /// concurrently-processed requests and back-pressuring the rest. `Some(0)`
    /// is treated as off (see [`concurrency::app_concurrency_layer`]).
    pub max_concurrent_requests: Option<usize>,
    /// Concurrency budget for MCP-over-HTTP sessions on `/mcp` (Issue #3561 §8
    /// AC5). `None` = **off** (default, parity); `Some(n)` composes a global
    /// concurrency limit over the `/mcp` security gate so at most `n` MCP
    /// sessions are processed concurrently, back-pressuring the rest.
    pub max_mcp_sessions: Option<usize>,
    /// Max accepted request body size, in bytes (Issue #3561 §8 AC3 / #3108).
    /// Applied app-wide via [`axum::extract::DefaultBodyLimit`]; an over-limit
    /// body is rejected `413` before it is buffered. Default 2 MiB, matching the
    /// legacy HTTP surface's `DEFAULT_MAX_REQUEST_BODY_BYTES` (and axum's own
    /// implicit default), so making it explicit changes no client behavior.
    pub max_request_body_bytes: usize,
    /// How `/mcp` `tools/list` shows the catalog (Issue #3916). `Full` is the
    /// default. The daemon picks `Progressive` unless the operator opts out.
    pub mcp_catalog: autumn_web::mcp::McpCatalog,
}

/// Default app-wide request-body cap (2 MiB), matching the legacy HTTP surface's
/// `DEFAULT_MAX_REQUEST_BODY_BYTES` (Issue #3108) and axum's implicit default.
pub const DEFAULT_MAX_REQUEST_BODY_BYTES: usize = 2 * 1024 * 1024;

impl SecurityConfig {
    /// Build a config from a shared store and mode, with the not-yet-wired
    /// security primitives at their conservative defaults (rate limiting off,
    /// 30 s query timeout, 10_000-row / 8-MiB caps, in-flight cap 64, cursor
    /// TTL 300 s, cursor cap 128).
    #[must_use]
    pub fn new(store: Arc<AuthStore>, mode: AuthMode) -> Self {
        Self {
            store,
            mode,
            rate_limit: None,
            query_timeout: Duration::from_millis(30_000),
            max_result_rows: 10_000,
            max_response_bytes: 8 * 1024 * 1024,
            max_in_flight_queries: 64,
            cursor_ttl: Duration::from_secs(300),
            max_live_cursors_per_conn: 128,
            max_concurrent_requests: None,
            max_mcp_sessions: None,
            max_request_body_bytes: DEFAULT_MAX_REQUEST_BODY_BYTES,
            mcp_catalog: autumn_web::mcp::McpCatalog::Full,
        }
    }

    /// Choose how `/mcp` `tools/list` shows the catalog.
    #[must_use]
    pub fn with_mcp_catalog(mut self, catalog: autumn_web::mcp::McpCatalog) -> Self {
        self.mcp_catalog = catalog;
        self
    }

    /// Enable the default-off per-IP rate-limit layer (builder-style, for
    /// wiring/tests). `None` restores the default (off).
    #[must_use]
    pub fn with_rate_limit(mut self, settings: Option<RateLimitSettings>) -> Self {
        self.rate_limit = settings;
        self
    }

    /// Override the per-query wall-clock timeout (`Duration::ZERO` = unlimited).
    #[must_use]
    pub fn with_query_timeout(mut self, timeout: Duration) -> Self {
        self.query_timeout = timeout;
        self
    }

    /// Override the per-query row cap (`0` = unlimited).
    #[must_use]
    pub fn with_max_result_rows(mut self, rows: usize) -> Self {
        self.max_result_rows = rows;
        self
    }

    /// Override the per-query serialized-byte cap (`0` = unlimited).
    #[must_use]
    pub fn with_max_response_bytes(mut self, bytes: usize) -> Self {
        self.max_response_bytes = bytes;
        self
    }

    /// Override the concurrent in-flight-query cap (`0` = unbounded).
    #[must_use]
    pub fn with_max_in_flight_queries(mut self, cap: usize) -> Self {
        self.max_in_flight_queries = cap;
        self
    }

    /// Set the app-wide HTTP concurrency budget (AC1). `None`/`Some(0)` = off.
    #[must_use]
    pub fn with_max_concurrent_requests(mut self, cap: Option<usize>) -> Self {
        self.max_concurrent_requests = cap;
        self
    }

    /// Set the MCP-over-HTTP session concurrency budget (AC5). `None`/`Some(0)`
    /// = off.
    #[must_use]
    pub fn with_max_mcp_sessions(mut self, cap: Option<usize>) -> Self {
        self.max_mcp_sessions = cap;
        self
    }

    /// Override the app-wide request-body cap in bytes (AC3, `DefaultBodyLimit`).
    #[must_use]
    pub fn with_max_request_body_bytes(mut self, bytes: usize) -> Self {
        self.max_request_body_bytes = bytes;
        self
    }
}

/// Shared server-side security **primitives** installed into app state by
/// [`init_state`] and pulled back by the resource-limited read handlers and
/// (future) cursor-paged handlers.
///
/// Distinct from [`ServerAuthState`] (which carries the credential store +
/// mode): this carries the per-query resource caps ([`ResourceLimits`]), the
/// process-wide bounded in-flight guard ([`InFlightLimiter`], #3550), the
/// per-process cursor-signing secret ([`CursorSecret`], #3360) and the
/// per-connection cursor cap registry ([`LiveCursorRegistry`]). Cloneable
/// (every field is `Arc`-backed or `Copy`) so it lives in the extension bag.
#[derive(Clone)]
pub struct ServerSecurityState {
    limits: ResourceLimits,
    in_flight: InFlightLimiter,
    cursor_secret: Arc<CursorSecret>,
    cursor_registry: LiveCursorRegistry,
}

impl ServerSecurityState {
    /// Build the primitives from a [`SecurityConfig`]: a fresh in-flight guard
    /// and cursor registry at the configured caps, and a fresh random
    /// per-process cursor secret.
    #[must_use]
    pub fn from_config(cfg: &SecurityConfig) -> Self {
        Self {
            limits: ResourceLimits::from_config(cfg),
            in_flight: InFlightLimiter::from_config(cfg),
            cursor_secret: Arc::new(CursorSecret::random()),
            cursor_registry: LiveCursorRegistry::new(cfg.max_live_cursors_per_conn),
        }
    }

    /// The effective per-query resource caps.
    #[must_use]
    pub fn limits(&self) -> ResourceLimits {
        self.limits
    }

    /// The bounded in-flight-query admission guard.
    #[must_use]
    pub fn in_flight(&self) -> &InFlightLimiter {
        &self.in_flight
    }

    /// The per-process cursor-signing secret.
    #[must_use]
    pub fn cursor_secret(&self) -> &Arc<CursorSecret> {
        &self.cursor_secret
    }

    /// The per-connection live-cursor cap registry.
    #[must_use]
    pub fn cursor_registry(&self) -> &LiveCursorRegistry {
        &self.cursor_registry
    }
}

impl axum::extract::FromRequestParts<AutumnAppState> for ServerSecurityState {
    type Rejection = aletheiadb::http::AletheiaHttpError;

    async fn from_request_parts(
        _parts: &mut axum::http::request::Parts,
        state: &AutumnAppState,
    ) -> Result<Self, Self::Rejection> {
        state
            .extension::<ServerSecurityState>()
            .map(|arc| (*arc).clone())
            .ok_or(aletheiadb::http::AletheiaHttpError::StateMissing)
    }
}

/// The subset of the app-builder surface [`apply_security`] needs, implemented
/// by both the [`TestApp`] proving ground and autumn's production
/// [`AppBuilder`](autumn_web::app::AppBuilder).
///
/// autumn exposes the same method *names* on both types but they share no
/// trait, so the security stack could otherwise only be applied to one of them.
/// Routing it through this trait means the daemon (Issue #2905) and the parity
/// suite mount **the identical layer stack** — a security gate that only the
/// test harness applies would be worse than no abstraction at all.
pub trait SecurableApp: Sized {
    /// Gate the whole `/mcp` endpoint with `layer` (autumn's `secure_mcp`).
    #[must_use]
    fn secure_mcp_endpoint<L>(self, layer: L) -> Self
    where
        L: tower::Layer<axum::routing::Route> + Clone + Send + Sync + 'static,
        L::Service: tower::Service<
                axum::http::Request<axum::body::Body>,
                Response = axum::http::Response<axum::body::Body>,
                Error = std::convert::Infallible,
            > + Clone
            + Send
            + Sync
            + 'static,
        <L::Service as tower::Service<axum::http::Request<axum::body::Body>>>::Future:
            Send + 'static;

    /// Mount an app-wide tower layer.
    #[must_use]
    fn app_layer<L: autumn_web::app::IntoAppLayer>(self, layer: L) -> Self;

    /// Apply the framework settings `cfg` owns: the app-wide request-body cap.
    ///
    /// autumn mounts its own global `DefaultBodyLimit` from
    /// `security.upload.max_request_size_bytes`, which overrides any outer
    /// layer, so the cap is set through *config*, not `.layer()`. The two
    /// implementations differ only in how they reach that config.
    #[must_use]
    fn with_framework_config(self, cfg: &SecurityConfig) -> Self;

    /// Set the MCP catalog mode (Issue #3916).
    #[must_use]
    fn with_mcp_catalog(self, catalog: autumn_web::mcp::McpCatalog) -> Self;

    /// Register an autumn exception filter.
    ///
    /// The production builder has [`AppBuilder::exception_filter`]; the
    /// proving ground's `TestApp` has no direct method and takes the filter
    /// through a plugin, which it folds in the same way.
    ///
    /// [`AppBuilder::exception_filter`]: autumn_web::app::AppBuilder::exception_filter
    #[must_use]
    fn with_exception_filter<F: autumn_web::middleware::ExceptionFilter>(self, filter: F) -> Self;
}

/// An autumn plugin whose only job is to register one exception filter, for
/// `TestApp` (see [`SecurableApp::with_exception_filter`]).
struct ExceptionFilterPlugin<F>(F);

impl<F: autumn_web::middleware::ExceptionFilter> autumn_web::plugin::Plugin
    for ExceptionFilterPlugin<F>
{
    fn build(self, app: autumn_web::app::AppBuilder) -> autumn_web::app::AppBuilder {
        app.exception_filter(self.0)
    }
}

impl SecurableApp for TestApp {
    fn secure_mcp_endpoint<L>(self, layer: L) -> Self
    where
        L: tower::Layer<axum::routing::Route> + Clone + Send + Sync + 'static,
        L::Service: tower::Service<
                axum::http::Request<axum::body::Body>,
                Response = axum::http::Response<axum::body::Body>,
                Error = std::convert::Infallible,
            > + Clone
            + Send
            + Sync
            + 'static,
        <L::Service as tower::Service<axum::http::Request<axum::body::Body>>>::Future:
            Send + 'static,
    {
        self.secure_mcp(layer)
    }

    fn app_layer<L: autumn_web::app::IntoAppLayer>(self, layer: L) -> Self {
        self.layer(layer)
    }

    fn with_framework_config(self, cfg: &SecurityConfig) -> Self {
        // `TestApp::config` replaces the whole config, so every setting goes
        // into this one value.
        let mut autumn_cfg = AutumnConfig::default();
        autumn_cfg.security.upload.max_request_size_bytes = cfg.max_request_body_bytes;
        self.config(autumn_cfg)
    }

    fn with_mcp_catalog(self, catalog: autumn_web::mcp::McpCatalog) -> Self {
        self.mcp_catalog(catalog)
    }

    fn with_exception_filter<F: autumn_web::middleware::ExceptionFilter>(self, filter: F) -> Self {
        self.plugin(ExceptionFilterPlugin(filter))
    }
}

impl SecurableApp for autumn_web::app::AppBuilder {
    fn secure_mcp_endpoint<L>(self, layer: L) -> Self
    where
        L: tower::Layer<axum::routing::Route> + Clone + Send + Sync + 'static,
        L::Service: tower::Service<
                axum::http::Request<axum::body::Body>,
                Response = axum::http::Response<axum::body::Body>,
                Error = std::convert::Infallible,
            > + Clone
            + Send
            + Sync
            + 'static,
        <L::Service as tower::Service<axum::http::Request<axum::body::Body>>>::Future:
            Send + 'static,
    {
        self.secure_mcp(layer)
    }

    fn app_layer<L: autumn_web::app::IntoAppLayer>(self, layer: L) -> Self {
        self.layer(layer)
    }

    fn with_framework_config(self, _cfg: &SecurityConfig) -> Self {
        // The production builder resolves config through a `ConfigLoader`
        // (`crate::daemon::DaemonConfigLoader`), which sets the upload cap
        // alongside host/port and the actuator hardening.
        // Applying a second, conflicting `AutumnConfig` here would silently
        // discard the operator's TOML/env layers, so this is deliberately a
        // no-op.
        self
    }

    fn with_mcp_catalog(self, catalog: autumn_web::mcp::McpCatalog) -> Self {
        self.mcp_catalog(catalog)
    }

    fn with_exception_filter<F: autumn_web::middleware::ExceptionFilter>(self, filter: F) -> Self {
        self.exception_filter(filter)
    }
}

/// Apply the security layer stack to the app builder (B4 wiring).
///
/// **Seam (Lane A calls, Lane B fills).** Two mounts:
///
/// 1. **`/mcp` gate (F2/F4).** The whole `/mcp` endpoint — `initialize`,
///    `tools/list`, `tools/call` — is gated behind the custom
///    [`McpSecurityLayer`] via
///    [`secure_mcp`](autumn_web::app::AppBuilder::secure_mcp) (whose bound
///    accepts any `tower::Layer<Route>`, not just `RequireApiToken`). Unlike the
///    native bearer-only `RequireApiToken`, this layer accepts Bearer **or**
///    `x-api-key`, emits the shared `{code, message, retriable, details?}`
///    envelope on failure (uniform 401), and RBAC-pre-checks each `tools/call`
///    at the envelope (403 with `details`). It is mounted in **both** modes: in
///    [`AuthMode::Anonymous`] it inserts the anonymous principal and passes
///    through (catalog reachable), matching the legacy anonymous surface.
/// 2. **Native rate limiter (default-off, Issue #3915).** Unless
///    [`SecurityConfig::rate_limit`] is `Some`, nothing is mounted. When the
///    operator opts in, autumn's limiter runs app-wide per authenticated
///    principal (per client IP otherwise); see [`rate_limit`]. The `/mcp` gate
///    gets a clone, so it charges non-tool frames and refusals to the same
///    buckets (Issue #3919).
/// 3. **Framework error envelope (Issue #3915).** The shared
///    `FrameworkErrorLayer` and `EnvelopeExceptionFilter` render 404, 405,
///    413, extractor rejections, 429, and 503 in the #3234 envelope.
///
/// The per-query resource caps, in-flight guard, and cursor primitives are
/// **state**, not layers — [`init_state`] installs them for the handlers to
/// enforce per-request.
///
/// Generic over [`SecurableApp`] so the production daemon
/// ([`crate::daemon::run_server`]) and the parity-tested proving ground mount
/// the **identical** stack (Issue #2905).
#[must_use]
pub fn apply_security<A: SecurableApp>(app: A, cfg: &SecurityConfig) -> A {
    // 0. Framework-answered errors (404, 405, 413, 400/415/422 extractor
    //    rejections, 429, 503) in the #3234 envelope (Issue #3915), shared with
    //    the legacy server. Registered first, so it is the outermost user layer
    //    and also sees the 429 of the rate limiter mounted below. The filter
    //    covers errors raised outside the user-layer slot (the request
    //    deadline).
    let app = app
        .with_mcp_catalog(cfg.mcp_catalog)
        .app_layer(aletheiadb::http::FrameworkErrorLayer::new(
            cfg.max_request_body_bytes,
        ))
        .with_exception_filter(aletheiadb::http::EnvelopeExceptionFilter::new(
            cfg.max_request_body_bytes,
        ));

    // 1. Custom /mcp gate (both modes; branches on mode internally), optionally
    //    fronted by the MCP-over-HTTP session concurrency budget (AC5). When a
    //    budget is set, a global concurrency limit is composed OUTSIDE the gate
    //    (permit acquired before any auth work), so at most `max_mcp_sessions`
    //    MCP requests are processed concurrently, back-pressuring the rest.
    //    The gate gets a clone of the app-wide limiter, so both draw from the
    //    same buckets (Issue #3919).
    let limiter = rate_limit::layer(cfg);
    let mcp_auth =
        McpSecurityLayer::new(cfg.store.clone(), cfg.mode).with_rate_limit(limiter.clone());
    let app = match concurrency::mcp_session_layer(cfg) {
        Some(budget) => {
            app.secure_mcp_endpoint(ServiceBuilder::new().layer(budget).layer(mcp_auth))
        }
        None => app.secure_mcp_endpoint(mcp_auth),
    };

    // 2. App-wide request-body cap (AC3 / #3108): reject an over-limit body with
    //    `413` before it is buffered/deserialized. autumn already mounts a global
    //    `DefaultBodyLimit` from `security.upload.max_request_size_bytes` (an
    //    outer `.layer(DefaultBodyLimit)` here would be overridden by that inner
    //    one), so the effective, non-overridden knob is that config value — set
    //    it from `max_request_body_bytes` so the operator-configurable cap
    //    actually takes effect on the assembled surface. (autumn merges `/mcp`
    //    after this middleware, so `/mcp` keeps its own built-in 2 MiB limit —
    //    the gate buffers to that bound independently.) The production builder
    //    routes the same value through its `ConfigLoader` instead — see
    //    [`SecurableApp::with_framework_config`].
    let app = app.with_framework_config(cfg);

    // 3. App-wide HTTP concurrency budget (AC1), default-off. When enabled, a
    //    global concurrency limit back-pressures requests over the cap surface-
    //    wide (queue, not reject — the load-shedding 503 path is the separate
    //    per-query `InFlightLimiter`).
    let app = match concurrency::app_concurrency_layer(cfg) {
        Some(layer) => app.app_layer(layer),
        None => app,
    };

    // 4. Default-off native rate limiter (Issue #3915), per authenticated
    //    principal and per client IP otherwise. Registered after the error
    //    layer, so inside it: the 429 is rendered in the envelope. See
    //    [`rate_limit`].
    match limiter {
        Some(layer) => app.app_layer(layer),
        None => app,
    }
}

/// Insert security-related app state (the auth extension).
///
/// **Seam (Lane A calls, Lane B extends).** Mirrors the spike's
/// `insert_extension(auth_state)`. Called from the app's `state_initializer`,
/// which hands out a shared `&AppState` whose `insert_extension` takes `&self`.
pub fn init_state(app_state: &AutumnAppState, cfg: &SecurityConfig) {
    app_state.insert_extension(ServerAuthState::new(cfg.store.clone(), cfg.mode));
    // B4: install the resource-limit + cursor primitives so the read handlers
    // (row/byte/timeout/in-flight enforcement) and cursor-paged handlers can
    // pull them per-request.
    app_state.insert_extension(ServerSecurityState::from_config(cfg));
}

/// Validate security configuration at startup.
///
/// **Seam (Lane A calls, Lane B extends).** Refuse to start in
/// [`AuthMode::Required`] with zero credentials — every request would be
/// rejected — mirroring `validate_mcp_auth_startup` / `validate_auth_startup`.
/// Also refuse rate-limit settings with a zero rate or burst
/// ([`rate_limit::validate`]).
///
/// # Errors
///
/// Returns a human-readable message when `mode` is `Required` and the store is
/// empty, or when the rate-limit settings are invalid.
pub fn validate_startup(cfg: &SecurityConfig) -> Result<(), String> {
    if let Some(settings) = &cfg.rate_limit {
        rate_limit::validate(settings)?;
    }
    match cfg.mode {
        AuthMode::Anonymous => Ok(()),
        AuthMode::Required if cfg.store.is_empty() => Err(
            "authentication is required (the default) but no credentials are available: \
             provide a bootstrap key or explicitly opt into anonymous mode"
                .to_string(),
        ),
        AuthMode::Required => Ok(()),
    }
}

#[cfg(test)]
mod catalog_tests {
    use super::*;
    use autumn_web::mcp::McpCatalog;

    #[test]
    fn config_defaults_to_the_full_catalog_and_can_change() {
        let cfg = SecurityConfig::new(Arc::new(AuthStore::new()), AuthMode::Anonymous);
        assert_eq!(cfg.mcp_catalog, McpCatalog::Full);
        let cfg = cfg.with_mcp_catalog(McpCatalog::Progressive);
        assert_eq!(cfg.mcp_catalog, McpCatalog::Progressive);
    }

    #[test]
    fn both_app_types_accept_a_catalog_mode() {
        let _ = autumn_web::app().with_mcp_catalog(McpCatalog::Progressive);
        let _ = TestApp::new().with_mcp_catalog(McpCatalog::Progressive);
    }
}
