use super::*;

#[test]
fn one_line_output_is_key_equals_value() {
    assert_eq!(output_record("shards", "3"), "shards=3\n");
}

#[test]
fn multi_line_output_uses_a_heredoc_delimiter() {
    let record = output_record("notes", "line one\nline two\n");
    assert_eq!(
        record,
        "notes<<XTASK_EOF_0\nline one\nline two\nXTASK_EOF_0\n"
    );
}

#[test]
fn heredoc_delimiter_never_occurs_in_the_value() {
    let value = "a\nXTASK_EOF_0\nXTASK_EOF_1\n";
    let record = output_record("k", value);
    assert!(record.starts_with("k<<XTASK_EOF_2\n"), "{record}");
    assert!(record.ends_with("\nXTASK_EOF_2\n"));
}

#[test]
fn outputs_and_summaries_append() {
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("out");
    write_output_to(&out, "a", "1").expect("write");
    write_output_to(&out, "b", "2").expect("write");
    assert_eq!(std::fs::read_to_string(&out).expect("read"), "a=1\nb=2\n");

    let sum = dir.path().join("summary");
    write_summary_to(&sum, "# one").expect("write");
    write_summary_to(&sum, "two\n").expect("write");
    assert_eq!(std::fs::read_to_string(&sum).expect("read"), "# one\ntwo\n");
}

#[test]
fn styles_frame_lines() {
    assert_eq!(group_start(Style::GitHub, "t"), "::group::t");
    assert_eq!(group_start(Style::Plain, "t"), "\n==> t");
    assert_eq!(group_end(Style::GitHub), Some("::endgroup::"));
    assert_eq!(group_end(Style::Plain), None);
    assert_eq!(error_line(Style::GitHub, "x"), "::error::x");
    assert_eq!(error_line(Style::Plain, "x"), "error: x");
    assert_eq!(warning_line(Style::GitHub, "x"), "::warning::x");
    assert_eq!(warning_line(Style::Plain, "x"), "warning: x");
}
