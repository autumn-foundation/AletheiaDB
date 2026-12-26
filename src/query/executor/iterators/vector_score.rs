//! The operator that scores rows without a rank (Issue #4187).

use std::sync::Arc;

use super::ResultIterator;
use crate::core::error::Result;
use crate::core::property::PropertyValue;
use crate::core::vector::DistanceMetric as VectorMetric;
use crate::query::executor::QueryRow;

/// Gives each row the similarity of its node to a query vector. It emits one
/// row per input row, in the same order.
///
/// The score is null when the row has no node, the property holds no vector,
/// or the metric gives no finite value. A vector of another dimension is an
/// error, as it is for
/// [`VectorRerankIterator`](super::VectorRerankIterator).
pub struct VectorScoreIterator {
    input: Box<dyn ResultIterator>,
    embedding: Arc<[f32]>,
    property_key: String,
    metric: VectorMetric,
    score_alias: Option<String>,
}

impl VectorScoreIterator {
    /// Score `property_key` of each row's node against `embedding`. The score
    /// goes into [`QueryRow::score`], and into the column `score_alias`.
    pub fn new(
        input: Box<dyn ResultIterator>,
        embedding: Arc<[f32]>,
        property_key: String,
        metric: VectorMetric,
        score_alias: Option<String>,
    ) -> Self {
        VectorScoreIterator {
            input,
            embedding,
            property_key,
            metric,
            score_alias,
        }
    }

    fn score(&self, row: &QueryRow) -> Result<Option<f32>> {
        let vector = row
            .entity
            .as_node()
            .and_then(|node| node.properties.get(&self.property_key));
        let Some(PropertyValue::Vector(vector)) = vector else {
            return Ok(None);
        };
        let score = self.metric.compute_similarity(&self.embedding, vector)?;
        Ok(score.is_finite().then_some(score))
    }

    fn apply(&self, mut row: QueryRow) -> Result<QueryRow> {
        row.score = self.score(&row)?;
        if let Some(alias) = &self.score_alias {
            let value = row.score.map_or(PropertyValue::Null, |score| {
                PropertyValue::Float(f64::from(score))
            });
            row.columns
                .get_or_insert_default()
                .push((alias.clone(), value));
        }
        Ok(row)
    }
}

impl ResultIterator for VectorScoreIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        Some(self.input.next()?.and_then(|row| self.apply(row)))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.input.size_hint()
    }

    fn limit_hint(&mut self, max_rows: usize) {
        self.input.limit_hint(max_rows);
    }
}
