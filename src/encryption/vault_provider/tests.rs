use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};

const TEST_TOKEN: &str = "s.SUPERSECRETVAULTTOKEN123";

static PORT_HINT: AtomicU64 = AtomicU64::new(0);

/// Spawn a one-shot HTTP server that returns `response` (raw HTTP/1.1) for a
/// single request, then closes. Returns the bound `127.0.0.1:PORT` address.
fn spawn_once(response: &'static str) -> String {
    let _ = PORT_HINT.fetch_add(1, Ordering::Relaxed);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    format!("http://127.0.0.1:{}", addr.port())
}

fn hex_body(hex: &str) -> String {
    let json = format!("{{\"data\":{{\"data\":{{\"key\":\"{hex}\"}},\"metadata\":{{}}}}}}");
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        json.len(),
        json
    )
}

#[test]
fn get_mek_recovers_hex_key() {
    // 64 hex chars = 32 bytes of 0xAB.
    let hex = "ab".repeat(32);
    let response: &'static str = Box::leak(hex_body(&hex).into_boxed_str());
    let addr = spawn_once(response);

    let cfg = VaultConfig::new(addr, TEST_TOKEN, "myapp/mek");
    let provider = VaultKeyProvider::new(&cfg).unwrap();
    let mek = provider.get_mek().unwrap();
    assert_eq!(mek.as_ref(), &[0xABu8; 32]);
    assert_eq!(provider.provider_name(), "vault");
}

#[test]
fn get_mek_recovers_base64_key() {
    let raw = [0x11u8; 32];
    let b64 = BASE64.encode(raw);
    let json = format!("{{\"data\":{{\"data\":{{\"key\":\"{b64}\"}}}}}}");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        json.len(),
        json
    );
    let response: &'static str = Box::leak(response.into_boxed_str());
    let addr = spawn_once(response);

    let cfg = VaultConfig::new(addr, TEST_TOKEN, "myapp/mek");
    let provider = VaultKeyProvider::new(&cfg).unwrap();
    let mek = provider.get_mek().unwrap();
    assert_eq!(mek.as_ref(), &raw);
}

#[test]
fn forbidden_is_access_denied() {
    let response = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let addr = spawn_once(response);
    let cfg = VaultConfig::new(addr, TEST_TOKEN, "myapp/mek");
    let provider = VaultKeyProvider::new(&cfg).unwrap();
    let err = provider.get_mek().unwrap_err();
    assert!(
        matches!(err, KeyProviderError::AccessDenied(_)),
        "expected AccessDenied, got: {err}"
    );
    // Token must not leak in the error.
    assert!(!err.to_string().contains(TEST_TOKEN));
}

#[test]
fn missing_field_is_typed_error() {
    let json = "{\"data\":{\"data\":{\"other\":\"value\"}}}";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        json.len(),
        json
    );
    let response: &'static str = Box::leak(response.into_boxed_str());
    let addr = spawn_once(response);
    let cfg = VaultConfig::new(addr, TEST_TOKEN, "myapp/mek");
    let provider = VaultKeyProvider::new(&cfg).unwrap();
    let err = provider.get_mek().unwrap_err();
    assert!(
        matches!(err, KeyProviderError::KeyNotFound),
        "expected KeyNotFound for missing field, got: {err}"
    );
}

#[test]
fn connection_refused_is_unavailable() {
    // Nothing listening on this port -> connection refused, fast.
    let cfg = VaultConfig::new("http://127.0.0.1:1", TEST_TOKEN, "myapp/mek");
    let provider = VaultKeyProvider::new(&cfg).unwrap();
    let err = provider.get_mek().unwrap_err();
    assert!(
        matches!(err, KeyProviderError::Unavailable(_)),
        "expected Unavailable, got: {err}"
    );
    assert!(!err.to_string().contains(TEST_TOKEN));
}

#[test]
fn not_found_status_is_key_not_found() {
    let response = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let addr = spawn_once(response);
    let cfg = VaultConfig::new(addr, TEST_TOKEN, "myapp/mek");
    let provider = VaultKeyProvider::new(&cfg).unwrap();
    let err = provider.get_mek().unwrap_err();
    assert!(matches!(err, KeyProviderError::KeyNotFound), "got: {err}");
}

#[test]
fn debug_does_not_leak_token() {
    let cfg = VaultConfig::new("https://vault.example.com", TEST_TOKEN, "myapp/mek");
    let provider = VaultKeyProvider::new(&cfg).unwrap();
    let dbg = format!("{provider:?}");
    assert!(
        !dbg.contains(TEST_TOKEN),
        "provider Debug leaked token: {dbg}"
    );
    assert!(dbg.contains("redacted"));

    let cfg_dbg = format!("{cfg:?}");
    assert!(
        !cfg_dbg.contains(TEST_TOKEN),
        "config Debug leaked token: {cfg_dbg}"
    );
    assert!(cfg_dbg.contains("redacted"));
}

#[test]
fn get_key_version_unknown_is_key_not_found() {
    let cfg = VaultConfig::new("http://127.0.0.1:1", TEST_TOKEN, "myapp/mek");
    let provider = VaultKeyProvider::new(&cfg).unwrap();
    let err = provider.get_key_version(7).unwrap_err();
    assert!(matches!(err, KeyProviderError::KeyNotFound), "got: {err}");
}

#[test]
fn decode_key_material_variants() {
    // hex
    let hex = "cd".repeat(32);
    assert_eq!(decode_key_material(&hex).unwrap().as_ref(), &[0xCDu8; 32]);
    // base64
    let b64 = BASE64.encode([0x22u8; 32]);
    assert_eq!(decode_key_material(&b64).unwrap().as_ref(), &[0x22u8; 32]);
    // garbage
    assert!(matches!(
        decode_key_material("nope").unwrap_err(),
        KeyProviderError::InvalidKeyFormat(_)
    ));
}
