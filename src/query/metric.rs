//! Conversions between the metrics a vector index supports and the metrics a
//! query can score exactly.

use crate::core::error::{Error, QueryError, Result};
use crate::core::vector::DistanceMetric as VectorMetric;
use crate::index::vector::{DistanceMetric, HnswConfig};

/// Metric an index with `config` answers, or `None` for a custom metric.
pub(crate) fn index_metric(config: &HnswConfig) -> Option<DistanceMetric> {
    config.custom_metric.is_none().then_some(config.metric)
}

/// The exact-scoring form of an index metric, or `None` when only an index
/// can compute it.
pub(crate) fn exact_metric(metric: DistanceMetric) -> Option<VectorMetric> {
    match metric {
        DistanceMetric::Cosine => Some(VectorMetric::Cosine),
        DistanceMetric::Euclidean => Some(VectorMetric::Euclidean),
        DistanceMetric::DotProduct => Some(VectorMetric::DotProduct),
        DistanceMetric::Haversine | DistanceMetric::Hamming | DistanceMetric::Tanimoto => None,
    }
}

/// The index form of an exact-scoring metric.
pub(crate) fn to_index_metric(metric: VectorMetric) -> DistanceMetric {
    match metric {
        VectorMetric::Cosine => DistanceMetric::Cosine,
        VectorMetric::Euclidean => DistanceMetric::Euclidean,
        VectorMetric::DotProduct => DistanceMetric::DotProduct,
    }
}

/// Metric for a rank that names `metric`.
///
/// # Errors
///
/// Returns `UnsupportedFeature` for a metric that only an index can compute.
pub(crate) fn rank_metric(metric: DistanceMetric) -> Result<VectorMetric> {
    exact_metric(metric).ok_or_else(|| {
        Error::Query(QueryError::UnsupportedFeature {
            feature: format!(
                "ranking by {metric:?}; a rank supports cosine, euclidean and dot product"
            ),
        })
    })
}

#[cfg(test)]
mod tests;
