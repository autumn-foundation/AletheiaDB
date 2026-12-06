use super::*;

#[test]
#[should_panic(expected = "require the 'nova' feature")]
fn test_stub_new() {
    let db = AletheiaDB::new().unwrap();
    let _ = SerendipityEngine::new(&db);
}
