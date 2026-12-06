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
