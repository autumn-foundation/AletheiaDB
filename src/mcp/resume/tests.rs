use std::time::Duration;

use serde_json::json;

use super::*;

fn start(after: Option<u64>, off: u64) -> CursorPayload {
    let mut payload = CursorPayload::seed(
        "list_nodes",
        (10.into(), 20.into()),
        5,
        json!({"label": "P"}),
    );
    payload.after = after;
    payload.off = off;
    payload
}

fn cut_cursor(cursors: &CursorManager, start: CursorPayload, rows: CursorRows) -> CutCursor<'_> {
    CutCursor::new(cursors, start, rows)
}

#[test]
fn positions_come_off_a_result_and_leave_other_metadata() {
    let mut result = CallToolResult::success(Vec::new());
    assert!(PagePositions::take_from(&mut result).is_none());

    PagePositions::Offsets(vec![1, 3]).attach_to(&mut result);
    let taken = PagePositions::take_from(&mut result);
    assert!(matches!(taken, Some(PagePositions::Offsets(o)) if o == [1, 3]));
    assert_eq!(result.meta, None);

    PagePositions::Offsets(vec![1]).attach_to(&mut result);
    result
        .meta
        .get_or_insert_default()
        .insert("other".to_string(), json!(1));
    assert!(PagePositions::take_from(&mut result).is_some());
    assert_eq!(result.meta.expect("other metadata stays").len(), 1);
}

#[test]
fn a_keyset_token_resumes_after_the_last_kept_id() {
    let cursors = CursorManager::new();
    let cut = cut_cursor(&cursors, start(Some(4), 0), CursorRows::Ids(vec![6, 9, 11]));
    for (kept, after) in [(0, 4), (1, 6), (3, 11)] {
        let payload = cursors
            .decode(&cut.token_after(kept), "list_nodes")
            .expect("a valid token");
        assert_eq!(payload.after, Some(after), "{kept} rows kept");
        assert_eq!((payload.svt, payload.stt, payload.limit), (10, 20, 5));
    }
}

#[test]
fn an_offset_token_advances_by_the_kept_rows() {
    let cursors = CursorManager::new();
    let cut = cut_cursor(&cursors, start(None, 7), CursorRows::Offset);
    let payload = cursors
        .decode(&cut.token_after(2), "list_nodes")
        .expect("a valid token");
    assert_eq!((payload.after, payload.off), (None, 9));
}

#[test]
fn only_a_new_scan_counts_against_the_cap() {
    let cursors = CursorManager::with_config(Duration::from_secs(60), 1);
    let (token, cid) = cursors.issue(start(None, 0)).expect("first scan");
    let live = cursors.decode(&token, "list_nodes").expect("live token");
    assert_eq!(live.cid, cid);

    let same_scan = cut_cursor(&cursors, live, CursorRows::Offset);
    same_scan.register().expect("the scan has its slot already");
    let new_scan = cut_cursor(&cursors, start(None, 0), CursorRows::Offset);
    assert!(new_scan.register().is_err());
    assert_eq!(cursors.live_count(), 1);
}

#[test]
fn a_query_token_starts_at_the_first_dropped_row() {
    let cursors = CursorManager::new();
    let row = |after, off, remaining| QueryRowStart {
        after,
        off,
        offset: 0,
        remaining,
    };
    let rows = CursorRows::Query(vec![row(None, 0, 9), row(Some(3), 2, 8)]);
    let cut = cut_cursor(&cursors, start(None, 0), rows);
    for (kept, after, off, remaining) in [(0, None, 0, 9), (1, Some(3), 2, 8)] {
        let payload = cursors
            .decode(&cut.token_after(kept), "list_nodes")
            .expect("a valid token");
        assert_eq!((payload.after, payload.off), (after, off));
        assert_eq!(payload.filters["remaining"], remaining);
    }
}

/// A cut of a complete scan needs a cursor. A request too long for one is
/// refused, not answered with a token that no call accepts.
#[test]
fn a_cut_refuses_a_request_too_long_for_a_token() {
    let cursors = CursorManager::new();
    let mut long = start(None, 0);
    long.filters = json!({"request": "x".repeat(9_000)});
    let error = cut_cursor(&cursors, long, CursorRows::Offset)
        .register()
        .expect_err("the token is too long");
    assert_eq!(error.code().as_str(), "INVALID_ARGUMENT");
    assert_eq!(cursors.live_count(), 0);
}
