use super::*;

#[test]
fn test_sparse_vec_new_invalid_inputs() {
    // Table-driven tests for invalid sparse vector construction
    struct TestCase {
        name: &'static str,
        indices: Vec<u32>,
        values: Vec<f32>,
        dimension: u32,
        expected_error_contains: &'static str,
    }

    let cases = vec![
        TestCase {
            name: "Dimension too large",
            indices: vec![0],
            values: vec![1.0],
            dimension: (MAX_VECTOR_DIMENSIONS + 1) as u32,
            expected_error_contains: "exceeds maximum allowed",
        },
        TestCase {
            name: "Mismatched lengths",
            indices: vec![0, 1],
            values: vec![1.0],
            dimension: 10,
            expected_error_contains: "Vector dimension mismatch",
        },
        TestCase {
            name: "Index out of bounds (first element)",
            indices: vec![10],
            values: vec![1.0],
            dimension: 10,
            expected_error_contains: "out of bounds",
        },
        TestCase {
            name: "Index out of bounds (subsequent element)",
            indices: vec![0, 10],
            values: vec![1.0, 2.0],
            dimension: 10,
            expected_error_contains: "out of bounds",
        },
        TestCase {
            name: "Duplicate index",
            indices: vec![1, 1],
            values: vec![1.0, 2.0],
            dimension: 10,
            expected_error_contains: "Duplicate index",
        },
        TestCase {
            name: "Zero value",
            indices: vec![1],
            values: vec![0.0],
            dimension: 10,
            expected_error_contains: "zero value",
        },
        TestCase {
            name: "NaN value",
            indices: vec![1],
            values: vec![f32::NAN],
            dimension: 10,
            expected_error_contains: "NaN",
        },
        TestCase {
            name: "Infinity value",
            indices: vec![1],
            values: vec![f32::INFINITY],
            dimension: 10,
            expected_error_contains: "infinity",
        },
        TestCase {
            name: "Negative Infinity value",
            indices: vec![1],
            values: vec![f32::NEG_INFINITY],
            dimension: 10,
            expected_error_contains: "infinity",
        },
    ];

    for case in cases {
        let result = SparseVec::new(case.indices.clone(), case.values.clone(), case.dimension);
        assert!(result.is_err(), "Test '{}' should have failed", case.name);

        let err = result.unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains(case.expected_error_contains),
            "Test '{}' failed with wrong message: '{}', expected to contain '{}'",
            case.name,
            err_msg,
            case.expected_error_contains
        );
    }
}

#[test]
fn test_sparse_vec_new_sorts_unsorted_input() {
    let indices = vec![5, 1, 3];
    let values = vec![5.0, 1.0, 3.0];
    let sv = SparseVec::new(indices, values, 10).expect("Should construct successfully");

    // Internal state must be sorted
    assert_eq!(sv.indices(), &[1, 3, 5]);
    assert_eq!(sv.values(), &[1.0, 3.0, 5.0]);
}

#[test]
fn test_sparse_vec_subnormal_value() {
    let indices = vec![1];
    let values = vec![f32::from_bits(0x0000_0001)]; // Smallest positive subnormal
    let result = SparseVec::new(indices, values, 10);
    assert!(
        result.is_ok(),
        "Subnormal value should be accepted as non-zero"
    );
}

#[test]
fn test_sparse_vec_operation_dimension_mismatch() {
    let a = SparseVec::new(vec![0], vec![1.0], 5).unwrap();
    let b = SparseVec::new(vec![0], vec![1.0], 10).unwrap();

    assert!(
        sparse_dot_product(&a, &b).is_err(),
        "dot_product should fail on mismatched dimensions"
    );
    assert!(
        sparse_cosine_similarity(&a, &b).is_err(),
        "cosine_similarity should fail on mismatched dimensions"
    );
    assert!(
        sparse_euclidean_distance(&a, &b).is_err(),
        "euclidean_distance should fail on mismatched dimensions"
    );
    assert!(
        sparse_squared_euclidean_distance(&a, &b).is_err(),
        "squared_euclidean_distance should fail on mismatched dimensions"
    );
}
