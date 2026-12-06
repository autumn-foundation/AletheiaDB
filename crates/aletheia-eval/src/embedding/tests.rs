use super::*;

#[test]
fn deterministic_across_calls() {
    let a = embed("Alice is the CEO of Acme", DEFAULT_DIM, 42);
    let b = embed("Alice is the CEO of Acme", DEFAULT_DIM, 42);
    assert_eq!(a, b);
}

#[test]
fn seed_changes_embedding() {
    let a = embed("Acme", DEFAULT_DIM, 1);
    let b = embed("Acme", DEFAULT_DIM, 2);
    assert_ne!(a, b);
}

#[test]
fn normalized_unit_length() {
    let v = embed("some non trivial text here", DEFAULT_DIM, 7);
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    assert!((norm - 1.0).abs() < 1e-5, "norm was {norm}");
}

#[test]
fn empty_text_is_zero_vector() {
    let v = embed("   !!!  ", DEFAULT_DIM, 3);
    assert!(v.iter().all(|x| *x == 0.0));
}

#[test]
fn shared_tokens_are_more_similar() {
    // A question naming "Acme" should be closer to the Acme entity than to
    // an unrelated one — the property the whole retrieval harness relies on.
    let question = embed("Who is the CEO of Acme", DEFAULT_DIM, 42);
    let acme = embed("Acme Corporation technology company", DEFAULT_DIM, 42);
    let globex = embed("Globex Industries mining conglomerate", DEFAULT_DIM, 42);
    assert!(
        cosine(&question, &acme) > cosine(&question, &globex),
        "expected Acme to be nearer than Globex"
    );
}
