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
