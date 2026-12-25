use std::time::Duration;

use serde_json::json;

use super::*;

fn start(after: Option<u64>, off: u64) -> CursorPayload {
    let mut payload = CursorPayload::seed("list_nodes", (10, 20), 5, json!({"label": "P"}));
    payload.after = after;
    payload.off = off;
    payload
}

fn cut_cursor(
    cursors: &CursorManager,
    start: CursorPayload,
    ids: Option<Vec<u64>>,
) -> CutCursor<'_> {
    CutCursor::new(cursors, start, ids)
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
    let cut = cut_cursor(&cursors, start(Some(4), 0), Some(vec![6, 9, 11]));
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
    let cut = cut_cursor(&cursors, start(None, 7), None);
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

    let same_scan = cut_cursor(&cursors, live, None);
    same_scan.register().expect("the scan has its slot already");
    let new_scan = cut_cursor(&cursors, start(None, 0), None);
    assert!(new_scan.register().is_err());
    assert_eq!(cursors.live_count(), 1);
}
