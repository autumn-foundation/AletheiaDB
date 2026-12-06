use super::*;

#[test]
#[should_panic(
    expected = "NarrativeGenerator requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
)]
fn test_stub_panic_on_new() {
    let db = AletheiaDB::new().unwrap();
    // This should panic
    let _ = NarrativeGenerator::new(&db);
}

#[test]
#[should_panic(
    expected = "NarrativeGenerator requires the 'nova' feature. Add 'features = [\"nova\"]' to your Cargo.toml."
)]
fn test_stub_panic_on_generate() {
    // Construct a fake NarrativeGenerator to test method panic
    // Safety: NarrativeGenerator is a ZST with PhantomData, so it's valid to transmute from unit or zeroed.
    // We just need it to call the method.
    let generator: NarrativeGenerator<'_> = NarrativeGenerator {
        _marker: std::marker::PhantomData,
    };
    // This should panic
    let _ = generator.generate_node_narrative(NodeId::new(0).unwrap());
}
