use serde_json::json;

use super::*;
use crate::core::hlc::HybridTimestamp;

fn at(wallclock: i64, logical: u32) -> Timestamp {
    HybridTimestamp::new_unchecked(wallclock, logical)
}

#[test]
fn a_point_rounds_up_to_whole_microseconds() {
    let point = ReadPoint::new((at(1_000_000, 0), at(1_000_000, 3)));
    assert_eq!(point.valid_time, "1970-01-01T00:00:01.000000Z");
    assert_eq!(point.transaction_time, "1970-01-01T00:00:01.000001Z");
}

#[test]
fn points_come_off_a_result_and_leave_other_metadata() {
    let mut result = CallToolResult::success(Vec::new());
    assert_eq!(ReadPoints::take_from(&mut result), ReadPoints::Current);

    ReadPoints::at(None).attach_to(&mut result);
    assert_eq!(result.meta, None, "a current read attaches nothing");

    let points = ReadPoints::at(Some((at(1, 0), at(2, 0))));
    assert!(matches!(points, ReadPoints::At(_)));
    points.attach_to(&mut result);
    result
        .meta
        .get_or_insert_default()
        .insert("other".to_string(), json!(1));
    assert_eq!(ReadPoints::take_from(&mut result), points);
    assert_eq!(result.meta.as_ref().expect("other metadata").len(), 1);

    points.attach_to(&mut result);
    ReadPoints::strip(&mut result);
    assert_eq!(result.meta.expect("other metadata").len(), 1);
}
