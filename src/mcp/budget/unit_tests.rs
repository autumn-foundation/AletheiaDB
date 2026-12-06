use super::*;

fn budget_req(bytes: u64, priority: &[&str]) -> BudgetRequest {
    BudgetRequest {
        effective_bytes: bytes,
        max_tokens: None,
        max_bytes: Some(bytes),
        priority_properties: priority.iter().map(|s| s.to_string()).collect(),
    }
}

/// F3: eliding several small (below-descriptor-cost) properties must never
/// make the elide rung serialize larger than the full rung — the ladder is
/// monotonic.
#[test]
fn f3_elide_rung_never_larger_than_full() {
    // Several ~60-90 byte string properties, each smaller than the elision
    // descriptor's fixed cost, so none should be elided.
    let node = json!({
        "id": 1,
        "label": "Doc",
        "properties": {
            "a": "a".repeat(60),
            "b": "b".repeat(75),
            "c": "c".repeat(90),
            "d": "d".repeat(80),
        }
    });
    let budget = budget_req(10_000, &[]);
    let args = json!({});
    let full = build_candidate(node.clone(), Rung::Full, &budget, "get_node", &args, 10_000);
    let elided = build_candidate(
        node.clone(),
        Rung::ElideProperties,
        &budget,
        "get_node",
        &args,
        10_000,
    );
    // Compare the payload excluding the disclosed `budget` metadata block:
    // its `rung` label alone is intrinsically longer for the elide rung
    // ("elided_properties" vs "full") and is not data the caller pays for
    // in content terms. What must never grow is the *data* itself.
    assert!(
        payload_bytes(&elided) <= payload_bytes(&full),
        "elide-rung payload ({}) must not exceed full-rung payload ({})",
        payload_bytes(&elided),
        payload_bytes(&full),
    );
    // None of the small props should have been elided.
    assert!(
        !json_contains_elided(&elided),
        "no property small enough to shrink should be elided"
    );

    // A genuinely bulky property, by contrast, IS elided and shrinks.
    let big = json!({
        "id": 2,
        "label": "Doc",
        "properties": { "bio": "x".repeat(4000) }
    });
    let big_full = build_candidate(big.clone(), Rung::Full, &budget, "get_node", &args, 10_000);
    let big_elided = build_candidate(
        big,
        Rung::ElideProperties,
        &budget,
        "get_node",
        &args,
        10_000,
    );
    assert!(json_contains_elided(&big_elided), "bulky prop must elide");
    assert!(measured_bytes(&big_elided) < measured_bytes(&big_full));
}

fn json_contains_elided(value: &Value) -> bool {
    match value {
        Value::Object(m) => {
            if m.get("elided").and_then(Value::as_bool).unwrap_or(false) {
                return true;
            }
            m.values().any(json_contains_elided)
        }
        Value::Array(a) => a.iter().any(json_contains_elided),
        _ => false,
    }
}

/// Serialized size of a candidate with the disclosed `budget` metadata block
/// removed, so payload-only (data) growth can be compared across rungs
/// without the intrinsic difference in the rung label string.
fn payload_bytes(value: &Value) -> usize {
    let mut v = value.clone();
    if let Value::Object(m) = &mut v {
        m.remove("budget");
    }
    measured_bytes(&v)
}

/// F2: a `get_node_history` version's fetch handle addresses the exact
/// superseded version via `get_node_at_time` with the PARENT node id (from
/// the wrapper) plus the version's own coordinates — never a null id.
#[test]
fn f2_history_version_handle_targets_parent_at_time() {
    let history = json!({
        "node_id": 42,
        "version_count": 1,
        "versions": [
            {
                "version_id": 7,
                "version_number": 1,
                "valid_from": "2024-01-01T00:00:00Z",
                "valid_to": null,
                "transaction_from": "2024-01-02T00:00:00Z",
                "transaction_to": null,
                "label": "Person",
                "properties": { "bio": "x".repeat(4000) }
            }
        ]
    });
    let budget = budget_req(600, &[]);
    let shaped = build_candidate(
        history,
        Rung::Summaries,
        &budget,
        "get_node_history",
        &json!({ "node_id": 42 }),
        600,
    );
    let handle = find_any_fetch(&shaped).expect("a version fetch handle must exist");
    assert_eq!(handle["tool"], json!("get_node_at_time"));
    assert_eq!(handle["arguments"]["node_id"], json!(42));
    assert_eq!(
        handle["arguments"]["valid_time"],
        json!("2024-01-01T00:00:00Z")
    );
    assert_eq!(
        handle["arguments"]["transaction_time"],
        json!("2024-01-02T00:00:00Z")
    );
}

