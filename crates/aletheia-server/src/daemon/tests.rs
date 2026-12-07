use super::*;

/// The `dev`-profile values autumn resolves for the daemon (it runs under
/// `#[tokio::main]`, so `dev` unless `AUTUMN_ENV` is set).
fn dev_profile_like() -> AutumnConfig {
    let mut config = AutumnConfig::default();
    config.server.host = "127.0.0.1".to_owned();
    config.server.shutdown_timeout_secs = 1;
    config.actuator.sensitive = true;
    config.actuator.prometheus = true;
    config.dev.inspector_capacity = 100;
    config.cors.allowed_origins = vec!["*".to_owned()];
    config
}

fn loader() -> DaemonConfigLoader {
    DaemonConfigLoader {
        host: "0.0.0.0".to_owned(),
        port: 4321,
        max_request_body_bytes: 8192,
    }
}

#[tokio::test]
async fn a_bad_rate_limit_value_refuses_to_start() {
    let mut config = DaemonConfig::new();
    config.rate_limit = Err("ALETHEIADB_RATE_LIMIT_RPS must be greater than 0".to_owned());
    let err = run_server(config).await.expect_err("refused");
    assert!(err.contains("ALETHEIADB_RATE_LIMIT_RPS"), "{err}");
}

#[test]
fn loader_pins_bind_address_and_body_cap() {
    let mut config = dev_profile_like();
    loader().apply(&mut config);
    assert_eq!(config.server.host, "0.0.0.0");
    assert_eq!(config.server.port, 4321);
    assert_eq!(config.security.upload.max_request_size_bytes, 8192);
}

#[test]
fn loader_drops_the_dev_profile_wildcard_cors_origin() {
    let mut config = dev_profile_like();
    loader().apply(&mut config);
    assert!(
        config.cors.allowed_origins.is_empty(),
        "a wildcard origin lets any web page drive an anonymous loopback daemon"
    );
}

#[test]
fn loader_keeps_explicit_operator_cors_origins() {
    let mut config = dev_profile_like();
    config.cors.allowed_origins = vec!["https://app.example".to_owned(), " * ".to_owned()];
    loader().apply(&mut config);
    assert_eq!(
        config.cors.allowed_origins,
        vec!["https://app.example".to_owned()]
    );
}

#[test]
fn loader_applies_the_shared_framework_hardening() {
    let mut config = dev_profile_like();
    loader().apply(&mut config);
    assert!(!config.actuator.sensitive);
    assert!(
        !config.actuator.prometheus,
        "/actuator/prometheus bypasses RBAC"
    );
    assert_eq!(config.dev.inspector_capacity, 0);
    assert_eq!(
        config.server.shutdown_timeout_secs,
        aletheiadb::http::MIN_SHUTDOWN_TIMEOUT_SECS
    );
    assert_eq!(config.server.http.max_connections, Some(10_000));
}

#[test]
fn base_url_advertises_loopback_for_an_unspecified_bind_address() {
    let config = DaemonConfig::new().with_host("0.0.0.0").with_port(1963);
    assert_eq!(config.base_url(), "http://127.0.0.1:1963");
    assert_eq!(config.mcp_endpoint(), "http://127.0.0.1:1963/mcp");
}

#[test]
fn base_url_keeps_an_explicit_host() {
    let config = DaemonConfig::new().with_host("db.internal").with_port(9000);
    assert_eq!(config.base_url(), "http://db.internal:9000");
}

#[test]
fn base_url_brackets_a_literal_ipv6_host() {
    let config = DaemonConfig::new().with_host("::1").with_port(1963);
    assert_eq!(config.base_url(), "http://[::1]:1963");
}

#[test]
fn mcp_catalog_env_values() {
    assert_eq!(parse_mcp_catalog("full"), Some(McpCatalog::Full));
    assert_eq!(
        parse_mcp_catalog(" Progressive "),
        Some(McpCatalog::Progressive)
    );
    assert_eq!(parse_mcp_catalog("lazy"), None);
}

#[test]
fn resolve_mcp_catalog_handles_unset_empty_good_and_bad() {
    assert_eq!(resolve_mcp_catalog(None), Ok(McpCatalog::Progressive));
    assert_eq!(resolve_mcp_catalog(Some("  ")), Ok(McpCatalog::Progressive));
    assert_eq!(resolve_mcp_catalog(Some("full")), Ok(McpCatalog::Full));
    let warning = resolve_mcp_catalog(Some("lazy")).unwrap_err();
    assert!(warning.contains("ALETHEIADB_MCP_CATALOG") && warning.contains("lazy"));
}

#[test]
fn with_mcp_catalog_overrides_the_default() {
    let config = DaemonConfig::new().with_mcp_catalog(McpCatalog::Full);
    assert_eq!(config.mcp_catalog, McpCatalog::Full);
}

#[test]
fn default_catalog_is_progressive() {
    assert_eq!(DaemonConfig::new().mcp_catalog, McpCatalog::Progressive);
}

#[test]
fn default_bind_is_loopback() {
    assert_eq!(DaemonConfig::new().bind_address(), "127.0.0.1:1963");
}

// The lock's own behavior (exclusive claim, stale reclaim, live-owner
// refusal, ownership-checked release) is tested where it lives, in
// `aletheiadb::daemon_lock` — duplicating it here would only let the two
// copies drift.

