//! The time a read of the past answers at (Issue #4224).
//!
//! The budget shaper (`budget.rs`) gives each entity it cuts a fetch handle.
//! In a read of the past, that handle must read the same time, or it returns a
//! later version. The response does not always show the time, so the handler
//! attaches it to its result, and the dispatcher takes it off again before the
//! result leaves the server. A cursor page needs no attachment: its
//! [`PagePositions`](super::resume::PagePositions) hold the snapshot.

use rmcp::model::CallToolResult;
use serde::{Deserialize, Serialize};

use super::resume::{attach_meta, take_meta};
use super::server::AletheiaMcpServer;
use crate::core::temporal::Timestamp;

/// The `_meta` key that carries a [`ReadPoints`] inside the server.
const META_KEY: &str = "aletheiadb/read_points";

/// A bi-temporal point, as the arguments of `get_node_at_time` and
/// `get_edge_at_time`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ReadPoint {
    pub(super) valid_time: String,
    pub(super) transaction_time: String,
}

impl ReadPoint {
    pub(super) fn new((valid_time, transaction_time): (Timestamp, Timestamp)) -> Self {
        Self {
            valid_time: whole_micros(valid_time),
            transaction_time: whole_micros(transaction_time),
        }
    }
}

/// `time` as an argument, which has no logical counter. It rounds up: a point
/// that sees a write must still see it, and rounding down hides a write of the
/// same microsecond.
fn whole_micros(time: Timestamp) -> String {
    let up = i64::from(time.logical() > 0);
    AletheiaMcpServer::format_timestamp_rfc3339(time.wallclock().saturating_add(up).into())
}

/// The times that the entities of a response were read at.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum ReadPoints {
    /// The current state.
    #[default]
    Current,
    /// One point for the whole response.
    At(ReadPoint),
    /// A point for each element of `rows`: a `query` over a time range shows
    /// several versions of one entity.
    Rows(Vec<Option<ReadPoint>>),
}

impl ReadPoints {
    /// The points of a read at `point`, or of a current read without one.
    pub(super) fn at(point: Option<(Timestamp, Timestamp)>) -> Self {
        point.map_or(Self::Current, |point| Self::At(ReadPoint::new(point)))
    }

    /// Attach the points to a handler's result.
    pub(super) fn attach_to(&self, result: &mut CallToolResult) {
        if *self != Self::Current {
            attach_meta(result, META_KEY, self);
        }
    }

    /// Take the points off a result, which leaves it as the client gets it.
    pub(super) fn take_from(result: &mut CallToolResult) -> Self {
        take_meta(result, META_KEY)
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default()
    }

    /// [`Self::take_from`] without reading the points.
    pub(super) fn strip(result: &mut CallToolResult) {
        take_meta(result, META_KEY);
    }
}

#[cfg(test)]
mod tests;