fn find_any_fetch(value: &Value) -> Option<Value> {
    match value {
        Value::Object(m) => {
            if let Some(f) = m.get("fetch")
                && f.get("tool").is_some()
            {
                return Some(f.clone());
            }
            m.values().find_map(find_any_fetch)
        }
        Value::Array(a) => a.iter().find_map(find_any_fetch),
        _ => None,
    }
}

/// F6: a non-object payload is still held to the byte cap with a disclosed
/// truncation marker rather than emitted unbounded.
#[test]
fn f6_enforce_raw_cap_truncates_with_marker() {
    let budget = budget_req(80, &[]);
    let long = "z".repeat(1000);
    let out = enforce_raw_cap(long, &budget).expect("should truncate, not error");
    assert!(out.len() <= 80, "raw payload capped: {} bytes", out.len());
    assert!(out.contains("truncated"), "truncation is disclosed");
}

#[test]
fn f6_enforce_raw_cap_too_small_errors() {
    let budget = budget_req(4, &[]);
    let err = enforce_raw_cap("hello world".repeat(10), &budget).unwrap_err();
    assert_eq!(err.code(), McpErrorCode::InvalidArgument);
}

/// Issue #2906: `semantic_search` reuses the `find_similar` k-NN path, so it
/// must be classified as a *ranked* tool — its ranked `results` are then
/// never dropped or reordered (never reach the counts-and-handles rung) to
/// meet a token budget, preserving find_similar parity.
#[test]
fn semantic_search_is_a_ranked_tool() {
    assert!(
        is_ranked_tool("semantic_search"),
        "semantic_search must be ranked-protected (find_similar parity)"
    );
    // Regression guard for the pre-existing ranked tools.
    assert!(is_ranked_tool("find_similar"));
    assert!(is_ranked_tool("hybrid_query"));
    // A non-ranked read tool stays non-ranked.
    assert!(!is_ranked_tool("list_nodes"));
}

/// T5: the byte cap holds for multibyte/unicode payloads, and truncation
/// never splits a UTF-8 char boundary (the result is valid UTF-8).
#[test]
fn t5_enforce_raw_cap_respects_utf8_boundaries() {
    let budget = budget_req(90, &[]);
    // Each 'é' / emoji is multibyte; a naive byte cut could split them.
    let s = "héllo wörld 🌍🌎🌏 ".repeat(50);
    let out = enforce_raw_cap(s, &budget).expect("truncates");
    assert!(out.len() <= 90, "byte cap holds: {} bytes", out.len());
    // Valid UTF-8 by construction (String), and re-checkable:
    assert!(std::str::from_utf8(out.as_bytes()).is_ok());
}

// ---- Issue #3583: priority_properties DoS bound ------------------------

/// The protected-key `HashSet` lookup path protects *exactly* the same keys
/// as the previous linear scan: a representative node with a mix of
/// protected and unprotected bulky properties keeps the protected ones in
/// full and elides the unprotected ones. Behavior-preserving evidence for
/// the O(1) rewrite.
#[test]
fn priority_hashset_protects_same_keys_as_linear_scan() {
    let node = json!({
        "id": 1,
        "label": "Doc",
        "properties": {
            "bio": "x".repeat(4000),      // protected → survives
            "notes": "y".repeat(4000),    // unprotected → elided
            "summary": "z".repeat(4000),  // protected → survives
            "extra": "w".repeat(4000),    // unprotected → elided
        }
    });
    let budget = budget_req(100_000, &["bio", "summary"]);
    let args = json!({});
    let elided = build_candidate(
        node,
        Rung::ElideProperties,
        &budget,
        "get_node",
        &args,
        100_000,
    );
    let props = &elided["properties"];
    // Protected keys retain their full value.
    assert_eq!(props["bio"].as_str().map(str::len), Some(4000));
    assert_eq!(props["summary"].as_str().map(str::len), Some(4000));
    // Unprotected bulky keys are elided descriptors, not the raw string.
    assert_eq!(props["notes"]["elided"], json!(true));
    assert_eq!(props["extra"]["elided"], json!(true));
}

