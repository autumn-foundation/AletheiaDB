//! Native per-principal rate limiting for the daemon (Issue #3915).
//!
//! The daemon uses autumn-web 0.11's own limiter (`[security.rate_limit]`),
//! shared with the legacy server through [`aletheiadb::http::rate_limit`]:
//!
//! - **Keying**: per authenticated principal (a valid API key, verified by
//!   [`RateLimitPrincipalLayer`](aletheiadb::http::RateLimitPrincipalLayer)
//!   before the limiter runs), per client IP otherwise. Made-up tokens fall
//!   back to the IP bucket, so they cannot mint fresh buckets.
//! - **State**: a token bucket per key in autumn's bounded in-memory LRU
//!   (10,000 keys). This replaces the earlier per-IP `tower-governor` layer,
//!   whose keyed state grew without bound and needed a GC task.
//! - **Response**: a `429` with `Retry-After` and `X-RateLimit-*`, rendered in
//!   the #3234 envelope by the shared `FrameworkErrorLayer`
//!   (`RESOURCE_EXHAUSTED`, `retriable: true`, `details.retry_after_secs`).
//! - **Default**: off. [`SecurityConfig::rate_limit`] (or
//!   `ALETHEIADB_RATE_LIMIT_RPS` for the binary) turns it on.
//!
//! [`apply_security`](crate::security::apply_security) mounts [`layer`] in the
//! app's user-layer slot, so the production daemon and the proving ground get
//! the same limiter. It covers every HTTP route and every MCP `tools/call` (the
//! call is replayed through the app stack with the caller's `Authorization`
//! header, so it is charged once, to the principal). The `/mcp` gate charges a
//! clone of the same layer for non-tool methods and refused requests (Issue
//! #3919). See
//! [`aletheiadb::http::rate_limit`] for why this is a mounted layer rather than
//! autumn's config-driven `[security.rate_limit]`.

use aletheiadb::http::NativeRateLimitLayer;

use crate::security::{RateLimitSettings, SecurityConfig};

/// Refuse rate-limit settings that would wedge or silently disable the limiter:
/// a zero rate never refills a bucket, and a zero burst admits nothing.
///
/// # Errors
///
/// Returns a message naming the bad field.
pub fn validate(settings: &RateLimitSettings) -> Result<(), String> {
    if settings.rps == 0 {
        return Err("rate limit: requests per second must be greater than 0".to_owned());
    }
    if settings.burst == 0 {
        return Err("rate limit: burst must be greater than 0".to_owned());
    }
    Ok(())
}

/// The limiter `cfg` asks for, or `None` when rate limiting is off.
#[must_use]
pub fn layer(cfg: &SecurityConfig) -> Option<NativeRateLimitLayer> {
    let settings = cfg.rate_limit?;
    let rps = u32::try_from(settings.rps).unwrap_or(u32::MAX);
    Some(NativeRateLimitLayer::new(
        cfg.store.clone(),
        rps,
        settings.burst,
    ))
}

#[cfg(test)]
mod tests {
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
}
