//! HTTP server creation and bootstrap.
//!
//! AletheiaDB's HTTP surface is built on [`autumn-web`](autumn_web), which in
//! turn wraps [`axum`]. This module assembles the routes, state, and
//! middleware stack once, and exposes:
//!
//! - [`run_server`] — bind and serve in the `aletheia-server` binary,
//! - [`build_test_router`] — a fully-wired `axum::Router` for integration
//!   tests that drive it with [`tower::ServiceExt::oneshot`],
//! - [`build_test_client`] — the same router wrapped in an autumn
//!   [`TestClient`] (built with the router's own autumn `AppState`, as
//!   autumn-web 0.11's [`TestApp::from_router`] requires).
//!
//! `run_server` hands our routes to autumn and drives autumn's own middleware
//! (request IDs, security headers, CORS, the body-size cap) through its config
//! (see `HardenedConfigLoader` and [`harden_autumn_config`]).
//! `build_test_router` rebuilds just our routes + middleware as a plain axum
//! Router so tests can exercise it through [`tower::ServiceExt::oneshot`]
//! without autumn's lifecycle.
//!
//! **Rate limiting** (Issue #3915): off by default. When
//! [`RateLimitConfig`](crate::http::RateLimitConfig) is enabled (in code, or
//! `ALETHEIADB_RATE_LIMIT_RPS` for the binary), `run_server` turns on
//! autumn-web's native limiter, keyed per authenticated principal and per
//! client IP otherwise; see [`crate::http::rate_limit`]. Its 429 is rendered in
//! the #3234 envelope like every other framework error (see
//! [`crate::http::framework_errors`]). The test router mounts the same layer.

use std::sync::Arc;
use std::time::Duration;

use autumn_web::prelude::AppState as AutumnAppState;
use autumn_web::test::{TestApp, TestClient};
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderName, HeaderValue, Method};
use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin, CorsLayer};
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;

// NOTE: tower-http layers (SetResponseHeaderLayer, CorsLayer, TraceLayer) are
// kept imported for `build_test_router`, which constructs a plain axum::Router
// and is not subject to autumn's `IntoAppLayer` bound.

use crate::AletheiaDB;
use crate::auth::{AuthMode, AuthStore, Role};
use crate::http::auth::{AuthState, validate_auth_startup};
use crate::http::config::{CorsConfig, ServerConfig};
use crate::http::framework_errors::{EnvelopeExceptionFilter, FrameworkErrorLayer};
use crate::http::handlers::all_routes;
use crate::http::rate_limit::NativeRateLimitLayer;
use crate::http::state::AppState;

// ============================================================================
// Public entry points
// ============================================================================

