use super::*;

// ========================================================================
// Vector Literal Parsing
// ========================================================================

#[test]
fn test_parse_vector_literal_basic() {
    let values = parse_vector_literal("'[0.1, 0.2, 0.3]'::vector").unwrap();
    assert_eq!(values, vec![0.1, 0.2, 0.3]);
}

#[test]
fn test_parse_vector_literal_without_cast() {
    let values = parse_vector_literal("'[1.0, 2.0]'").unwrap();
    assert_eq!(values, vec![1.0, 2.0]);
}

#[test]
fn test_parse_vector_literal_invalid() {
    assert!(parse_vector_literal("'not a vector'").is_err());
}

// ========================================================================
// Embedding Reference Parsing
// ========================================================================

#[test]
fn test_parse_embedding_ref_parameter() {
    let r = parse_embedding_ref("$query_embedding").unwrap();
    assert!(matches!(r, EmbeddingRef::Parameter(ref s) if s == "$query_embedding"));
}

#[test]
fn test_parse_embedding_ref_literal() {
    let r = parse_embedding_ref("'[0.1, 0.2]'::vector").unwrap();
    assert!(matches!(r, EmbeddingRef::Literal(ref v) if v.len() == 2));
}

// ========================================================================
// ORDER BY Distance Operator Extraction
// ========================================================================

#[test]
fn test_extract_order_by_cosine_literal() {
    let result = extract_vector_clauses(
        "SELECT * FROM Documents ORDER BY embedding <=> '[0.1, 0.2, 0.3]'::vector LIMIT 10",
    )
    .unwrap();

    assert_eq!(result.vector_ops.len(), 1);
    assert!(matches!(
        &result.vector_ops[0],
        VectorOp::KnnOrderBy {
            property_key,
            metric: DistanceMetric::Cosine,
            ..
        } if property_key == "embedding"
    ));

    // Cleaned SQL should not contain <=>
    assert!(!result.cleaned_sql.contains("<=>"));
    // Should still have LIMIT
    assert!(result.cleaned_sql.to_uppercase().contains("LIMIT"));
}

#[test]
fn test_extract_order_by_cosine_parameter() {
    let result = extract_vector_clauses(
        "SELECT * FROM Documents ORDER BY embedding <=> $query_embedding LIMIT 10",
    )
    .unwrap();

    assert_eq!(result.vector_ops.len(), 1);
    assert!(matches!(
        &result.vector_ops[0],
        VectorOp::KnnOrderBy {
            embedding_ref: EmbeddingRef::Parameter(p),
            ..
        } if p == "$query_embedding"
    ));
}

#[test]
fn test_extract_order_by_l2_distance() {
    let result = extract_vector_clauses(
        "SELECT * FROM Documents ORDER BY embedding <-> '[0.1, 0.2]'::vector LIMIT 5",
    )
    .unwrap();

    assert!(matches!(
        &result.vector_ops[0],
        VectorOp::KnnOrderBy {
            metric: DistanceMetric::Euclidean,
            ..
        }
    ));
}

#[test]
fn test_extract_order_by_compound_property() {
    let result = extract_vector_clauses(
        "SELECT * FROM Documents ORDER BY doc.embedding <=> $query LIMIT 10",
    )
    .unwrap();

    assert!(matches!(
        &result.vector_ops[0],
        VectorOp::KnnOrderBy {
            property_key,
            ..
        } if property_key == "embedding"
    ));
}

#[test]
fn test_extract_order_by_no_limit() {
    let result = extract_vector_clauses(
        "SELECT * FROM Documents ORDER BY embedding <=> '[0.1, 0.2]'::vector",
    )
    .unwrap();

    assert_eq!(result.vector_ops.len(), 1);
}

// ========================================================================
// KNN Function Extraction
// ========================================================================

