use super::*;

#[test]
fn auth_mode_default_is_required() {
    assert_eq!(AuthMode::default(), AuthMode::Required);
}

#[test]
fn auth_mode_from_str_roundtrip() {
    assert_eq!("required".parse::<AuthMode>(), Ok(AuthMode::Required));
    assert_eq!("anonymous".parse::<AuthMode>(), Ok(AuthMode::Anonymous));
    assert_eq!("REQUIRED".parse::<AuthMode>(), Ok(AuthMode::Required));
    assert_eq!(" Anonymous ".parse::<AuthMode>(), Ok(AuthMode::Anonymous));
    assert!("open".parse::<AuthMode>().is_err());
    assert!("".parse::<AuthMode>().is_err());
}

#[test]
fn auth_mode_display() {
    assert_eq!(AuthMode::Required.to_string(), "required");
    assert_eq!(AuthMode::Anonymous.to_string(), "anonymous");
}

#[test]
fn parse_auth_mode_value_is_fail_closed() {
    // Unset → Required.
    assert_eq!(parse_auth_mode_value(None), AuthMode::Required);
    // Valid values pass through (case-insensitive, trimmed).
    assert_eq!(parse_auth_mode_value(Some("required")), AuthMode::Required);
    assert_eq!(
        parse_auth_mode_value(Some("anonymous")),
        AuthMode::Anonymous
    );
    assert_eq!(
        parse_auth_mode_value(Some(" ANONYMOUS ")),
        AuthMode::Anonymous
    );
    // Invalid values MUST fall back to Required, never Anonymous.
    assert_eq!(parse_auth_mode_value(Some("open")), AuthMode::Required);
    assert_eq!(
        parse_auth_mode_value(Some("anonymos")),
        AuthMode::Required,
        "a typo near 'anonymous' must still fail closed"
    );
    assert_eq!(parse_auth_mode_value(Some("")), AuthMode::Required);
}

#[test]
fn secret_string_debug_is_redacted() {
    let secret = SecretString::new("aletheia_sk_super_secret_value");
    let debug = format!("{secret:?}");
    assert!(!debug.contains("super_secret_value"));
    assert!(debug.contains("redacted"));
    assert_eq!(secret.expose(), "aletheia_sk_super_secret_value");
}