/// Run the HTTP server to completion.
///
/// Creates a fresh `AletheiaDB`, wires it into shared state, assembles the
/// autumn app, and hands control to `autumn_web::app`
/// — which handles the TCP listener, graceful shutdown on SIGINT/SIGTERM, and
/// startup/shutdown tracing. Returns only after the server exits cleanly.
///
/// # Environment variables consumed
///
/// | Name | Purpose | Default |
/// |------|---------|---------|
/// | `ALETHEIADB_PORT` | Listening port | `1963` (in honor of the first Doctor Who broadcast, 23 Nov 1963) |
/// | `ALETHEIADB_HOST` | Bind address | `0.0.0.0` |
/// | `ALETHEIADB_CORS_PERMISSIVE` | Allow any origin | `false` |
/// | `ALETHEIADB_CORS_ORIGINS` | Comma-separated CORS allow-list | — |
///
/// All of these are parsed by the binary entry point into [`ServerConfig`]
/// before reaching this function — `run_server` itself reads no environment
/// variables of its own.
///
/// # Errors
///
/// Returns an IO error if the database fails to initialize or if the
/// rate-limit configuration is invalid. Autumn's own startup failures
/// (e.g. failing to bind the port) terminate the process via
/// [`std::process::exit`]; they are not surfaced as `Err` here.
pub async fn run_server(config: ServerConfig) -> std::io::Result<()> {
    // Install OpenTelemetry tracing from the standard OTEL_* environment
    // (Issue #3376). Disabled unless ALETHEIADB_OTEL is truthy or an OTLP
    // endpoint is configured; the guard flushes + shuts the exporter down when
    // `run_server` returns. A subscriber-already-installed error is non-fatal
    // (the host process may own the subscriber).
    #[cfg(feature = "otel")]
    let _otel_guard =
        match crate::observability::otel::init(&crate::observability::otel::OtelConfig::from_env())
        {
            Ok(guard) => guard,
            Err(e) => {
                eprintln!("WARNING: OpenTelemetry tracing not installed: {e}");
                None
            }
        };

    // Validate config before wiring anything else.
    config
        .rate_limit()
        .validate()
        .map_err(std::io::Error::other)?;

    // Assemble the auth store: persisted keys (if a path is configured or
    // derivable from data_dir), plus an optional env/config bootstrap admin
    // key (memory-only, never persisted).
    let auth_state = build_auth_state(&config).map_err(std::io::Error::other)?;
    match auth_state.mode() {
        AuthMode::Anonymous => {
            // PROMINENT warning: the operator explicitly opted out of auth.
            eprintln!(
                "WARNING: AUTHENTICATION IS DISABLED (auth mode: anonymous). \
                 Every request has full, unauthenticated access to the database. \
                 Do not expose this server to untrusted networks."
            );
            tracing::warn!(
                "authentication disabled (auth mode: anonymous); every request has full access"
            );
        }
        AuthMode::Required => {
            // Conservative default: refuse to start with zero credentials.
            validate_auth_startup(AuthMode::Required, auth_state.store())
                .map_err(std::io::Error::other)?;
        }
    }

    let db = Arc::new(build_database(&config)?);
    // Deliver the per-query resource limits (Issue #3368) to handlers via
    // shared state, exactly as the request-body-size limit is delivered via
    // config into the layer stack below.
    let our_state = AppState::new(db).with_query_limits(config.query_limits().clone());
    let startup_state = our_state.clone();
    let startup_auth = auth_state.clone();
    let shutdown_db = our_state.db_arc();
    let persist_on_shutdown = config.data_dir().is_some();

    eprintln!(
        "Starting AletheiaDB HTTP server on {}",
        config.bind_address()
    );
    match config.data_dir() {
        Some(path) => eprintln!("Data directory: {}", path.display()),
        None => eprintln!(
            "WARNING: no data directory configured — running in-memory; state is lost on shutdown."
        ),
    }
    if config.cors().is_permissive() {
        eprintln!(
            "WARNING: CORS is configured in permissive mode (any origin allowed). \
             This is not recommended for production."
        );
    }

    // Our ServerConfig reaches autumn's config through `HardenedConfigLoader`
    // (host/port, CORS, CSRF, the body-size cap, and the actuator
    // hardening). Earlier versions bridged most of these through
    // `std::env::set_var("AUTUMN_*", ..)`, which needed an `unsafe` block.

    // Framework endpoints autumn mounts outside our AuthContext extractor
    // (they never see AletheiaDB credentials). With the sensitive actuator
    // group forced off by `HardenedConfigLoader`, what remains is
    // health/metadata only — but operators should still block them at the
    // reverse proxy if they must not be publicly reachable.
    eprintln!(
        "Note: framework endpoints served WITHOUT AletheiaDB authentication: \
         /health, /live, /ready, /startup, /actuator/health, /actuator/info, \
         /actuator/metrics, /actuator/a11y, /actuator/ui, /actuator/ui/metrics \
         (and, in the dev profile, an empty /_autumn/inspect: recording is off). \
         Sensitive actuator endpoints (/actuator/env, /actuator/configprops, \
         /actuator/loggers, /actuator/tasks, /actuator/jobs) and \
         /actuator/prometheus are disabled in every profile. Block /actuator and \
         the probe paths at your reverse proxy if they must not be publicly reachable."
    );

    // Request tracing, metrics, and security headers are provided by autumn's
    // baseline middleware. CORS is set on autumn's config by
    // `HardenedConfigLoader`, so operator-facing `ALETHEIADB_CORS_*` settings
    // flow end-to-end into autumn's CorsLayer.

    let rate_limit_store = Arc::clone(auth_state.store());
    let app = autumn_web::app()
        .with_config_loader(HardenedConfigLoader::from_server_config(&config))
        .on_startup(move |autumn_state| {
            let installed = startup_state.clone();
            let installed_auth = startup_auth.clone();
            async move {
                autumn_state.insert_extension(installed);
                autumn_state.insert_extension(installed_auth);
                Ok(())
            }
        })
        // The 413 body-size cap (payload-amplification DoS prevention, Issue
        // #3108) is NOT a `.layer(DefaultBodyLimit)` here: autumn-web 0.11
        // mounts its own `DefaultBodyLimit` from
        // `security.upload.max_request_size_bytes` inside the custom-layer
        // stack, and the innermost limit wins. `HardenedConfigLoader` sets that
        // value from `config.max_request_body_bytes()` instead.
        .routes(all_routes())
        // Framework-answered errors (404, 405, 413, 400/415/422 extractor
        // rejections, 429, 503) in the #3234 envelope (Issue #3915): the layer
        // covers everything inside autumn's user-layer slot, the filter the
        // errors raised outside it (the request deadline).
        .layer(FrameworkErrorLayer::new(config.max_request_body_bytes()))
        .exception_filter(EnvelopeExceptionFilter::new(
            config.max_request_body_bytes(),
        ));
    // Per-principal rate limiting (Issue #3915), when the operator turned it
    // on. Registered after the error layer, so inside it: the 429 is rendered
    // in the envelope.
    let app = match native_rate_limit(&config, rate_limit_store) {
        Some(layer) => app.layer(layer),
        None => app,
    };
    app.run().await;

    // Graceful-shutdown checkpoint. Without this, SIGTERM leaves the string
    // interner and index state behind at the last mutation-threshold snapshot
    // (defaults: 500 new strings / 5-10 minute cadence). A Docker-style
    // stop/start workflow would lose label strings until a checkpoint happened
    // organically, which manifests as `label: "<unknown:N>"` after restart.
    //
    // This runs after `run()` returns (the listener is closed and every
    // request has drained), not in an autumn `on_shutdown` hook: since autumn
    // 0.11 hooks only get what is left of `shutdown_timeout_secs` after the
    // drain, and a hook that overruns is dropped mid-flush.
    persist_indexes_on_shutdown(shutdown_db, persist_on_shutdown).await;

    Ok(())
}

