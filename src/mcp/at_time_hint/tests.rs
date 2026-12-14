use crate::core::history::{EntityHistory, VersionInfo};
use crate::core::namespace::{Namespace, NamespaceScope};
use crate::core::temporal::{BiTemporalInterval, TimeRange, Timestamp};
use crate::core::{PropertyMap, VersionId};

use super::{EntityKind, REASON, RequestedTime, no_version_at_time};

fn version(n: u64, valid_from: i64, tx_from: i64) -> VersionInfo {
    VersionInfo {
        version_number: n,
        version_id: VersionId::new(n).expect("version id"),
        temporal: BiTemporalInterval::new(
            TimeRange::from(Timestamp::from(valid_from)),
            TimeRange::from(Timestamp::from(tx_from)),
        ),
        properties: PropertyMap::new(),
        label: "Person".to_string(),
        provenance: None,
    }
}

const REQUESTED: RequestedTime<'static> = RequestedTime {
    valid_time: "2024-01-15T00:00:00Z",
    transaction_time: "now",
};

fn fmt(ts: Timestamp) -> String {
    ts.wallclock().to_string()
}

#[test]
fn hint_reports_the_earliest_times_across_versions() {
    let history = EntityHistory {
        versions: vec![version(1, 300, 20), version(2, 100, 50)],
    };
    let err = no_version_at_time(
        EntityKind::Edge,
        7,
        &history,
        &NamespaceScope::All,
        REQUESTED,
        fmt,
    )
    .expect("hint");
    let json = err.to_json();
    assert_eq!(json["code"], "NOT_FOUND");
    assert_eq!(json["retriable"], false);
    let details = &json["details"];
    assert_eq!(details["edge_id"], 7);
    assert_eq!(details["reason"], REASON);
    assert_eq!(details["earliest_valid_from"], "100");
    assert_eq!(details["earliest_transaction_from"], "20");
    assert_eq!(details["history_tool"], "get_edge_history");
    let message = json["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("Edge 7 exists"), "{message}");
    assert!(message.contains("2024-01-15T00:00:00Z"), "{message}");
    assert!(message.contains("transaction time now"), "{message}");
}

#[test]
fn no_hint_without_history() {
    let history = EntityHistory { versions: vec![] };
    assert!(
        no_version_at_time(
            EntityKind::Node,
            1,
            &history,
            &NamespaceScope::All,
            REQUESTED,
            fmt
        )
        .is_none()
    );
}

#[test]
fn no_hint_outside_the_scope() {
    let history = EntityHistory {
        versions: vec![version(1, 100, 20)],
    };
    // The version carries no namespace key, so it is in `default`.
    let other = NamespaceScope::Single(Namespace::new("agent:x").expect("namespace"));
    assert!(no_version_at_time(EntityKind::Node, 1, &history, &other, REQUESTED, fmt).is_none());
    let default = NamespaceScope::default();
    assert!(no_version_at_time(EntityKind::Node, 1, &history, &default, REQUESTED, fmt).is_some());
}
