use super::*;
use crate::core::property::PropertyMapBuilder;
use crate::query::temporal_window::parse_boundary_micros;

fn t(rfc: &str) -> i64 {
    parse_boundary_micros(rfc).unwrap()
}

/// Build a timeline of `(valid_from_rfc, tier_int)` change-points, each with
/// an open (`i64::MAX`) valid interval — the common "never retracted" case.
fn timeline(points: &[(&str, i64)]) -> Timeline {
    let changes = points
        .iter()
        .map(|(vf, tier)| ChangePoint {
            valid_from: t(vf),
            valid_to: i64::MAX,
            properties: PropertyMapBuilder::new().insert("v", *tier).build(),
        })
        .collect();
    Timeline::from_changes(changes)
}

/// Build a timeline of `(valid_from_rfc, valid_to_rfc_or_none, tier_int)`
/// change-points, so a closed (retracted / deleted / gapped) valid interval
/// can be expressed. `None` for the end means open (`i64::MAX`).
fn timeline_closed(points: &[(&str, Option<&str>, i64)]) -> Timeline {
    let changes = points
        .iter()
        .map(|(vf, vt, tier)| ChangePoint {
            valid_from: t(vf),
            valid_to: vt.map_or(i64::MAX, t),
            properties: PropertyMapBuilder::new().insert("v", *tier).build(),
        })
        .collect();
    Timeline::from_changes(changes)
}

fn v_at(p: &Participant, idx: Option<usize>) -> Option<i64> {
    let i = idx?;
    match p.timeline.changes[i].properties.get("v") {
        Some(crate::core::property::PropertyValue::Int(n)) => Some(*n),
        _ => None,
    }
}

#[test]
fn sample_index_is_most_recent_at_or_before() {
    let tl = timeline(&[("2024-01-01", 1), ("2024-03-01", 2), ("2024-06-01", 3)]);
    // Before first change-point: absent.
    assert_eq!(tl.sample_index_at(t("2023-12-31")), None);
    // Exactly at a change-point: included (half-open start rule).
    assert_eq!(tl.sample_index_at(t("2024-03-01")), Some(1));
    // Between change-points: the earlier one holds.
    assert_eq!(tl.sample_index_at(t("2024-04-15")), Some(1));
    // After the last: the last holds forever.
    assert_eq!(tl.sample_index_at(t("2030-01-01")), Some(2));
}

#[test]
fn events_one_row_per_driver_change_point_in_range() {
    // Driver (order) has placements; customer tier changes independently.
    let driver = Participant::ungated(timeline(&[
        ("2024-02-01", 10),
        ("2024-05-01", 20),
        ("2024-09-01", 30),
    ]));
    let customer = Participant::ungated(timeline(&[
        ("2024-01-01", 1), // tier 1
        ("2024-06-01", 2), // upgraded to tier 2
    ]));
    let parts = vec![driver, customer];
    let rows = align_events(&parts, 0, t("2024-01-01"), t("2025-01-01")).unwrap();
    // 3 driver events.
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0].coordinate,
        AlignCoordinate::Instant(t("2024-02-01"))
    );
    assert_eq!(
        rows[1].coordinate,
        AlignCoordinate::Instant(t("2024-05-01"))
    );
    assert_eq!(
        rows[2].coordinate,
        AlignCoordinate::Instant(t("2024-09-01"))
    );
    // Customer tier AT each order instant:
    //  2024-02-01 -> tier 1 (before upgrade)
    //  2024-05-01 -> tier 1 (still before upgrade on 2024-06-01)
    //  2024-09-01 -> tier 2 (after upgrade)
    assert_eq!(v_at(&parts[1], rows[0].sample_index[1]), Some(1));
    assert_eq!(v_at(&parts[1], rows[1].sample_index[1]), Some(1));
    assert_eq!(v_at(&parts[1], rows[2].sample_index[1]), Some(2));
}

#[test]
fn events_participant_absent_before_it_existed_is_null() {
    // Order placed before the customer record existed -> customer absent.
    let driver = Participant::ungated(timeline(&[("2024-01-05", 10)]));
    let customer = Participant::ungated(timeline(&[("2024-02-01", 1)]));
    let parts = vec![driver, customer];
    let rows = align_events(&parts, 0, t("2024-01-01"), t("2024-12-01")).unwrap();
    assert_eq!(rows.len(), 1);
    // Driver present at its own event; customer absent (None).
    assert!(rows[0].sample_index[0].is_some());
    assert_eq!(rows[0].sample_index[1], None);
}

