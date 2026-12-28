use axum::http::Uri;
use serde_json::json;

use super::{body_arguments, query_arguments};

#[test]
fn query_keys_are_percent_decoded() {
    let uri = Uri::from_static("/nodes?label=P&as_of%5Fvalid_time=2000");
    assert_eq!(
        query_arguments(&uri),
        Some(json!({"label": "P", "as_of_valid_time": "2000"}))
    );
    assert_eq!(query_arguments(&Uri::from_static("/nodes")), None);
}

#[test]
fn a_body_is_parsed_only_when_it_can_hold_the_key() {
    let plain = br#"{"as_of_valid_time": 1}"#;
    assert_eq!(
        body_arguments("get_node", plain),
        Some(json!({"as_of_valid_time": 1}))
    );
    let escaped = br#"{"as\u005fof_valid_time": 1}"#;
    assert_eq!(
        body_arguments("get_node", escaped),
        Some(json!({"as_of_valid_time": 1}))
    );
    assert_eq!(body_arguments("get_node", br#"{"label": "P"}"#), None);
    assert_eq!(
        body_arguments("create_node", br#"{"label": "P"}"#),
        Some(json!({"label": "P"}))
    );
    assert_eq!(body_arguments("get_node", b"as_of_ not json"), None);
    assert_eq!(body_arguments("get_node", b""), None);
}
