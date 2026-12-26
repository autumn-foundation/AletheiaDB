use super::*;

/// A page whose handler reported no row positions.
fn source<'a>(tool: &'a str, args: &'a Value) -> PageSource<'a> {
    PageSource {
        tool,
        args,
        rows: PageRows::Contiguous,
        read: ReadPoints::Current,
    }
}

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
        node,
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
    let items: Vec<Value> = (0..=cap).map(|i| json!(format!("p{i}"))).collect();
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

/// Build a candidate response value at `rung`, with the disclosed `budget`
/// metadata block attached.
fn build_candidate(
    mut value: Value,
    rung: Rung,
    budget: &BudgetRequest,
    tool: &str,
    args: &Value,
    cap: u64,
) -> Value {
    let page = source(tool, args);
    let ctx = derive_ctx(&value, &page);
    // Build the protected-key lookup once per candidate (Issue #3583): the elide
    // and summarize rungs consult it per-property-per-entity, so an O(1)
    // `HashSet` lookup replaces the previous O(len(priority_properties)) linear
    // scan and keeps shaping cost independent of the array length.
    let priority: HashSet<&str> = budget
        .priority_properties
        .iter()
        .map(String::as_str)
        .collect();
    let mut sections: Vec<Value> = Vec::new();
    match rung {
        Rung::Full => {}
        Rung::ElideProperties => {
            let n = elide_bulky_properties(&mut value, &priority, &ctx);
            if n > 0 {
                sections.push(json!({
                    "section": "properties",
                    "rung": "elided_properties",
                    "elided_values": n,
                }));
            }
        }
        Rung::Summaries => {
            let n = summarize_entities(&mut value, &priority, &ctx);
            if n > 0 {
                sections.push(json!({
                    "section": "properties",
                    "rung": "entity_summaries",
                }));
            }
        }
        Rung::CountsAndHandles => {
            // First reduce every entity to its summary, then truncate arrays.
            summarize_entities(&mut value, &priority, &ctx);
            let mut sections_so_far = vec![json!({
                "section": "properties",
                "rung": "entity_summaries",
            })];
            // Truncation measures the fully-assembled candidate (object plus the
            // budget/disclosure block) against `cap`, so the finalized response
            // is guaranteed to fit even though the budget block is appended
            // afterward (Issue #3353 F4).
            let truncations = truncate_arrays_to_fit(
                &mut value,
                &source(tool, args),
                cap,
                budget,
                &sections_so_far,
            );
            sections_so_far.extend(truncations);
            sections = sections_so_far;
        }
    }

    attach_budget_block(&mut value, rung, budget, cap, sections);
    value
}

/// The ladder as first specified (Issue #3353): every rung is built from a
/// fresh copy of the handler's response and measured on its own. The shaper
/// may reach the same answer by a cheaper route, but it must return exactly
/// what this returns, value for value and error for error.
fn reference_shape_response(
    value: Value,
    budget: &BudgetRequest,
    tool: &str,
    args: &Value,
) -> Result<Value, McpError> {
    let ladder: &[Rung] = if is_ranked_tool(tool) {
        &[Rung::Full, Rung::ElideProperties, Rung::Summaries]
    } else {
        &[
            Rung::Full,
            Rung::ElideProperties,
            Rung::Summaries,
            Rung::CountsAndHandles,
        ]
    };
    let cap = budget.effective_bytes();
    for &rung in ladder {
        let candidate = build_candidate(value.clone(), rung, budget, tool, args, cap);
        if measured_bytes(&candidate) as u64 <= cap {
            return Ok(candidate);
        }
    }
    let minimal_rung = ladder[ladder.len() - 1];
    let minimal_bytes = |request: &BudgetRequest| {
        let cap = request.effective_bytes;
        let candidate = build_candidate(value.clone(), minimal_rung, request, tool, args, cap);
        measured_bytes(&candidate) as u64
    };
    let mut min_tokens = minimal_bytes(budget).div_ceil(BYTES_PER_TOKEN);
    for _ in 0..8 {
        let probe_cap = min_tokens.saturating_mul(BYTES_PER_TOKEN);
        let overflow = reissue_requests(min_tokens, &budget.priority_properties)
            .iter()
            .map(&minimal_bytes)
            .find(|&bytes| bytes > probe_cap);
        match overflow {
            Some(bytes) => min_tokens = bytes.div_ceil(BYTES_PER_TOKEN),
            None => break,
        }
    }
    let report_bytes = min_tokens.saturating_mul(BYTES_PER_TOKEN) as usize;
    Err(too_small_error(report_bytes, budget))
}

mod ladder_equivalence {
    use super::*;
    use proptest::prelude::*;

    const PROP_KEYS: [&str; 5] = ["name", "bio", "age", "tags", "nested"];
    const TOOLS: [&str; 6] = [
        "list_nodes",
        "traverse",
        "query",
        "get_node_history",
        "find_similar",
        "get_node",
    ];

    /// A property value: small scalars, strings either side of the bulky
    /// threshold, arrays, and (at depth 0) an embedded entity so nested
    /// shaping is exercised too.
    fn prop_value(depth: u32) -> BoxedStrategy<Value> {
        let leaf = prop_oneof![
            any::<i64>().prop_map(Value::from),
            any::<bool>().prop_map(Value::from),
            (0usize..400).prop_map(|n| Value::from("x".repeat(n))),
            prop::collection::vec(0u32..1000, 0..60).prop_map(|v| json!(v)),
        ];
        if depth == 0 {
            prop_oneof![4 => leaf, 1 => entity(1)].boxed()
        } else {
            leaf.boxed()
        }
    }

