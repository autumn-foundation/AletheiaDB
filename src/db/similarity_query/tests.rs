use super::*;

#[test]
fn from_embedding_sets_defaults() {
    let q = SimilarityQuery::from_embedding(vec![0.1, 0.2, 0.3]);
    assert_eq!(q.limit(), DEFAULT_K);
    assert_eq!(q.label(), None);
    assert_eq!(q.timestamp(), None);
    assert_eq!(
        q.source(),
        &SimilaritySource::Embedding(vec![0.1, 0.2, 0.3])
    );
}

#[test]
fn setters_are_fluent() {
    let ts = crate::core::temporal::time::now();
    let q = SimilarityQuery::from_embedding(&[1.0f32, 0.0][..])
        .k(7)
        .with_label("Person")
        .at_time(ts);
    assert_eq!(q.limit(), 7);
    assert_eq!(q.label(), Some("Person"));
    assert_eq!(q.timestamp(), Some(ts));
}
