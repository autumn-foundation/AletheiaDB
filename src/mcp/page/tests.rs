//! A row printed from its type must match the same row printed as a `Value`.

use std::collections::HashMap;

use proptest::prelude::*;
use serde::Serialize;
use serde_json::{Value, json};

use super::super::tools::{
    EdgeResponse, HybridQueryResult, NodeResponse, SimilarityResult, TemporalBounds,
    TraversalResult,
};
use super::{ChangeRow, PageBody, ScopedTraversalResult, VersionRow};
use crate::core::changefeed::{ChangeType, EntityKind};
use crate::core::namespace::Namespace;
use crate::core::provenance::Provenance;
use crate::core::temporal::{
    BiTemporalInterval, MAX_VALID_TIMESTAMP, TIMESTAMP_MAX, TimeRange, Timestamp, time,
};
use crate::core::{ChangeRecord, PropertyMap, VersionId};
use crate::query::VersionInfo;

/// Whether `serde_json` keeps insertion order. A dependency of the KMS
/// feature turns that on, and then the key order is not comparable.
fn insertion_ordered() -> bool {
    json!({"b": 0, "a": 0}).to_string().starts_with("{\"b\"")
}

/// Assert that `rows` print the same directly and through a `Value`.
fn assert_same_text<T: Serialize>(key: &'static str, rows: &[T]) {
    assert_text_of(
        key,
        rows,
        serde_json::to_value(rows).expect("rows to value"),
    );
}

/// Assert that `rows` print as the `Value` `expected_rows` does.
fn assert_text_of<T: Serialize + ?Sized>(key: &'static str, rows: &T, expected_rows: Value) {
    // Fields that sort before and after every row key.
    let fields = json!({"count": 3, "has_more": true, "zone": 7});
    let mut expected = fields.clone();
    expected[key] = expected_rows;

    let actual = serde_json::to_string_pretty(&PageBody::new(fields, key, rows)).expect("page");
    if insertion_ordered() {
        let parsed: Value = serde_json::from_str(&actual).expect("page is JSON");
        let expected: Value =
            serde_json::from_str(&expected.to_string()).expect("expected is JSON");
        assert_eq!(parsed, expected);
    } else {
        assert_eq!(
            actual,
            serde_json::to_string_pretty(&expected).expect("expected")
        );
    }
}

fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<f64>().prop_map(Value::from),
        ".*".prop_map(Value::from),
    ];
    leaf.prop_recursive(2, 12, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::from),
            prop::collection::hash_map(".*", inner, 0..4).prop_map(|map| json!(map)),
        ]
    })
}

fn provenance() -> impl Strategy<Value = Provenance> {
    (".*", 0.0..=1.0, ".*", ".*").prop_map(|(source, confidence, note, correlation_id)| {
        Provenance::builder()
            .source(source)
            .confidence(confidence)
            .note(note)
            .correlation_id(correlation_id)
            .build()
            .expect("confidence is in range")
    })
}

fn temporal() -> impl Strategy<Value = TemporalBounds> {
    (
        any::<bool>(),
        ".*",
        prop::option::of(".*"),
        ".*",
        prop::option::of(".*"),
    )
        .prop_map(
            |(is_current, transaction_from, transaction_to, valid_from, valid_to)| TemporalBounds {
                is_current,
                transaction_from,
                transaction_to,
                valid_from,
                valid_to,
            },
        )
}

prop_compose! {
    fn node()(
        id in any::<u64>(),
        label in ".*",
        namespace in prop::option::of(".*"),
        properties in prop::collection::hash_map(".*", json_value(), 0..6),
        provenance in prop::option::of(provenance()),
        temporal in prop::option::of(temporal()),
        version_id in prop::option::of(any::<u64>()),
    ) -> NodeResponse {
        NodeResponse { id, label, namespace, properties, provenance, temporal, version_id }
    }
}

fn timestamp() -> impl Strategy<Value = Timestamp> {
    prop_oneof![
        4 => (0..4_102_444_800_000_000_i64).prop_map(Timestamp::from),
        // Outside the calendar range.
        1 => Just(Timestamp::from(MAX_VALID_TIMESTAMP)),
    ]
}

/// Open, closed and empty ranges.
fn time_range() -> impl Strategy<Value = TimeRange> {
    (timestamp(), timestamp(), any::<bool>()).prop_map(|(a, b, open)| {
        let end = if open { TIMESTAMP_MAX } else { a.max(b) };
        TimeRange::between(a.min(b), end).expect("ordered range")
    })
}

prop_compose! {
    fn change()(
        entity_id in any::<u64>(),
        version_id in any::<u64>(),
        is_node in any::<bool>(),
        change_type in prop::sample::select(vec![
            ChangeType::Created, ChangeType::Modified, ChangeType::Deleted,
        ]),
        label in ".*",
        transaction_time_range in time_range(),
        valid_time_range in time_range(),
        namespace in "[a-z]{1,8}".prop_filter("`all` is reserved", |name| name != "all"),
    ) -> ChangeRecord {
        ChangeRecord {
            entity_id,
            version_id,
            kind: if is_node { EntityKind::Node } else { EntityKind::Edge },
            change_type,
            label,
            transaction_time_range,
            valid_time_range,
            namespace: Namespace::new(namespace).expect("valid namespace"),
        }
    }
}