/// The rate limiter `config` asks for, if any (Issue #3915).
fn native_rate_limit(config: &ServerConfig, store: Arc<AuthStore>) -> Option<NativeRateLimitLayer> {
    let rl = config.rate_limit();
    rl.is_enabled()
        .then(|| NativeRateLimitLayer::new(store, rl.requests_per_second(), rl.burst_size()))
}

/// Flush index state once the server has stopped. A no-op for an in-memory
/// server (`persist == false`).
async fn persist_indexes_on_shutdown(db: Arc<AletheiaDB>, persist: bool) {
    if !persist {
        return;
    }
    match tokio::task::spawn_blocking(move || db.persist_indexes()).await {
        Ok(Ok(())) => eprintln!("Shutdown: indexes persisted."),
        Ok(Err(e)) => eprintln!("Shutdown: persist_indexes failed: {e}"),
        Err(e) => eprintln!("Shutdown: persist_indexes task panicked: {e}"),
    }
}

/// Autumn [`ConfigLoader`](autumn_web::config::ConfigLoader) that runs the
/// default five-layer load (framework defaults → profile smart defaults →
/// `autumn.toml` → `autumn-{profile}.toml` → `AUTUMN_*` env vars) and then
/// forces security-relevant framework settings to safe values.
///
/// Autumn mounts its own routes (probes, actuator) *outside* AletheiaDB's
/// `AuthContext` extractor, so they are never authenticated by our API-key
/// layer. Its `dev` profile smart default sets `actuator.sensitive = true`,
/// which additionally exposes `/actuator/env`, `/actuator/configprops`, an
/// unauthenticated `PUT /actuator/loggers/{name}`, `/actuator/tasks`,
/// `/actuator/jobs`, and `/actuator/prometheus` — and `[actuator]` has **no**
/// `AUTUMN_*` env-var mapping, so `AUTUMN_ACTUATOR__SENSITIVE=false` cannot
/// turn it off. This loader pins `actuator.sensitive = false` in every
/// profile: the config-dump and log-mutation endpoints are never served,
/// debug build or not. The remaining always-mounted framework endpoints
/// (health probes, `/actuator/health|info|metrics|a11y|ui`) are documented in
/// `docs/guides/security-quickstart.md` with reverse-proxy guidance.
///
/// It also applies the parts of our [`ServerConfig`] that autumn owns, after
/// every other layer, so they win over operator TOML and `AUTUMN_*` env vars
/// exactly as the old `set_var` bridge did:
///
/// - `server.host` / `server.port` (bind address),
/// - `cors.*` (allowed origins, methods, headers, max age),
/// - `security.upload.max_request_size_bytes`, autumn 0.11's app-wide
///   `DefaultBodyLimit`. It overrides any outer `.layer(DefaultBodyLimit)`,
///   so this config value is the only working way to set the 413 cap,
/// - then [`harden_autumn_config`] (actuator, inspector, CSRF, shutdown
///   budget, connection limits).
#[derive(Debug, Clone)]
struct HardenedConfigLoader {
    host: String,
    port: u16,
    cors_allowed_origins: Vec<String>,
    cors_allowed_methods: Vec<String>,
    cors_allowed_headers: Vec<String>,
    cors_max_age_secs: u64,
    max_request_body_bytes: usize,
}