#[test]
fn events_range_boundaries_half_open() {
    // Change-points exactly at `from` (included) and exactly at `to` (excluded).
    let driver = Participant::ungated(timeline(&[
        ("2024-01-01", 1), // == from  -> included
        ("2024-06-01", 2), // interior -> included
        ("2025-01-01", 3), // == to    -> excluded
    ]));
    let parts = vec![driver];
    let rows = align_events(&parts, 0, t("2024-01-01"), t("2025-01-01")).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].coordinate,
        AlignCoordinate::Instant(t("2024-01-01"))
    );
    assert_eq!(
        rows[1].coordinate,
        AlignCoordinate::Instant(t("2024-06-01"))
    );
}

#[test]
fn events_edge_gate_absent_when_edge_not_valid() {
    // Customer reached via an edge valid only [2024-03-01, 2024-08-01).
    let driver = Participant::ungated(timeline(&[
        ("2024-02-01", 10), // edge not yet valid -> customer absent
        ("2024-05-01", 20), // edge valid          -> customer present
        ("2024-09-01", 30), // edge expired        -> customer absent
    ]));
    let customer = Participant {
        timeline: timeline(&[("2024-01-01", 7)]),
        gate: Some(PresenceIntervals {
            intervals: vec![(t("2024-03-01"), t("2024-08-01"))],
        }),
    };
    let parts = vec![driver, customer];
    let rows = align_events(&parts, 0, t("2024-01-01"), t("2025-01-01")).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].sample_index[1], None); // edge not valid yet
    assert!(rows[1].sample_index[1].is_some()); // edge valid
    assert_eq!(rows[2].sample_index[1], None); // edge expired
}

#[test]
fn overlap_piecewise_intersection_of_two_timelines() {
    // A: [Jan..Apr)=a1, [Apr..)=a2 ; B: [Feb..)=b1
    let a = Participant::ungated(timeline(&[("2024-01-01", 1), ("2024-04-01", 2)]));
    let b = Participant::ungated(timeline(&[("2024-02-01", 10)]));
    let parts = vec![a, b];
    let rows = align_overlap(&parts, t("2024-01-01"), t("2024-06-01")).unwrap();
    // Boundaries in range: from=Jan01, Feb01 (B), Apr01 (A). Sub-intervals:
    //  [Jan01,Feb01) -> B absent -> DROPPED
    //  [Feb01,Apr01) -> a1 & b1  -> kept
    //  [Apr01,Jun01) -> a2 & b1  -> kept
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].coordinate,
        AlignCoordinate::Interval {
            from: t("2024-02-01"),
            to: t("2024-04-01")
        }
    );
    assert_eq!(v_at(&parts[0], rows[0].sample_index[0]), Some(1));
    assert_eq!(v_at(&parts[1], rows[0].sample_index[1]), Some(10));
    assert_eq!(
        rows[1].coordinate,
        AlignCoordinate::Interval {
            from: t("2024-04-01"),
            to: t("2024-06-01")
        }
    );
    assert_eq!(v_at(&parts[0], rows[1].sample_index[0]), Some(2));
}

#[test]
fn overlap_empty_when_no_co_hold_gap() {
    // A present only early, B present only late: no overlap at all.
    let a = Participant::ungated(timeline(&[("2024-01-01", 1)]));
    let mut a_gated = a;
    a_gated.gate = Some(PresenceIntervals {
        intervals: vec![(t("2024-01-01"), t("2024-03-01"))],
    });
    let b = Participant {
        timeline: timeline(&[("2024-05-01", 2)]),
        gate: None,
    };
    let parts = vec![a_gated, b];
    let rows = align_overlap(&parts, t("2024-01-01"), t("2024-12-01")).unwrap();
    assert!(rows.is_empty());
}

#[test]
fn overlap_edge_appears_and_disappears_mid_range() {
    // Product price + supplier rating co-held only while the SUPPLIES edge
    // is valid [Mar..Aug).
    let product = Participant::ungated(timeline(&[("2024-01-01", 100)]));
    let supplier = Participant {
        timeline: timeline(&[("2024-01-01", 5)]),
        gate: Some(PresenceIntervals {
            intervals: vec![(t("2024-03-01"), t("2024-08-01"))],
        }),
    };
    let parts = vec![product, supplier];
    let rows = align_overlap(&parts, t("2024-01-01"), t("2024-12-01")).unwrap();
    // Only one co-hold sub-interval: exactly the edge's validity window.
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].coordinate,
        AlignCoordinate::Interval {
            from: t("2024-03-01"),
            to: t("2024-08-01")
        }
    );
}