/// The summarize rung keeps exactly the protected keys via the `HashSet`
/// path (plus the disclosure marker), dropping everything else — matching
/// the pre-rewrite linear-scan semantics.
#[test]
fn priority_hashset_summarize_keeps_only_protected() {
    let node = json!({
        "id": 7,
        "label": "Doc",
        "properties": {
            "bio": "x".repeat(4000),
            "notes": "y".repeat(4000),
            "keepme": "k".repeat(10),
        }
    });
    let budget = budget_req(500, &["keepme"]);
    let args = json!({});
    let shaped = build_candidate(node, Rung::Summaries, &budget, "get_node", &args, 500);
    let props = shaped["properties"].as_object().expect("properties object");
    assert!(props.contains_key("keepme"), "protected key survives");
    assert!(!props.contains_key("bio"), "unprotected key dropped");
    assert!(!props.contains_key("notes"), "unprotected key dropped");
    assert!(
        props.contains_key("_budget_omitted"),
        "summary discloses the omission"
    );
}

/// A `priority_properties` array at or below the cap parses successfully.
#[test]
fn parse_budget_accepts_priority_at_cap() {
    let items: Vec<Value> = (0..DEFAULT_MAX_PRIORITY_PROPERTIES)
        .map(|i| json!(format!("p{i}")))
        .collect();
    let args = json!({
        "max_response_tokens": 1000,
        "priority_properties": items,
    });
    let parsed = parse_budget(&args, DEFAULT_MAX_PRIORITY_PROPERTIES)
        .expect("at-cap array is accepted")
        .expect("budget present");
    assert_eq!(
        parsed.priority_properties.len(),
        DEFAULT_MAX_PRIORITY_PROPERTIES
    );
}

/// A `priority_properties` array over the cap is rejected with a structured
/// `INVALID_ARGUMENT` error naming the cap and the given length, before any
/// shaping work — the #3583 defense-in-depth bound.
#[test]
fn parse_budget_rejects_priority_over_cap() {
    let cap = 8usize;
    let items: Vec<Value> = (0..cap + 1).map(|i| json!(format!("p{i}"))).collect();
    let given = items.len();
    let args = json!({
        "max_response_tokens": 1000,
        "priority_properties": items,
    });
    let err = parse_budget(&args, cap).expect_err("over-cap array must be rejected");
    assert_eq!(err.code(), McpErrorCode::InvalidArgument);
    assert!(!err.is_retriable(), "caller-fault error is non-retriable");
    let json = err.to_json();
    assert_eq!(json["details"]["max_priority_properties"], json!(cap));
    assert_eq!(json["details"]["given"], json!(given));
    // The message names both the cap and the given length.
    assert!(err.message().contains(&cap.to_string()));
    assert!(err.message().contains(&given.to_string()));
    // Self-consistent: re-issuing under the cap succeeds.
    let ok_items: Vec<Value> = (0..cap).map(|i| json!(format!("p{i}"))).collect();
    let ok_args = json!({
        "max_response_tokens": 1000,
        "priority_properties": ok_items,
    });
    assert!(
        parse_budget(&ok_args, cap).is_ok(),
        "re-issuing under the cap must succeed"
    );
}

/// The cap is inert when `priority_properties` is absent or empty (the
/// common case): behavior is completely unchanged.
#[test]
fn parse_budget_cap_inert_without_priority() {
    let args = json!({ "max_response_tokens": 1000 });
    let parsed = parse_budget(&args, 1)
        .expect("no priority array")
        .expect("budget present");
    assert!(parsed.priority_properties.is_empty());
}