impl HardenedConfigLoader {
    /// Capture the autumn-owned settings from our [`ServerConfig`].
    fn from_server_config(config: &ServerConfig) -> Self {
        let cors = config.cors();
        // `permissive` maps to a wildcard origin. `restrictive` with zero
        // explicit origins disables CORS entirely, which is fine.
        let cors_allowed_origins = if cors.is_permissive() {
            vec!["*".to_owned()]
        } else {
            cors.allowed_origins().to_vec()
        };
        Self {
            host: config.host().to_owned(),
            port: config.port(),
            cors_allowed_origins,
            cors_allowed_methods: cors.get_allowed_methods().to_vec(),
            cors_allowed_headers: cors.get_allowed_headers().to_vec(),
            cors_max_age_secs: u64::from(cors.get_max_age()),
            max_request_body_bytes: config.max_request_body_bytes(),
        }
    }

    /// Apply the overrides to a loaded autumn config.
    fn apply(&self, config: &mut autumn_web::config::AutumnConfig) {
        config.server.host.clone_from(&self.host);
        config.server.port = self.port;

        config
            .cors
            .allowed_origins
            .clone_from(&self.cors_allowed_origins);
        config
            .cors
            .allowed_methods
            .clone_from(&self.cors_allowed_methods);
        config
            .cors
            .allowed_headers
            .clone_from(&self.cors_allowed_headers);
        config.cors.max_age_secs = self.cors_max_age_secs;

        // App-wide 413 cap (Issue #3108). See the type-level doc.
        config.security.upload.max_request_size_bytes = self.max_request_body_bytes;

        // CSRF, actuator, inspector, shutdown and connection-limit pins
        // shared with the `aletheia-server` daemon.
        harden_autumn_config(config);
    }
}

/// Smallest drain + shutdown-hook budget the AletheiaDB servers accept, in
/// seconds. Matches autumn's `prod` default; see [`harden_autumn_config`].
pub const MIN_SHUTDOWN_TIMEOUT_SECS: u64 = 35;

/// Pin the autumn-web framework settings that are unsafe for an AletheiaDB
/// server, whatever the active profile, operator TOML, or `AUTUMN_*` env vars
/// say.
///
/// Both HTTP servers call this from their config loader: the legacy
/// `aletheiadb` server (`HardenedConfigLoader`) and the `aletheia-server`
/// daemon. They link the same autumn-web, so the list lives in one place.
///
/// autumn mounts its framework routes outside our auth extractors, and its
/// `dev` profile (which the daemon gets unless `AUTUMN_ENV` is set, and which a
/// debug build of the legacy server gets) is tuned for a local web app. Pins:
///
/// - `actuator.sensitive = false`: never serve `/actuator/env`,
///   `/actuator/configprops`, `PUT /actuator/loggers/{name}`,
///   `/actuator/tasks`, or `/actuator/jobs`. `[actuator]` has no `AUTUMN_*`
///   env mapping, so a loader is the only way to turn it off.
/// - `actuator.prometheus = false`: since autumn 0.6 the
///   `/actuator/prometheus` scrape endpoint is on by default and independent
///   of `sensitive`. It would bypass AletheiaDB auth. The daemon serves its own
///   Metrics-class `/metrics`.
/// - `dev.inspector_capacity = 0`: the `dev` profile mounts an unauthenticated
///   request inspector at `/_autumn/inspect` that records the method, path,
///   and status of every request. Zero capacity records nothing.
/// - `security.csrf.enabled = false`: autumn's `prod` profile enables CSRF
///   (right for session-cookie browser forms). AletheiaDB's surfaces are
///   bearer-token JSON APIs with no sessions or forms, so a cross-site POST
///   has nothing to impersonate and CSRF only breaks legitimate POSTs. A
///   future session-backed dashboard should enable CSRF on its own routes.
/// - `server.shutdown_timeout_secs >= MIN_SHUTDOWN_TIMEOUT_SECS`: since
///   autumn 0.11 the drain watchdog calls `process::exit(1)` if requests are
///   still in flight at this deadline, and the `dev` profile sets it to 1s. A
///   slow query during SIGTERM would then kill the process before the index
///   flush. A larger operator value is kept.
/// - `server.http` header-read timeout, keep-alive timeout, header-size cap,
///   HTTP/2 stream cap, and connection cap default to autumn's `prod` values
///   (slow-client / slowloris bounds) when unset. Operator values are kept.
pub fn harden_autumn_config(config: &mut autumn_web::config::AutumnConfig) {
    config.actuator.sensitive = false;
    config.actuator.prometheus = false;
    config.dev.inspector_capacity = 0;
    config.security.csrf.enabled = false;

    config.server.shutdown_timeout_secs = config
        .server
        .shutdown_timeout_secs
        .max(MIN_SHUTDOWN_TIMEOUT_SECS);

    let http = &mut config.server.http;
    http.header_read_timeout_ms.get_or_insert(10_000);
    http.keep_alive_timeout_ms.get_or_insert(75_000);
    http.max_header_bytes.get_or_insert(65_536);
    http.http2_max_concurrent_streams.get_or_insert(100);
    http.max_connections.get_or_insert(10_000);
}

