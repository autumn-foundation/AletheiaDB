use super::*;
use aletheiadb::time;

#[test]
fn parses_bare_date() {
    let ts = parse_anchor("2019-06-01").unwrap();
    // 2019-06-01T00:00:00Z = 1559347200 seconds since epoch.
    assert_eq!(time::to_secs(ts), 1_559_347_200);
}

#[test]
fn parses_rfc3339() {
    let ts = parse_anchor("2019-06-01T00:00:00Z").unwrap();
    assert_eq!(time::to_secs(ts), 1_559_347_200);
}

#[test]
fn rejects_garbage() {
    assert!(parse_anchor("not-a-date").is_err());
}

#[test]
fn ordering_reflects_chronology() {
    let a = parse_anchor("2019-01-01").unwrap();
    let b = parse_anchor("2023-01-01").unwrap();
    assert!(time::to_secs(a) < time::to_secs(b));
}
