use super::*;

const REPORT: &str = "\
TN:
SF:/repo/src/a.rs
FN:10,_RNvCs_a_used
FN:20,_RNvCs_a_unused
FN:30,_RNvCs_a_generic_u8
FN:30,_RNvCs_a_generic_u16
FN:40,_RNvCs_a_generic_never_u8
FN:40,_RNvCs_a_generic_never_u16
FNDA:3,_RNvCs_a_used
FNDA:0,_RNvCs_a_unused
FNDA:0,_RNvCs_a_generic_u8
FNDA:2,_RNvCs_a_generic_u16
FNDA:0,_RNvCs_a_generic_never_u8
FNDA:0,_RNvCs_a_generic_never_u16
DA:10,3
DA:11,0
DA:12,0
DA:13,1
DA:20,0
end_of_record
SF:/repo/src/b.rs
FN:5,_RNvCs_b_one
FN:6,_RNvCs_b_two
FNDA:0,_RNvCs_b_one
FNDA:0,_RNvCs_b_two
DA:5,0
DA:6,0
DA:7,0
end_of_record
SF:/elsewhere/c.rs
FN:1,_RNvCs_c
FNDA:1,_RNvCs_c
DA:1,1
end_of_record
";

#[test]
fn lists_functions_that_never_ran() {
    let found = uncovered_functions(REPORT, "/repo");
    let short: Vec<(&str, u32, &str)> = found
        .iter()
        .map(|f| (f.file.as_str(), f.line, f.name.as_str()))
        .collect();
    assert_eq!(
        short,
        [
            ("src/a.rs", 20, "_RNvCs_a_unused"),
            ("src/a.rs", 40, "_RNvCs_a_generic_never_u8"),
            ("src/b.rs", 5, "_RNvCs_b_one"),
            ("src/b.rs", 6, "_RNvCs_b_two"),
        ]
    );
}

#[test]
fn a_generic_counts_as_run_when_any_instantiation_ran() {
    let found = uncovered_functions(REPORT, "/repo");
    assert!(found.iter().all(|f| f.line != 30));
}

#[test]
fn function_report_counts_per_file_most_missed_first() {
    let text = functions_report(REPORT, "/repo/");
    assert!(text.starts_with("src/a.rs:20\t_RNvCs_a_unused\n"));
    assert!(text.contains("\n4 uncovered functions\n"));
    // a.rs and b.rs both have two; report order breaks the tie.
    assert!(
        text.ends_with("    2  src/a.rs\n    2  src/b.rs\n"),
        "{text}"
    );
}

#[test]
fn paths_outside_the_root_stay_absolute() {
    let lines = zero_hit_lines("SF:/x/y.rs\nDA:1,0\nend_of_record\n", "/repo");
    assert_eq!(lines, [("/x/y.rs".to_owned(), vec![1])]);
}

#[test]
fn zero_hit_lines_sum_duplicate_records() {
    let report = "SF:/r/a.rs\nDA:1,0\nDA:1,2\nDA:2,0\nend_of_record\n";
    assert_eq!(zero_hit_lines(report, "/r"), [("a.rs".to_owned(), vec![2])]);
}

#[test]
fn ranges_collapse_runs() {
    assert_eq!(ranges(&[]), "");
    assert_eq!(ranges(&[7]), "7");
    assert_eq!(ranges(&[1, 2, 3, 5, 8, 9]), "1-3,5,8-9");
}

#[test]
fn lines_report_sorts_and_limits() {
    let text = lines_report(REPORT, "/repo", 60);
    assert_eq!(text, "    3  src/a.rs  11-12,20\n    3  src/b.rs  5-7\n");
    let top1 = lines_report(REPORT, "/repo", 1);
    assert_eq!(top1.lines().count(), 1);
}

#[test]
fn malformed_records_are_skipped_not_fatal() {
    let report = "FN:garbage\nSF:/r/a.rs\nFN:x,f\nFNDA:y,f\nDA:\nend_of_record\nend_of_record\n";
    let found = uncovered_functions(report, "/r");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].line, 0);
}
