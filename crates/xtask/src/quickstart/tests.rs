use super::*;

#[test]
fn every_expected_line_is_required() {
    let all = EXPECTED_LINES.join("\n");
    assert!(missing_lines(&all).is_empty());
    let without_one = EXPECTED_LINES[1..].join("\n");
    assert_eq!(missing_lines(&without_one), [EXPECTED_LINES[0]]);
}
