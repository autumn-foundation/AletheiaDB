use super::*;

// Note: VectorIndex is NOT object-safe due to the generic `search_with_filter` method.
// This is acceptable because:
// 1. The trait will be used with concrete types (HnswIndex), not trait objects
// 2. The generic method is necessary for zero-cost predicate abstraction
// 3. We can use `impl VectorIndex` or `Box<impl VectorIndex>` if needed
//
// If object safety becomes necessary, we could:
// - Move search_with_filter to a separate trait
// - Use Box<dyn Fn> for the predicate (runtime cost)

#[test]
fn test_distance_metric_debug() {
    // Verify DistanceMetric derives work correctly
    let metric = DistanceMetric::Cosine;
    assert_eq!(format!("{:?}", metric), "Cosine");
    assert_eq!(metric, DistanceMetric::Cosine);
    assert_ne!(metric, DistanceMetric::Euclidean);
}

#[test]
fn test_quantization_default() {
    assert_eq!(Quantization::default(), Quantization::F32);
}

#[test]
fn test_storage_mode_default() {
    assert!(matches!(StorageMode::default(), StorageMode::InMemory));
}

#[test]
fn test_distance_metric_new_variants() {
    // Test new variants serialize/deserialize correctly
    assert_eq!(DistanceMetric::Haversine.to_u8(), 3);
    assert_eq!(DistanceMetric::Hamming.to_u8(), 4);
    assert_eq!(DistanceMetric::Tanimoto.to_u8(), 5);
    assert_eq!(
        DistanceMetric::from_u8(3).unwrap(),
        DistanceMetric::Haversine
    );
    assert_eq!(DistanceMetric::from_u8(4).unwrap(), DistanceMetric::Hamming);
    assert_eq!(
        DistanceMetric::from_u8(5).unwrap(),
        DistanceMetric::Tanimoto
    );
}

#[test]
fn test_quantization_variants() {
    assert_eq!(Quantization::F32.to_u8(), 0);
    assert_eq!(Quantization::F16.to_u8(), 1);
    assert_eq!(Quantization::I8.to_u8(), 2);

    assert_eq!(Quantization::from_u8(0).unwrap(), Quantization::F32);
    assert_eq!(Quantization::from_u8(1).unwrap(), Quantization::F16);
    assert_eq!(Quantization::from_u8(2).unwrap(), Quantization::I8);

    assert!(Quantization::from_u8(3).is_err());
}
