use super::*;

#[test]
fn the_toolchain_is_the_first_word_of_its_field() {
    let json = "{\n  \"verus\": {\n    \"toolchain\": \"1.98.1-x86_64 (a note)\",\n  }\n}";
    assert_eq!(toolchain(json), Some("1.98.1-x86_64"));
    assert_eq!(toolchain("{}"), None);
}

#[test]
fn only_a_run_with_a_proof_and_no_error_counts() {
    assert!(proved(
        "note\nverification results:: 11 verified, 0 errors\n"
    ));
    assert!(!proved("verification results:: 0 verified, 0 errors\n"));
    assert!(!proved("verification results:: 10 verified, 1 errors\n"));
    assert!(!proved(""));
}

#[test]
fn every_proof_in_the_directory_is_checked() {
    let mut found: Vec<_> = std::fs::read_dir(crate::workspace_root().join(PROOF_DIR))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".rs"))
        .collect();
    found.sort();
    assert_eq!(found, PROOFS);
}
