use super::*;

#[test]
#[should_panic(
    expected = "Sherlock requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
)]
fn test_stub_panic_on_new() {
    let db = AletheiaDB::new().unwrap();
    let _ = Sherlock::new(&db);
}

#[test]
#[should_panic(
    expected = "Mystery requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
)]
fn test_stub_panic_on_mystery() {
    let _ = Mystery::new(Duration::from_secs(1));
}

#[test]
#[should_panic(
    expected = "Mystery requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
)]
fn test_stub_panic_on_add_clue() {
    let mystery = Mystery {
        _marker: std::marker::PhantomData,
    };
    let clue = Clue::PropertyState {
        key: "test".to_string(),
        value: None,
    };
    let _ = mystery.add_clue(clue);
}

#[test]
#[should_panic(
    expected = "Sherlock requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
)]
fn test_stub_panic_on_investigate() {
    let sherlock = Sherlock {
        _marker: std::marker::PhantomData,
    };
    let mystery = Mystery {
        _marker: std::marker::PhantomData,
    };
    let _ = sherlock.investigate(NodeId::new(0).unwrap(), &mystery);
}
