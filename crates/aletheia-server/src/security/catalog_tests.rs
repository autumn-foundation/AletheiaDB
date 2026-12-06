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
