use super::*;
use crate::AletheiaDB;

#[test]
#[should_panic(expected = "Experimental feature 'Muse' requires the 'nova' feature")]
fn test_stub_new_panics() {
    let db = AletheiaDB::new().unwrap();
    let _ = Muse::new(&db);
}

#[test]
#[should_panic(expected = "Experimental feature 'Muse' requires the 'nova' feature")]
fn test_stub_inspire_panics() {
    let db = AletheiaDB::new().unwrap();
    // Use internal constructor to bypass new's panic
    let muse = Muse::new_internal(&db);
    let _ = muse.inspire(&[], None, 0);
}
