//! Sets of valid-time instants, for traversals over a valid-time range
//! (Issue #4149).

use crate::core::{TimeRange, Timestamp};

/// A set of valid-time instants.
///
/// The intervals are half-open `[start, end)`, not empty, in ascending order,
/// and do not touch or overlap. So two equal sets have equal intervals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ValidInstants(Vec<(Timestamp, Timestamp)>);

impl ValidInstants {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Add every instant of `other`.
    pub(crate) fn insert_all(&mut self, other: &Self) {
        let mut all = std::mem::take(&mut self.0);
        all.extend_from_slice(&other.0);
        all.sort_unstable();
        for (start, end) in all {
            match self.0.last_mut() {
                Some(last) if start <= last.1 => last.1 = last.1.max(end),
                _ => self.0.push((start, end)),
            }
        }
    }

    /// The instants that are also in `range`.
    pub(crate) fn within(&self, range: TimeRange) -> Self {
        Self(
            self.0
                .iter()
                .map(|&(start, end)| (start.max(range.start()), end.min(range.end())))
                .filter(|(start, end)| start < end)
                .collect(),
        )
    }

    /// The instants that are not in `other`.
    pub(crate) fn without(&self, other: &Self) -> Self {
        let mut kept = Vec::new();
        for &(mut start, end) in &self.0 {
            for &(cut_start, cut_end) in &other.0 {
                if cut_end <= start {
                    continue;
                }
                if cut_start >= end {
                    break;
                }
                if start < cut_start {
                    kept.push((start, cut_start));
                }
                start = cut_end;
                if start >= end {
                    break;
                }
            }
            if start < end {
                kept.push((start, end));
            }
        }
        Self(kept)
    }
}

impl From<TimeRange> for ValidInstants {
    fn from(range: TimeRange) -> Self {
        if range.start() < range.end() {
            Self(vec![(range.start(), range.end())])
        } else {
            Self::default()
        }
    }
}

#[cfg(test)]
mod tests;