#[test]
fn test_extract_knn_function() {
    let result =
        extract_vector_clauses("SELECT * FROM KNN('Documents', 'embedding', $query, 10)").unwrap();

    assert_eq!(result.vector_ops.len(), 1);
    assert!(matches!(
        &result.vector_ops[0],
        VectorOp::KnnFunction {
            label,
            property_key,
            k: 10,
            ..
        } if label == "Documents" && property_key == "embedding"
    ));

    // KNN(...) should be replaced with the label name
    assert_eq!(result.cleaned_sql, r#"SELECT * FROM "Documents""#);
}

#[test]
fn test_knn_label_and_property_must_be_quoted() {
    for args in [
        "Documents, 'embedding'",
        "'Documents', embedding",
        "'Documents\", 'embedding'",
    ] {
        let sql = format!("SELECT * FROM KNN({args}, $query, 10)");
        assert!(extract_vector_clauses(&sql).is_err(), "{sql}");
    }

    // Either quote works, and a doubled quote stands for one.
    for (arg, want) in [
        (r#""Documents""#, "Documents"),
        (r#""a""b""#, "a\"b"),
        ("'It''s'", "It's"),
    ] {
        let sql = format!("SELECT * FROM KNN({arg}, 'embedding', $query, 10)");
        let result = extract_vector_clauses(&sql).unwrap();
        assert!(
            matches!(&result.vector_ops[0], VectorOp::KnnFunction { label, .. } if label == want),
            "{sql}: {:?}",
            result.vector_ops
        );
    }
}

#[test]
fn test_extract_knn_function_wrong_arg_count() {
    let result = extract_vector_clauses("SELECT * FROM KNN('Documents', 'embedding', $query)");
    assert!(result.is_err());
}

// ========================================================================
// SIMILAR_TO Extraction
// ========================================================================

#[test]
fn test_extract_similar_to() {
    let result = extract_vector_clauses(
        "SELECT * FROM Documents WHERE SIMILAR_TO(embedding, $query_embedding, 0.8)",
    )
    .unwrap();

    assert_eq!(result.vector_ops.len(), 1);
    assert!(matches!(
        &result.vector_ops[0],
        VectorOp::SimilarToFilter {
            property_key,
            threshold,
            ..
        } if property_key == "embedding" && (*threshold - 0.8).abs() < f64::EPSILON
    ));

    // SIMILAR_TO should be removed from the SQL
    assert!(!result.cleaned_sql.to_uppercase().contains("SIMILAR_TO"));
    // The converter drops the TRUE.
    assert_eq!(result.cleaned_sql, "SELECT * FROM Documents WHERE TRUE");
}

#[test]
fn test_extract_similar_to_wrong_arg_count() {
    let result =
        extract_vector_clauses("SELECT * FROM Documents WHERE SIMILAR_TO(embedding, $query)");
    assert!(result.is_err());
}

// ========================================================================
// No Vector Clauses
// ========================================================================

#[test]
fn test_extract_no_vector_clauses() {
    let sql = "SELECT * FROM nodes WHERE label = 'Person' ORDER BY name LIMIT 10";
    let result = extract_vector_clauses(sql).unwrap();

    assert!(result.vector_ops.is_empty());
    assert_eq!(result.cleaned_sql, sql);
}

// ========================================================================
// Combined Operations
// ========================================================================

#[test]
fn test_extract_similar_to_with_and_clause() {
    let result = extract_vector_clauses(
        "SELECT * FROM Documents WHERE SIMILAR_TO(embedding, $query, 0.8) AND price < 100",
    )
    .unwrap();

    assert_eq!(result.vector_ops.len(), 1);
    // Cleaned SQL should still have the AND price < 100 clause
    assert!(result.cleaned_sql.contains("price < 100"));
}

#[test]
fn test_a_quoted_identifier_is_not_searched() {
    let sql = r#"SELECT * FROM "KNN(x""y <=> z""#;
    let result = extract_vector_clauses(sql).unwrap();
    assert!(result.vector_ops.is_empty(), "{:?}", result.vector_ops);
    assert_eq!(result.cleaned_sql, sql);
}