    fn props(depth: u32) -> BoxedStrategy<Map<String, Value>> {
        prop::collection::vec((0usize..PROP_KEYS.len(), prop_value(depth)), 0..5)
            .prop_map(|kvs| {
                kvs.into_iter()
                    .map(|(k, v)| (PROP_KEYS[k].to_string(), v))
                    .collect()
            })
            .boxed()
    }

    fn entity(depth: u32) -> BoxedStrategy<Value> {
        (0u64..10_000, any::<bool>(), props(depth))
            .prop_map(|(id, is_edge, props)| {
                let mut m = Map::new();
                m.insert("id".into(), json!(id));
                m.insert("label".into(), json!("Person"));
                if is_edge {
                    m.insert("source_id".into(), json!(id + 1));
                    m.insert("target_id".into(), json!(id + 2));
                }
                m.insert("properties".into(), Value::Object(props));
                Value::Object(m)
            })
            .boxed()
    }

    fn history_version() -> impl Strategy<Value = Value> {
        (0u64..100, props(1)).prop_map(|(v, props)| {
            json!({
                "version_id": v,
                "valid_from": v * 10,
                "transaction_from": v * 10 + 1,
                "properties": Value::Object(props),
            })
        })
    }

    /// A handler response shaped like the budgetable read tools emit: an
    /// entity array with its count/pagination siblings, sometimes a history
    /// wrapper, sometimes a second array, sometimes a stray `budget` key.
    fn response() -> impl Strategy<Value = Value> {
        (
            prop::collection::vec(entity(0), 0..24),
            prop::collection::vec(entity(0), 0..6),
            prop::collection::vec(history_version(), 0..6),
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
            0u64..50,
        )
            .prop_map(
                |(nodes, edges, versions, paged, stray_budget, has_edges, offset)| {
                    let mut m = Map::new();
                    m.insert("count".into(), json!(nodes.len()));
                    m.insert("nodes".into(), Value::Array(nodes));
                    if has_edges {
                        m.insert("edges".into(), Value::Array(edges));
                    }
                    if !versions.is_empty() {
                        m.insert("node_id".into(), json!(7));
                        m.insert("versions".into(), Value::Array(versions));
                    }
                    if paged {
                        m.insert("offset".into(), json!(offset));
                        m.insert("has_more".into(), json!(false));
                        m.insert("truncated".into(), json!(false));
                    }
                    if stray_budget {
                        m.insert("budget".into(), json!({"from": "handler"}));
                    }
                    Value::Object(m)
                },
            )
    }

    fn outcome(r: Result<Value, McpError>) -> Result<Value, String> {
        r.map_err(|e| format!("{e:?}"))
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// Whatever route `shape_response` takes through the ladder, it
        /// returns what rebuilding every rung from scratch returns.
        #[test]
        fn shape_response_matches_the_rebuild_every_rung_reference(
            value in response(),
            tool in 0usize..TOOLS.len(),
            priority in prop::collection::vec(0usize..PROP_KEYS.len(), 0..3),
            cap in prop_oneof![64u64..1_000, 1_000u64..8_000, 8_000u64..60_000],
            offset in prop::option::of(0u64..100),
        ) {
            let tool = TOOLS[tool];
            let priority: Vec<&str> = priority.into_iter().map(|i| PROP_KEYS[i]).collect();
            let budget = budget_req(cap, &priority);
            let args = match offset {
                Some(o) => json!({"offset": o, "max_response_bytes": cap}),
                None => json!({"max_response_bytes": cap}),
            };
            let expected = outcome(reference_shape_response(value.clone(), &budget, tool, &args));
            let actual = outcome(shape_response(value, &budget, &source(tool, &args)));
            prop_assert_eq!(actual, expected);
        }

        /// The minimum viable budget is a promise (Issue #4093): the same
        /// request re-issued at the reported tokens, bytes, or both succeeds.
        #[test]
        fn reissue_at_the_reported_minimum_succeeds(
            value in response(),
            tool in 0usize..TOOLS.len(),
            priority in prop::collection::vec(0usize..PROP_KEYS.len(), 0..3),
            (tokens, bytes) in prop_oneof![
                (1u64..400).prop_map(|t| (Some(t), None)),
                (1u64..1_600).prop_map(|b| (None, Some(b))),
                (1u64..400, 1u64..1_600).prop_map(|(t, b)| (Some(t), Some(b))),
            ],
        ) {
            let tool = TOOLS[tool];
            let priority: Vec<&str> = priority.into_iter().map(|i| PROP_KEYS[i]).collect();
            let shape = |tokens: Option<u64>, bytes: Option<u64>| {
                let args = json!({
                    "max_response_tokens": tokens,
                    "max_response_bytes": bytes,
                    "priority_properties": priority,
                });
                let budget = parse_budget(&args, DEFAULT_MAX_PRIORITY_PROPERTIES)
                    .expect("valid budget")
                    .expect("budget present");
                shape_response(value.clone(), &budget, &source(tool, &args))
            };
            if let Err(err) = shape(tokens, bytes) {
                let error = err.to_json();
                let details = &error["details"];
                let min_tokens = details["min_viable_tokens"].as_u64();
                let min_bytes = details["min_viable_bytes"].as_u64();
                prop_assert!(min_tokens.is_some() && min_bytes.is_some());
                for (t, b) in [(min_tokens, None), (None, min_bytes), (min_tokens, min_bytes)] {
                    let retry = shape(t, b);
                    prop_assert!(retry.is_ok(), "tokens={t:?} bytes={b:?}: {retry:?}");
                }
            }
        }
    }
}