#[test]
fn overlap_adjacent_versions_tile_without_gap_or_overlap() {
    let a = Participant::ungated(timeline(&[
        ("2024-01-01", 1),
        ("2024-02-01", 2),
        ("2024-03-01", 3),
    ]));
    let parts = vec![a];
    let rows = align_overlap(&parts, t("2024-01-01"), t("2024-04-01")).unwrap();
    assert_eq!(rows.len(), 3);
    // Contiguous: each end == next start, union == [from,to).
    assert_eq!(
        rows[0].coordinate,
        AlignCoordinate::Interval {
            from: t("2024-01-01"),
            to: t("2024-02-01")
        }
    );
    assert_eq!(
        rows[2].coordinate,
        AlignCoordinate::Interval {
            from: t("2024-03-01"),
            to: t("2024-04-01")
        }
    );
}

#[test]
fn errors_empty_range_and_no_participants_and_driver_oob() {
    let p = Participant::ungated(timeline(&[("2024-01-01", 1)]));
    let one = std::slice::from_ref(&p);
    assert_eq!(
        align_events(one, 0, t("2024-02-01"), t("2024-01-01")),
        Err(AlignError::EmptyRange)
    );
    assert_eq!(
        align_events(&[], 0, t("2024-01-01"), t("2024-02-01")),
        Err(AlignError::NoParticipants)
    );
    assert_eq!(
        align_events(one, 5, t("2024-01-01"), t("2024-02-01")),
        Err(AlignError::DriverOutOfRange)
    );
    assert_eq!(
        align_overlap(&[], t("2024-01-01"), t("2024-02-01")),
        Err(AlignError::NoParticipants)
    );
}

#[test]
fn events_same_valid_from_deduplicated_to_one_instant() {
    // Two driver change-points share a valid_from (a same-instant
    // correction already resolved) -> one event instant.
    let driver = Participant::ungated(Timeline {
        changes: vec![
            ChangePoint {
                valid_from: t("2024-03-01"),
                valid_to: i64::MAX,
                properties: PropertyMapBuilder::new().insert("v", 1).build(),
            },
            ChangePoint {
                valid_from: t("2024-03-01"),
                valid_to: i64::MAX,
                properties: PropertyMapBuilder::new().insert("v", 2).build(),
            },
        ],
    });
    let rows = align_events(&[driver], 0, t("2024-01-01"), t("2024-12-01")).unwrap();
    assert_eq!(rows.len(), 1);
}

#[test]
fn sample_index_absent_at_or_after_closed_valid_to() {
    // A single closed change-point: present in [Jan, Mar), absent from Mar.
    let tl = timeline_closed(&[("2024-01-01", Some("2024-03-01"), 1)]);
    assert_eq!(tl.sample_index_at(t("2023-12-31")), None); // before it existed
    assert_eq!(tl.sample_index_at(t("2024-01-01")), Some(0)); // at valid_from
    assert_eq!(tl.sample_index_at(t("2024-02-15")), Some(0)); // interior
    assert_eq!(tl.sample_index_at(t("2024-03-01")), None); // exactly valid_to (excluded)
    assert_eq!(tl.sample_index_at(t("2024-06-01")), None); // after retraction
}

#[test]
fn sample_index_absent_across_a_valid_time_gap() {
    // Present [Jan, Mar), gap [Mar, Jun), present again [Jun, ..).
    let tl = timeline_closed(&[
        ("2024-01-01", Some("2024-03-01"), 1),
        ("2024-06-01", None, 2),
    ]);
    assert_eq!(v_at_tl(&tl, tl.sample_index_at(t("2024-02-01"))), Some(1)); // first interval
    assert_eq!(tl.sample_index_at(t("2024-04-15")), None); // in the gap -> absent
    assert_eq!(v_at_tl(&tl, tl.sample_index_at(t("2024-07-01"))), Some(2)); // re-established
}

#[test]
fn events_participant_nulled_after_retraction() {
    // Driver has an event before AND after the participant is retracted at
    // Jun; the participant's column is null at the post-retraction event.
    let driver = Participant::ungated(timeline(&[("2024-03-01", 10), ("2024-09-01", 20)]));
    let participant =
        Participant::ungated(timeline_closed(&[("2024-01-01", Some("2024-06-01"), 7)]));
    let parts = vec![driver, participant];
    let rows = align_events(&parts, 0, t("2024-01-01"), t("2025-01-01")).unwrap();
    assert_eq!(rows.len(), 2);
    // Mar event: participant still present (before Jun retraction).
    assert_eq!(v_at(&parts[1], rows[0].sample_index[1]), Some(7));
    // Sep event: participant retracted -> absent (None -> null column).
    assert_eq!(rows[1].sample_index[1], None);
}