prop_compose! {
    fn version()(
        version_number in any::<u64>(),
        version_id in 0..1_000_000_u64,
        valid_time in time_range(),
        transaction_time in time_range(),
        label in ".*",
        provenance in prop::option::of(provenance()),
    ) -> VersionInfo {
        VersionInfo {
            version_number,
            version_id: VersionId::new(version_id).expect("valid id"),
            temporal: BiTemporalInterval::new(valid_time, transaction_time),
            properties: PropertyMap::new(),
            label,
            provenance,
        }
    }
}

/// The object that `list_changes` documents for a change.
fn change_value(record: &ChangeRecord) -> Value {
    let range = |range: &TimeRange| {
        json!({
            "start": time::to_iso8601(range.start()),
            "end": time::to_iso8601(range.end()),
        })
    };
    json!({
        "entity_id": record.entity_id,
        "version_id": record.version_id,
        "kind": record.kind.as_str(),
        "change_type": record.change_type.as_str(),
        "label": record.label,
        "namespace": record.namespace.as_str(),
        "transaction_time": time::to_iso8601(record.transaction_time()),
        "transaction_time_range": range(&record.transaction_time_range),
        "valid_time_range": range(&record.valid_time_range),
    })
}

/// The object that the history tools document for a version.
fn version_value(info: &VersionInfo, properties: &HashMap<String, Value>) -> Value {
    let end = |end: Timestamp| (end != TIMESTAMP_MAX).then(|| end.wallclock().to_string());
    let valid_time = info.temporal.valid_time();
    let transaction_time = info.temporal.transaction_time();
    let mut value = json!({
        "version_number": info.version_number,
        "version_id": info.version_id.as_u64(),
        "valid_from": valid_time.start().wallclock().to_string(),
        "valid_to": end(valid_time.end()),
        "transaction_from": transaction_time.start().wallclock().to_string(),
        "transaction_to": end(transaction_time.end()),
        "properties": properties,
        "label": info.label,
    });
    if let Some(provenance) = &info.provenance {
        value["provenance"] = json!(provenance);
    }
    value
}

fn edge_from(node: NodeResponse, source_id: u64, target_id: u64) -> EdgeResponse {
    EdgeResponse {
        id: node.id,
        label: node.label,
        namespace: node.namespace,
        properties: node.properties,
        provenance: node.provenance,
        source_id,
        target_id,
        temporal: node.temporal,
        version_id: node.version_id,
    }
}

proptest! {
    #[test]
    fn rows_print_like_their_value(
        nodes in prop::collection::vec(node(), 0..4),
        score in any::<f32>(),
        path in prop::collection::vec(any::<u64>(), 0..4),
        breakdown in prop::option::of(json_value()),
        timestamp in prop::option::of(".*"),
    ) {
        assert_same_text("nodes", &nodes);
        for node in nodes {
            assert_same_text("edges", &[edge_from(node.clone(), node.id, 3)]);
            assert_same_text("results", &[ScopedTraversalResult { node: node.clone() }]);
            assert_same_text("results", &[TraversalResult {
                depth: path.len(),
                node: node.clone(),
                path: path.clone(),
            }]);
            assert_same_text("results", &[SimilarityResult {
                node: node.clone(),
                score,
                score_breakdown: breakdown.clone(),
            }]);
            assert_same_text("results", &[HybridQueryResult {
                node,
                score_breakdown: breakdown.clone(),
                similarity_score: (!path.is_empty()).then_some(score),
                timestamp: timestamp.clone(),
                traversal_path: Some(path.clone()),
            }]);
        }
    }

    #[test]
    fn changes_print_like_their_value(changes in prop::collection::vec(change(), 0..4)) {
        let rows: Vec<ChangeRow<'_>> = changes.iter().map(ChangeRow::from).collect();
        assert_text_of("changes", &rows, changes.iter().map(change_value).collect());
    }

    #[test]
    fn versions_print_like_their_value(
        versions in prop::collection::vec(
            (version(), prop::collection::hash_map(".*", json_value(), 0..6)),
            0..4,
        ),
    ) {
        let rows: Vec<VersionRow<'_>> = versions
            .iter()
            .map(|(info, properties)| VersionRow::new(info, properties.clone()))
            .collect();
        let expected = versions
            .iter()
            .map(|(info, properties)| version_value(info, properties))
            .collect();
        assert_text_of("versions", &rows, expected);
    }

    #[test]
    fn one_entity_prints_like_its_value(node in node()) {
        assert_text_of("node", &node, json!(node));
    }
}

#[test]
fn scores_keep_the_digits_of_an_f64() {
    let node = NodeResponse {
        id: 1,
        label: "Doc".to_string(),
        namespace: None,
        properties: HashMap::new(),
        provenance: None,
        temporal: None,
        version_id: None,
    };
    let row = SimilarityResult {
        node,
        score: 0.9,
        score_breakdown: None,
    };
    let text = serde_json::to_string(&row).expect("row");
    assert!(text.contains("\"score\":0.8999999761581421"), "{text}");
}

#[test]
fn rows_replace_a_field_with_their_key() {
    let body = PageBody::new(json!({"nodes": "stale", "count": 1}), "nodes", &[5]);
    assert_eq!(
        serde_json::to_value(&body).expect("page"),
        json!({"nodes": [5], "count": 1})
    );
}

#[test]
fn fields_that_are_not_an_object_count_as_empty() {
    let body = PageBody::new(json!(3), "nodes", &[5]);
    assert_eq!(
        serde_json::to_value(&body).expect("page"),
        json!({"nodes": [5]})
    );
}
