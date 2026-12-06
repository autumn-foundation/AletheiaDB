use super::*;
use crate::AletheiaDB;

#[test]
#[should_panic(expected = "Experimental features like Metaphor require the 'nova' feature")]
fn test_stub_new_panics() {
    let db = AletheiaDB::new().unwrap();
    let _ = Metaphor::new(&db);
}

#[test]
#[should_panic(expected = "Experimental features like Metaphor require the 'nova' feature")]
fn test_stub_align_panics() {
    let db = AletheiaDB::new().unwrap();
    let metaphor = Metaphor::new_internal(&db);
    let _ = metaphor.align(&[], &[], "vec", 0.0);
}