#[test]
fn anonymous_auth_on_a_public_bind_is_refused() {
    let config = DaemonConfig::new()
        .with_host("0.0.0.0")
        .with_auth_mode(AuthMode::Anonymous);
    let refused = validate_exposure(&config)
        .expect_err("an unauthenticated daemon must not bind a public address");
    assert!(
        refused.contains(ALLOW_ANONYMOUS_NETWORK_ENV),
        "the refusal names the deliberate opt-out: {refused}"
    );
}

#[test]
fn anonymous_auth_on_loopback_is_allowed() {
    let config = DaemonConfig::new()
        .with_host("127.0.0.1")
        .with_auth_mode(AuthMode::Anonymous);
    assert!(
        validate_exposure(&config).is_ok(),
        "anonymous local development stays supported"
    );
}

#[test]
fn authenticated_public_binds_are_allowed() {
    let config = DaemonConfig::new()
        .with_host("0.0.0.0")
        .with_auth_mode(AuthMode::Required);
    assert!(validate_exposure(&config).is_ok());
}

#[test]
fn a_hostname_bind_counts_as_public() {
    // DNS decides where a hostname resolves, so the exposure check must not
    // assume it is local.
    assert!(is_public_bind("db.internal"));
    assert!(!is_public_bind("localhost"));
    assert!(!is_public_bind("::1"));
}

#[test]
fn the_owned_directory_comes_from_the_data_dir_when_set() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = DaemonConfig::new().with_data_dir(dir.path());
    assert_eq!(owned_data_dir(&config).as_deref(), Some(dir.path()));
}

#[test]
fn builders_set_rate_limit_bootstrap_key_and_auth_mode() {
    let config = DaemonConfig::default()
        .with_rate_limit(Some(RateLimitSettings::new(50, 10)))
        .with_auth_mode(AuthMode::Anonymous)
        .with_bootstrap_admin_key(SecretString::new("bootstrap-secret"));
    assert_eq!(config.rate_limit, Ok(Some(RateLimitSettings::new(50, 10))));
    assert_eq!(config.auth_mode(), AuthMode::Anonymous);
    assert_eq!(
        config
            .bootstrap_admin_key
            .as_ref()
            .map(SecretString::expose),
        Some("bootstrap-secret")
    );

    let off = config.with_rate_limit(None);
    assert_eq!(off.rate_limit, Ok(None));
    assert_eq!(DaemonConfig::default().auth_mode(), AuthMode::Required);
}

#[test]
fn auth_mode_labels_flag_anonymous_mode() {
    assert_eq!(auth_mode_label(AuthMode::Required), "required");
    assert!(auth_mode_label(AuthMode::Anonymous).contains("no authentication"));
}

/// A daemon with a data directory opens a durable database there, and a
/// second open of the same directory reads what the first wrote.
#[test]
fn build_database_opens_the_configured_data_dir() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = DaemonConfig::new().with_data_dir(dir.path().join("db"));
    let id = {
        let db = build_database(&config).expect("open");
        db.create_node("Doc", aletheiadb::PropertyMapBuilder::new().build())
            .expect("create")
    };
    let reopened = build_database(&config).expect("reopen");
    assert!(reopened.get_node(id).is_ok(), "node survives a reopen");
}

#[test]
fn build_database_reports_an_unopenable_data_dir() {
    let dir = tempfile::tempdir().expect("tempdir");
    let blocker = dir.path().join("file");
    std::fs::write(&blocker, b"not a directory").expect("write");
    let Err(err) = build_database(&DaemonConfig::new().with_data_dir(&blocker)) else {
        panic!("a file is not a data directory");
    };
    assert!(err.contains("failed to open database at"), "{err}");
}

/// The bootstrap key verifies as an admin; a store with an owned directory
/// persists keys minted through it.
#[test]
fn build_auth_store_installs_the_bootstrap_key_and_persists_keys() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = DaemonConfig::new().with_bootstrap_admin_key(SecretString::new(
        "daemon-bootstrap-admin-key-0123456789abcdef",
    ));
    let store = build_auth_store(&config, Some(dir.path())).expect("store");
    let admin = store
        .verify("daemon-bootstrap-admin-key-0123456789abcdef")
        .expect("bootstrap key verifies");
    assert_eq!(admin.role, Role::Admin);

    let (_, minted) = store.create_key("reader", Role::Reader).expect("mint");
    let reopened = build_auth_store(&DaemonConfig::new(), Some(dir.path())).expect("reopen");
    assert_eq!(
        reopened.verify(&minted).map(|p| p.role),
        Some(Role::Reader),
        "a minted key is persisted under the owned directory"
    );
    assert!(dir.path().join("auth").join("keys.json").is_file());

    // Without an owned directory, the store is memory-only and empty.
    assert!(
        build_auth_store(&DaemonConfig::new(), None)
            .expect("memory")
            .is_empty()
    );
}

#[test]
fn build_auth_store_reports_an_unreadable_key_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("auth")).expect("mkdir");
    std::fs::write(dir.path().join("auth").join("keys.json"), b"{not json").expect("write");
    let Err(err) = build_auth_store(&DaemonConfig::new(), Some(dir.path())) else {
        panic!("a corrupt key file is refused");
    };
    assert!(err.contains("failed to open auth key store"), "{err}");
}
