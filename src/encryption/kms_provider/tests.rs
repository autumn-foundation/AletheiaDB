use super::*;

fn test_config() -> KmsConfig {
    KmsConfig {
        key_id: "alias/test".to_string(),
        // base64 of arbitrary bytes -- decodes fine; decrypt would need a
        // live KMS, which these tests deliberately avoid.
        encrypted_data_key: BASE64.encode(b"wrapped-data-key-ciphertext"),
        region: Some("us-east-1".to_string()),
        endpoint_url: None,
    }
}

#[test]
fn plaintext_to_key_accepts_32_bytes() {
    let bytes = [7u8; 32];
    let key = plaintext_to_key(&bytes).unwrap();
    assert_eq!(key.as_ref(), &bytes);
}

#[test]
fn plaintext_to_key_rejects_non_32() {
    for len in [0usize, 16, 31, 33, 64] {
        let bytes = vec![0u8; len];
        let err = plaintext_to_key(&bytes).unwrap_err();
        assert!(
            matches!(err, KeyProviderError::InvalidKeyFormat(_)),
            "len {len} should be InvalidKeyFormat, got: {err}"
        );
    }
}

#[test]
fn new_rejects_invalid_base64_blob() {
    let cfg = KmsConfig {
        encrypted_data_key: "not!valid!base64!!!".to_string(),
        ..test_config()
    };
    let err = KmsKeyProvider::new(&cfg).unwrap_err();
    assert!(
        matches!(err, KeyProviderError::InvalidKeyFormat(_)),
        "expected InvalidKeyFormat, got: {err}"
    );
}

#[test]
fn new_succeeds_with_valid_config() {
    let provider = KmsKeyProvider::new(&test_config()).unwrap();
    assert_eq!(provider.provider_name(), "kms");
}

#[test]
fn unreachable_endpoint_returns_typed_error_not_panic() {
    // Point at a closed local port so the request fails fast with a
    // transport error. This exercises the async bridge + error mapping
    // without a live KMS (see the KMS coverage-boundary note in the PR).
    let cfg = KmsConfig {
        endpoint_url: Some("http://127.0.0.1:1".to_string()),
        ..test_config()
    };
    let provider = KmsKeyProvider::new(&cfg).unwrap();
    let err = provider.get_mek().unwrap_err();
    // Transport failure or a denied/typed error -- crucially, NOT a panic
    // and NOT a hang.
    assert!(
        matches!(
            err,
            KeyProviderError::Unavailable(_)
                | KeyProviderError::AccessDenied(_)
                | KeyProviderError::Provider(_)
        ),
        "expected a typed transport/denied error, got: {err}"
    );
}

#[test]
fn get_key_version_unknown_is_key_not_found() {
    let provider = KmsKeyProvider::new(&test_config()).unwrap();
    let err = provider.get_key_version(999).unwrap_err();
    assert!(
        matches!(err, KeyProviderError::KeyNotFound),
        "unknown version must be KeyNotFound, got: {err}"
    );
}

#[test]
fn mocked_decrypt_returns_exact_plaintext() {
    // Replay a canned KMS Decrypt success whose plaintext is a fixed, known
    // 32 bytes and assert get_mek() returns exactly those bytes — the
    // success path the unreachable-endpoint test cannot cover.
    use aws_sdk_kms::operation::decrypt::DecryptOutput;
    use aws_smithy_mocks::{mock, mock_client};

    let expected = [0x5Au8; 32];
    let rule = mock!(aws_sdk_kms::Client::decrypt).then_output(move || {
        DecryptOutput::builder()
            .plaintext(Blob::new(expected.to_vec()))
            .build()
    });
    let client = mock_client!(aws_sdk_kms, &[&rule]);

    let provider = KmsKeyProvider::with_client_for_test(client, b"wrapped-blob".to_vec());
    let mek = provider.get_mek().expect("mocked decrypt should succeed");
    assert_eq!(mek.as_ref(), &expected);
}

#[test]
fn mocked_decrypt_non_32_byte_plaintext_is_invalid_format() {
    // A mocked Decrypt returning a non-32-byte plaintext must map to a typed
    // InvalidKeyFormat, never a panic.
    use aws_sdk_kms::operation::decrypt::DecryptOutput;
    use aws_smithy_mocks::{mock, mock_client};

    let rule = mock!(aws_sdk_kms::Client::decrypt).then_output(|| {
        DecryptOutput::builder()
            .plaintext(Blob::new(vec![1u8; 16]))
            .build()
    });
    let client = mock_client!(aws_sdk_kms, &[&rule]);

    let provider = KmsKeyProvider::with_client_for_test(client, b"wrapped-blob".to_vec());
    let err = provider.get_mek().unwrap_err();
    assert!(
        matches!(err, KeyProviderError::InvalidKeyFormat(_)),
        "non-32-byte plaintext must be InvalidKeyFormat, got: {err}"
    );
}

#[test]
fn debug_does_not_leak_blob() {
    let provider = KmsKeyProvider::new(&test_config()).unwrap();
    let dbg = format!("{provider:?}");
    assert!(dbg.contains("redacted"));
    assert!(!dbg.contains("wrapped-data-key"));

    let cfg_dbg = format!("{:?}", test_config());
    assert!(cfg_dbg.contains("redacted"));
    // The base64 blob string must not appear.
    assert!(!cfg_dbg.contains(&BASE64.encode(b"wrapped-data-key-ciphertext")));
}
