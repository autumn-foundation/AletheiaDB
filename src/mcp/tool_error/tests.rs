use super::*;
use rmcp::model::ContentBlock;

fn text_of(result: &CallToolResult) -> &str {
    result
        .content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.as_str())
        .unwrap_or_default()
}

#[test]
fn error_round_trips_unchanged() {
    let rendered = CallToolResult::error(vec![ContentBlock::text("{\"error\":1}")]);
    let back: CallToolResult = ToolError::from(rendered).into();
    assert_eq!(back.is_error, Some(true));
    assert_eq!(text_of(&back), "{\"error\":1}");
}

#[test]
fn boxed_result_converts_without_reboxing() {
    let boxed = Box::new(CallToolResult::error(vec![ContentBlock::text("boxed")]));
    let err = ToolError::from(boxed);
    assert_eq!(text_of(&err.into_result()), "boxed");
}

#[test]
fn into_call_result_keeps_success() {
    let ok: ToolResult<CallToolResult> =
        Ok(CallToolResult::success(vec![ContentBlock::text("ok")]));
    let result = ok.into_call_result();
    assert_eq!(result.is_error, Some(false));
    assert_eq!(text_of(&result), "ok");
}

#[test]
fn into_call_result_unwraps_error() {
    let err: ToolResult<CallToolResult> =
        Err(CallToolResult::error(vec![ContentBlock::text("bad")]).into());
    let result = err.into_call_result();
    assert_eq!(result.is_error, Some(true));
    assert_eq!(text_of(&result), "bad");
}

#[test]
fn question_mark_converts_a_rendered_error() {
    fn step() -> ToolResult<u32> {
        let failed: Result<u32, CallToolResult> =
            Err(CallToolResult::error(vec![ContentBlock::text(
                "step failed",
            )]));
        let value = failed?;
        Ok(value)
    }
    let err = step().expect_err("step returns the rendered error");
    assert_eq!(text_of(&err.into_result()), "step failed");
}

#[test]
fn error_side_is_one_pointer_wide() {
    assert_eq!(
        std::mem::size_of::<ToolError>(),
        std::mem::size_of::<usize>()
    );
}