impl autumn_web::config::ConfigLoader for HardenedConfigLoader {
    async fn load(
        &self,
    ) -> Result<autumn_web::config::AutumnConfig, autumn_web::config::ConfigError> {
        let mut config = autumn_web::config::TomlEnvConfigLoader::new()
            .load()
            .await?;
        self.apply(&mut config);
        Ok(config)
    }
}

/// Assemble the [`AuthState`] a [`ServerConfig`] implies.
///
/// - Loads the persisted key store from
///   [`ServerConfig::resolved_auth_persist_path`] when one is configured or
///   derivable, otherwise starts a memory-only store.
/// - Installs the bootstrap admin key (principal name `bootstrap-admin`,
///   role `admin`) when configured. Bootstrap keys are memory-only: they are
///   re-supplied via env/config on every start and never persisted.
///
/// Startup *refusal* (required mode with zero credentials) is enforced by
/// [`run_server`], not here — `build_test_router` deliberately skips it so
/// tests can exercise the uniform-401 behavior of a keyless required-mode
/// server.
fn build_auth_state(config: &ServerConfig) -> Result<AuthState, String> {
    let store = match config.resolved_auth_persist_path() {
        Some(path) => AuthStore::with_persistence(&path)
            .map_err(|e| format!("failed to open auth key store: {e}"))?,
        None => AuthStore::new(),
    };
    if let Some(key) = config.bootstrap_admin_key() {
        store
            .insert_bootstrap_key("bootstrap-admin", Role::Admin, key.expose())
            .map_err(|e| format!("failed to install bootstrap admin key: {e}"))?;
    }
    Ok(AuthState::new(Arc::new(store), config.auth_mode()))
}

/// Construct the [`AletheiaDB`] instance the HTTP server will share.
///
/// Resolution order:
/// 1. If `ALETHEIADB_CONFIG` or `ALETHEIADB_DATA_DIR` is set in the environment,
///    delegate to [`AletheiaDB::open_from_env`] so the server picks up the same
///    config the MCP server, CLI, and Python SDK do.
/// 2. Otherwise use [`ServerConfig::to_unified_config`] — this is the path
///    integration tests take when they pass `data_dir` programmatically without
///    touching the environment.
fn build_database(config: &ServerConfig) -> std::io::Result<AletheiaDB> {
    if crate::config::config_path_from_env().is_some()
        || crate::config::data_dir_from_env().is_some()
    {
        return AletheiaDB::open_from_env().map_err(|e| std::io::Error::other(e.to_string()));
    }
    match config.to_unified_config() {
        None => AletheiaDB::new().map_err(|e| std::io::Error::other(e.to_string())),
        Some(unified) => AletheiaDB::with_unified_config(unified)
            .map_err(|e| std::io::Error::other(e.to_string())),
    }
}

