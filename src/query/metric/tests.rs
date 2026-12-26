use super::*;

#[test]
fn exact_metrics_round_trip_through_the_index_form() {
    for metric in [
        VectorMetric::Cosine,
        VectorMetric::Euclidean,
        VectorMetric::DotProduct,
    ] {
        assert_eq!(exact_metric(to_index_metric(metric)), Some(metric));
        assert_eq!(rank_metric(to_index_metric(metric)).unwrap(), metric);
    }
}

#[test]
fn index_only_metrics_have_no_exact_form() {
    for metric in [
        DistanceMetric::Haversine,
        DistanceMetric::Hamming,
        DistanceMetric::Tanimoto,
    ] {
        assert_eq!(exact_metric(metric), None);
        let err = rank_metric(metric).unwrap_err();
        assert!(matches!(
            err,
            Error::Query(QueryError::UnsupportedFeature { .. })
        ));
    }
}

#[test]
fn a_custom_metric_hides_the_configured_one() {
    let config = HnswConfig::new(2, DistanceMetric::Cosine);
    assert_eq!(index_metric(&config), Some(DistanceMetric::Cosine));
    let custom = config.with_custom_metric("l1", |a, b| {
        a.iter().zip(b).map(|(x, y)| (x - y).abs()).sum()
    });
    assert_eq!(index_metric(&custom), None);
}
