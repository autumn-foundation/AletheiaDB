use super::*;

#[test]
fn json_field_walks_objects_and_arrays() {
    let v = serde_json::json!({"data": {"id": 42, "rows": [{"name": "Alice"}]}});
    assert_eq!(json_field(&v, "data.id").as_deref(), Some("42"));
    assert_eq!(json_field(&v, "data.rows.0.name").as_deref(), Some("Alice"));
    assert_eq!(json_field(&v, "data.missing"), None);
    assert_eq!(json_field(&v, "data.rows.5"), None);
}

#[test]
fn as_of_query_is_valid_json_with_the_timestamp() {
    let body = as_of_query(1_700_000_000_000_000);
    let v: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(v["operation"], "execute_query");
    assert_eq!(
        v["query"],
        "AS OF '1700000000000000' MATCH (n:Person) RETURN n"
    );
}

#[cfg(unix)]
#[test]
fn random_hex_has_two_digits_per_byte() {
    let hex = random_hex(32).expect("urandom");
    assert_eq!(hex.len(), 64);
    assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
}