/// Build a fully-wired `axum::Router` suitable for integration tests.
///
/// Registers the crate's HTTP routes on a fresh [`autumn_web::prelude::AppState`]
/// with the provided [`AppState`] pre-installed as an extension, then resolves
/// the state via [`Router::with_state`]. Use [`build_test_client`] to get a
/// `TestClient` over the same router.
///
/// `RateLimitConfig` is validated, and an enabled one mounts the same
/// per-principal limiter as `run_server` (Issue #3915).
///
/// Auth state is derived from `config` (mode, bootstrap key, persist path),
/// exactly as `run_server` derives it — but *without* `run_server`'s
/// "required mode needs at least one credential" startup refusal, so tests
/// can exercise the uniform 401 of a keyless required-mode server. Use
/// [`build_test_router_with_auth`] to inject a pre-populated
/// [`AuthState`]/[`AuthStore`] instead.
///
/// # Errors
///
/// Returns an error string if the rate-limit or auth configuration is invalid.
pub fn build_test_router(state: AppState, config: &ServerConfig) -> Result<Router, String> {
    let auth_state = build_auth_state(config)?;
    build_test_router_with_auth(state, auth_state, config)
}

/// [`build_test_router`] with an explicit [`AuthState`] — for tests that
/// create/revoke keys against a shared [`AuthStore`] handle.
///
/// # Errors
///
/// Returns an error string if the rate-limit configuration is invalid.
pub fn build_test_router_with_auth(
    state: AppState,
    auth_state: AuthState,
    config: &ServerConfig,
) -> Result<Router, String> {
    assemble_test_router(state, auth_state, config).map(|(router, _)| router)
}

/// Build a [`TestClient`] over the same router [`build_test_router`] returns.
///
/// autumn-web 0.11's [`TestApp::from_router`] takes the router's
/// [`AutumnAppState`] as well, so the client can read the app's session
/// config and extensions. This helper passes the exact state the router was
/// built with, so the client and the handlers see the same extensions.
///
/// # Errors
///
/// Returns an error string if the rate-limit or auth configuration is invalid.
pub fn build_test_client(state: AppState, config: &ServerConfig) -> Result<TestClient, String> {
    let auth_state = build_auth_state(config)?;
    build_test_client_with_auth(state, auth_state, config)
}

/// [`build_test_client`] with an explicit [`AuthState`] — for tests that
/// create/revoke keys against a shared [`AuthStore`] handle.
///
/// # Errors
///
/// Returns an error string if the rate-limit configuration is invalid.
pub fn build_test_client_with_auth(
    state: AppState,
    auth_state: AuthState,
    config: &ServerConfig,
) -> Result<TestClient, String> {
    let (router, autumn_state) = assemble_test_router(state, auth_state, config)?;
    Ok(TestApp::from_router(router, autumn_state))
}

/// Shared body of the test-router builders: returns the resolved router and
/// the autumn state its extensions live in.
fn assemble_test_router(
    state: AppState,
    auth_state: AuthState,
    config: &ServerConfig,
) -> Result<(Router, AutumnAppState), String> {
    config.rate_limit().validate()?;

    // Fold the per-query resource limits (Issue #3368) from `config` into the
    // shared state, mirroring how `run_server` wires them — so tests that pass
    // a custom `QueryLimitsConfig` through `ServerConfig` see it enforced.
    let state = state.with_query_limits(config.query_limits().clone());

    let rate_limit = native_rate_limit(config, Arc::clone(auth_state.store()));
    let autumn_state = AutumnAppState::detached();
    autumn_state.insert_extension(state);
    autumn_state.insert_extension(auth_state);
    let client_state = autumn_state.clone();

    let mut router: Router<AutumnAppState> = Router::new();
    for route in all_routes() {
        router = router.route(route.path, route.handler);
    }
    // The same per-principal limiter as `run_server`, inside the error layer
    // added below, so its 429 is rendered in the envelope.
    if let Some(layer) = rate_limit {
        router = router.layer(layer);
    }

    // Layer order matches run_server (minus the rate limiter).
    let router = router
        .layer(SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static("x-content-type-options"),
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static("x-frame-options"),
            HeaderValue::from_static("DENY"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static("content-security-policy"),
            HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'"),
        ))
        .layer(build_cors_layer(config.cors()))
        .layer(TraceLayer::new_for_http())
        // Framework-answered errors in the #3234 envelope, as `run_server`
        // installs them (Issue #3915). This router has no autumn middleware,
        // so there is no exception filter to pair it with.
        .layer(FrameworkErrorLayer::new(config.max_request_body_bytes()))
        // Reject oversized request bodies with 413 before they are buffered /
        // deserialized, bounding the memory a single request can force us to
        // allocate (payload-amplification DoS prevention — Issue #3108).
        .layer(DefaultBodyLimit::max(config.max_request_body_bytes()));

    Ok((router.with_state(autumn_state), client_state))
}

