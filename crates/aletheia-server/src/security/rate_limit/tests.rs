use super::*;
use aletheiadb::auth::{AuthMode, AuthStore};
use std::sync::Arc;

#[test]
fn zero_rate_or_burst_is_refused() {
    assert!(validate(&RateLimitSettings::new(0, 5)).is_err());
    assert!(validate(&RateLimitSettings::new(5, 0)).is_err());
    assert!(validate(&RateLimitSettings::new(5, 1)).is_ok());
}

#[test]
fn a_layer_only_when_turned_on() {
    let cfg = SecurityConfig::new(Arc::new(AuthStore::new()), AuthMode::Anonymous);
    assert!(layer(&cfg).is_none(), "off by default");
    let on = cfg.with_rate_limit(Some(RateLimitSettings::new(u64::MAX, 2)));
    assert!(
        layer(&on).is_some(),
        "a huge rate saturates instead of failing"
    );
}