#[test]
fn overlap_co_hold_ends_at_participant_retraction() {
    // Product held all range; supplier retracted at Jun -> the co-hold
    // sub-interval must END at Jun, not run to the range end.
    let product = Participant::ungated(timeline(&[("2024-01-01", 100)]));
    let supplier = Participant::ungated(timeline_closed(&[("2024-01-01", Some("2024-06-01"), 5)]));
    let parts = vec![product, supplier];
    let rows = align_overlap(&parts, t("2024-01-01"), t("2024-12-01")).unwrap();
    // Exactly one co-hold sub-interval: [Jan, Jun); [Jun, Dec) is dropped
    // because the supplier is absent after its retraction.
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].coordinate,
        AlignCoordinate::Interval {
            from: t("2024-01-01"),
            to: t("2024-06-01")
        }
    );
    assert_eq!(v_at(&parts[0], rows[0].sample_index[0]), Some(100));
    assert_eq!(v_at(&parts[1], rows[0].sample_index[1]), Some(5));
}

#[test]
fn errors_zero_width_range_is_empty_range_both_modes() {
    // from == to: an exact zero-width range is empty for both modes.
    let p = Participant::ungated(timeline(&[("2024-01-01", 1)]));
    let one = std::slice::from_ref(&p);
    assert_eq!(
        align_events(one, 0, t("2024-01-01"), t("2024-01-01")),
        Err(AlignError::EmptyRange)
    );
    assert_eq!(
        align_overlap(one, t("2024-01-01"), t("2024-01-01")),
        Err(AlignError::EmptyRange)
    );
}

#[test]
fn errors_overlap_inverted_range_is_empty_range() {
    // to < from: an inverted range is empty for overlap mode too (events
    // is already covered in `errors_empty_range_and_no_participants_...`).
    let p = Participant::ungated(timeline(&[("2024-01-01", 1)]));
    let one = std::slice::from_ref(&p);
    assert_eq!(
        align_overlap(one, t("2024-02-01"), t("2024-01-01")),
        Err(AlignError::EmptyRange)
    );
}

#[test]
fn errors_too_many_instants_both_modes_and_maps_to_invalid_parameter() {
    use crate::core::error::{Error, QueryError};
    // Build a driver/participant with > MAX_ALIGN_INSTANTS distinct
    // change-points (one microsecond apart) so both modes trip the cap.
    let changes: Vec<ChangePoint> = (0..=(MAX_ALIGN_INSTANTS as i64 + 1))
        .map(|i| ChangePoint {
            valid_from: i,
            valid_to: i64::MAX,
            properties: PropertyMapBuilder::new().insert("v", i).build(),
        })
        .collect();
    let p = Participant::ungated(Timeline::from_changes(changes));
    let one = std::slice::from_ref(&p);
    let from = 0;
    let to = MAX_ALIGN_INSTANTS as i64 + 5;
    assert_eq!(
        align_events(one, 0, from, to),
        Err(AlignError::TooManyInstants(MAX_ALIGN_INSTANTS + 1))
    );
    assert!(matches!(
        align_overlap(one, from, to),
        Err(AlignError::TooManyInstants(_))
    ));
    // The cap surfaces as a structured InvalidParameter, not a Debug dump.
    let mapped = align_error_to_query_error(AlignError::TooManyInstants(MAX_ALIGN_INSTANTS + 1));
    match mapped {
        Error::Query(QueryError::InvalidParameter { reason, .. }) => {
            assert!(
                reason.contains(&MAX_ALIGN_INSTANTS.to_string()),
                "reason should name the limit, got: {reason}"
            );
            assert!(
                !reason.contains("TooManyInstants"),
                "reason should be a human sentence, not a Debug dump: {reason}"
            );
        }
        other => panic!("expected InvalidParameter, got {other:?}"),
    }
}

/// Read the `v` int at a raw timeline index (for closed-timeline tests).
fn v_at_tl(tl: &Timeline, idx: Option<usize>) -> Option<i64> {
    let i = idx?;
    match tl.changes[i].properties.get("v") {
        Some(crate::core::property::PropertyValue::Int(n)) => Some(*n),
        _ => None,
    }
}
