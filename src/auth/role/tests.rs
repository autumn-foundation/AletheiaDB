use super::*;

/// Full 4x4 truth table for the role/permission matrix.
#[test]
fn role_permission_matrix_truth_table() {
    use AccessClass::{Admin, Metrics, Read, Write};

    let cases: &[(Role, AccessClass, bool)] = &[
        (Role::Admin, Read, true),
        (Role::Admin, Write, true),
        (Role::Admin, Admin, true),
        (Role::Admin, Metrics, true),
        (Role::Writer, Read, true),
        (Role::Writer, Write, true),
        (Role::Writer, Admin, false),
        (Role::Writer, Metrics, true),
        (Role::Reader, Read, true),
        (Role::Reader, Write, false),
        (Role::Reader, Admin, false),
        (Role::Reader, Metrics, true),
        (Role::Metrics, Read, false),
        (Role::Metrics, Write, false),
        (Role::Metrics, Admin, false),
        (Role::Metrics, Metrics, true),
    ];
    for &(role, class, expected) in cases {
        assert_eq!(
            role.allows(class),
            expected,
            "{role}.allows({class}) should be {expected}"
        );
    }
}

#[test]
fn role_from_str_accepts_known_roles_case_insensitively() {
    assert_eq!("admin".parse::<Role>(), Ok(Role::Admin));
    assert_eq!("writer".parse::<Role>(), Ok(Role::Writer));
    assert_eq!("reader".parse::<Role>(), Ok(Role::Reader));
    assert_eq!("metrics".parse::<Role>(), Ok(Role::Metrics));
    assert_eq!("ADMIN".parse::<Role>(), Ok(Role::Admin));
    assert_eq!(" Reader ".parse::<Role>(), Ok(Role::Reader));
}

#[test]
fn role_from_str_rejects_unknown_roles() {
    assert!("root".parse::<Role>().is_err());
    assert!("".parse::<Role>().is_err());
    assert!("read-only".parse::<Role>().is_err());
    let err = "superuser".parse::<Role>().unwrap_err();
    assert!(err.to_string().contains("superuser"));
}

#[test]
fn role_serde_lowercase() {
    assert_eq!(serde_json::to_string(&Role::Reader).unwrap(), "\"reader\"");
    assert_eq!(serde_json::to_string(&Role::Admin).unwrap(), "\"admin\"");
    let parsed: Role = serde_json::from_str("\"writer\"").unwrap();
    assert_eq!(parsed, Role::Writer);
    // Unknown role strings are rejected by serde too.
    assert!(serde_json::from_str::<Role>("\"root\"").is_err());
}

#[test]
fn role_display_lowercase() {
    assert_eq!(Role::Admin.to_string(), "admin");
    assert_eq!(Role::Writer.to_string(), "writer");
    assert_eq!(Role::Reader.to_string(), "reader");
    assert_eq!(Role::Metrics.to_string(), "metrics");
}

#[test]
fn access_class_display_lowercase() {
    assert_eq!(AccessClass::Read.to_string(), "read");
    assert_eq!(AccessClass::Write.to_string(), "write");
    assert_eq!(AccessClass::Admin.to_string(), "admin");
    assert_eq!(AccessClass::Metrics.to_string(), "metrics");
}