// ============================================================================
// Middleware builders
// ============================================================================

/// Build a tower-http CORS layer from our [`CorsConfig`].
fn build_cors_layer(cors: &CorsConfig) -> CorsLayer {
    let origin = if cors.is_permissive() {
        AllowOrigin::any()
    } else {
        let values: Vec<HeaderValue> = cors
            .allowed_origins()
            .iter()
            .filter_map(|o| HeaderValue::from_str(o).ok())
            .collect();
        AllowOrigin::list(values)
    };

    let methods: Vec<Method> = cors
        .get_allowed_methods()
        .iter()
        .filter_map(|m| m.parse().ok())
        .collect();

    let headers: Vec<HeaderName> = cors
        .get_allowed_headers()
        .iter()
        .filter_map(|h| h.parse().ok())
        .collect();

    CorsLayer::new()
        .allow_origin(origin)
        .allow_methods(AllowMethods::list(methods))
        .allow_headers(AllowHeaders::list(headers))
        .max_age(Duration::from_secs(u64::from(cors.get_max_age())))
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::config::RateLimitConfig;

    #[test]
    fn build_test_router_succeeds_with_default_config() {
        let db = Arc::new(AletheiaDB::new().unwrap());
        let state = AppState::new(db);
        let config = ServerConfig::default();
        assert!(build_test_router(state, &config).is_ok());
    }

    #[test]
    fn build_test_router_rejects_invalid_rate_limit() {
        let db = Arc::new(AletheiaDB::new().unwrap());
        let state = AppState::new(db);
        let config = ServerConfig::builder()
            .rate_limit(RateLimitConfig::new(0, 1))
            .build();
        assert!(build_test_router(state, &config).is_err());
    }

    #[test]
    fn build_cors_layer_permissive_runs() {
        let _ = build_cors_layer(&CorsConfig::permissive());
    }

    #[test]
    fn build_cors_layer_restrictive_runs() {
        let _ = build_cors_layer(&CorsConfig::restrictive());
    }

    /// An `AutumnConfig` carrying the `dev`-profile values the hardening must
    /// override (actuator sensitive, 1s shutdown, inspector recording, no
    /// connection limits).
    fn dev_like_autumn_config() -> autumn_web::config::AutumnConfig {
        let mut config = autumn_web::config::AutumnConfig::default();
        config.actuator.sensitive = true;
        config.actuator.prometheus = true;
        config.dev.inspector_capacity = 100;
        config.security.csrf.enabled = true;
        config.server.shutdown_timeout_secs = 1;
        config.server.http = autumn_web::config::HttpServerConfig::default();
        config
    }

    #[test]
    fn harden_autumn_config_pins_unauthenticated_framework_surfaces_off() {
        let mut config = dev_like_autumn_config();
        harden_autumn_config(&mut config);
        assert!(
            !config.actuator.sensitive,
            "sensitive actuator group served"
        );
        assert!(
            !config.actuator.prometheus,
            "/actuator/prometheus bypasses AletheiaDB auth and must be off"
        );
        assert_eq!(config.dev.inspector_capacity, 0, "inspector still records");
        assert!(!config.security.csrf.enabled);
    }

    #[test]
    fn harden_autumn_config_raises_a_short_shutdown_budget_to_the_floor() {
        let mut config = dev_like_autumn_config();
        harden_autumn_config(&mut config);
        assert_eq!(
            config.server.shutdown_timeout_secs,
            MIN_SHUTDOWN_TIMEOUT_SECS
        );
    }

    #[test]
    fn harden_autumn_config_keeps_larger_operator_values() {
        let mut config = dev_like_autumn_config();
        config.server.shutdown_timeout_secs = 120;
        config.server.http.max_connections = Some(5);
        config.server.http.header_read_timeout_ms = Some(2_000);
        harden_autumn_config(&mut config);
        assert_eq!(config.server.shutdown_timeout_secs, 120);
        assert_eq!(config.server.http.max_connections, Some(5));
        assert_eq!(config.server.http.header_read_timeout_ms, Some(2_000));
    }

    #[test]
    fn harden_autumn_config_fills_unset_slow_client_limits() {
        let mut config = dev_like_autumn_config();
        harden_autumn_config(&mut config);
        let http = &config.server.http;
        assert_eq!(http.header_read_timeout_ms, Some(10_000));
        assert_eq!(http.keep_alive_timeout_ms, Some(75_000));
        assert_eq!(http.max_header_bytes, Some(65_536));
        assert_eq!(http.http2_max_concurrent_streams, Some(100));
        assert_eq!(http.max_connections, Some(10_000));
    }

    #[test]
    fn harden_autumn_config_is_idempotent() {
        let mut once = dev_like_autumn_config();
        harden_autumn_config(&mut once);
        let mut twice = once.clone();
        harden_autumn_config(&mut twice);
        assert_eq!(
            once.server.shutdown_timeout_secs,
            twice.server.shutdown_timeout_secs
        );
        assert_eq!(once.server.http, twice.server.http);
    }

    #[test]
    fn hardened_loader_maps_server_config_onto_autumn_config() {
        let server = ServerConfig::builder()
            .host("127.0.0.1")
            .port(4242)
            .cors(
                CorsConfig::restrictive()
                    .allow_origin("https://a.example")
                    .allow_origin("https://b.example"),
            )
            .max_request_body_bytes(4096)
            .build();
        let mut config = dev_like_autumn_config();
        HardenedConfigLoader::from_server_config(&server).apply(&mut config);

        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.server.port, 4242);
        assert_eq!(
            config.cors.allowed_origins,
            server.cors().allowed_origins().to_vec()
        );
        assert!(
            config
                .cors
                .allowed_origins
                .contains(&"https://b.example".to_owned())
        );
        assert_eq!(
            config.cors.allowed_methods,
            server.cors().get_allowed_methods().to_vec()
        );
        assert_eq!(
            config.cors.allowed_headers,
            server.cors().get_allowed_headers().to_vec()
        );
        assert_eq!(
            config.cors.max_age_secs,
            u64::from(server.cors().get_max_age())
        );
        // The 413 cap goes through autumn's own global DefaultBodyLimit.
        assert_eq!(config.security.upload.max_request_size_bytes, 4096);
        // ...and the shared hardening ran too.
        assert!(!config.actuator.prometheus);
        assert_eq!(
            config.server.shutdown_timeout_secs,
            MIN_SHUTDOWN_TIMEOUT_SECS
        );
    }

    #[test]
    fn hardened_loader_maps_permissive_cors_to_a_wildcard_origin() {
        let server = ServerConfig::builder()
            .cors(CorsConfig::permissive())
            .build();
        let mut config = autumn_web::config::AutumnConfig::default();
        HardenedConfigLoader::from_server_config(&server).apply(&mut config);
        assert_eq!(config.cors.allowed_origins, vec!["*".to_owned()]);
    }

    /// Every file under `dir`, recursively, with its length — a cheap
    /// fingerprint of what a persist wrote.
    fn tree_fingerprint(dir: &std::path::Path) -> Vec<(std::path::PathBuf, u64)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&d) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Ok(meta) = entry.metadata() {
                    out.push((path, meta.len()));
                }
            }
        }
        out.sort();
        out
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_flush_persists_indexes_only_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(AletheiaDB::open(dir.path()).unwrap());
        db.create_node(
            "ShutdownFlushLabel",
            crate::PropertyMapBuilder::new().insert("k", 1i64).build(),
        )
        .unwrap();
        let indexes = dir.path().join("indexes");

        let before = tree_fingerprint(&indexes);
        persist_indexes_on_shutdown(Arc::clone(&db), false).await;
        assert_eq!(
            tree_fingerprint(&indexes),
            before,
            "an in-memory server must not flush"
        );

        persist_indexes_on_shutdown(Arc::clone(&db), true).await;
        assert_ne!(
            tree_fingerprint(&indexes),
            before,
            "a durable server must flush its indexes after run() returns"
        );
    }

    #[tokio::test]
    async fn build_test_client_shares_the_routers_extensions() {
        let db = Arc::new(AletheiaDB::new().unwrap());
        let config = ServerConfig::builder()
            .auth_mode(AuthMode::Anonymous)
            .build();
        let client = build_test_client(AppState::new(db), &config).unwrap();
        // `/status` extracts our `AppState` from the autumn state; a client
        // built over a different state would 500 here.
        client.get("/status").send().await.assert_ok();
    }
}
