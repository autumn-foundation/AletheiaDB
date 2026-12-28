//! Where the scan goes on after a token budget cuts a page (Issue #4164).
//!
//! The budget shaper (`budget.rs`) sees a finished page and keeps a prefix of
//! its rows. The number of kept rows is not a scan position in two cases: a
//! page that drops rows after its window is taken, and a cursor page. For
//! those, the handler attaches a [`PagePositions`] to its result, and the
//! dispatcher takes it off again before the result leaves the server.

use rmcp::model::CallToolResult;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cursor::{CursorManager, CursorPayload};
use super::error::McpError;
use super::read_point::ReadPoints;
use crate::core::temporal::{Timestamp, time};

/// The `_meta` key that carries a [`PagePositions`] inside the server.
const META_KEY: &str = "aletheiadb/page_positions";

/// The scan position of each row of a page.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) enum PagePositions {
    /// The offset of each row in the unfiltered scan.
    Offsets(Vec<u64>),
    /// A cursor page.
    Cursor {
        /// The scan, positioned at the start of this page. `cid` is empty when
        /// the scan has no live cursor yet.
        start: Box<CursorPayload>,
        rows: CursorRows,
    },
}

/// What moves a cursor to a row of its page.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) enum CursorRows {
    /// A keyset scan: the id of each row.
    Ids(Vec<u64>),
    /// `traverse`, which resumes at an offset.
    Offset,
    /// A `query` scan: the position of each row.
    Query(Vec<QueryRowStart>),
}

/// The token fields that make a `query` scan start at one row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct QueryRowStart {
    pub(super) after: Option<u64>,
    pub(super) off: u64,
    /// `offset` of the filters: what is left of the statement's `SKIP`.
    pub(super) offset: usize,
    /// `remaining` of the filters: what is left of its `LIMIT`.
    pub(super) remaining: usize,
}

impl QueryRowStart {
    pub(super) fn position(&self, payload: &mut CursorPayload) {
        payload.after = self.after;
        payload.off = self.off;
        payload.filters["offset"] = self.offset.into();
        payload.filters["remaining"] = self.remaining.into();
    }
}

impl PagePositions {
    /// Attach the positions to a handler's result.
    pub(super) fn attach_to(&self, result: &mut CallToolResult) {
        attach_meta(result, META_KEY, self);
    }

    /// The bi-temporal point a cursor page is read at.
    pub(super) fn snapshot(&self) -> Option<(Timestamp, Timestamp)> {
        match self {
            Self::Offsets(_) => None,
            Self::Cursor { start, .. } => start.snapshot().ok(),
        }
    }

    /// Take the positions off a result, which leaves it as the client gets it.
    pub(super) fn take_from(result: &mut CallToolResult) -> Option<Self> {
        serde_json::from_value(Self::strip(result)?).ok()
    }

    /// [`Self::take_from`] without reading the positions.
    pub(super) fn strip(result: &mut CallToolResult) -> Option<Value> {
        take_meta(result, META_KEY)
    }
}

/// Attach `value` to a handler's result, for the dispatcher to take off with
/// [`take_meta`] before the client gets it.
pub(super) fn attach_meta<T: Serialize>(result: &mut CallToolResult, key: &str, value: &T) {
    if let Ok(value) = serde_json::to_value(value) {
        result
            .meta
            .get_or_insert_default()
            .insert(key.to_string(), value);
    }
}

/// Take what [`attach_meta`] put under `key` off a result.
pub(super) fn take_meta(result: &mut CallToolResult, key: &str) -> Option<Value> {
    let meta = result.meta.as_mut()?;
    let value = meta.remove(key);
    if meta.is_empty() {
        result.meta = None;
    }
    value
}

/// How the shaper finds the scan position of a cut.
pub(super) enum PageRows<'a> {
    /// Row `n` of the page is at `offset + n`.
    Contiguous,
    /// Row `n` of the page is at the `n`-th of these offsets.
    Offsets(Vec<u64>),
    /// The scan resumes from a token.
    Cursor(Box<CutCursor<'a>>),
}

impl<'a> PageRows<'a> {
    pub(super) fn new(positions: Option<PagePositions>, cursors: &'a CursorManager) -> Self {
        match positions {
            None => Self::Contiguous,
            Some(PagePositions::Offsets(offsets)) => Self::Offsets(offsets),
            Some(PagePositions::Cursor { start, rows }) => {
                Self::Cursor(Box::new(CutCursor::new(cursors, *start, rows)))
            }
        }
    }
}

/// Signs the token that resumes a cut cursor page at its first dropped row.
pub(super) struct CutCursor<'a> {
    cursors: &'a CursorManager,
    start: CursorPayload,
    rows: CursorRows,
    /// The scan has no live-cursor slot yet: the uncut page was the whole scan.
    opens_scan: bool,
}

impl<'a> CutCursor<'a> {
    fn new(cursors: &'a CursorManager, mut start: CursorPayload, rows: CursorRows) -> Self {
        let opens_scan = start.cid.is_empty();
        if opens_scan {
            start.cid = CursorManager::random_id();
        }
        start.iat = time::now().wallclock();
        Self {
            cursors,
            start,
            rows,
            opens_scan,
        }
    }

    /// The token of the scan after the first `kept` rows of this page.
    pub(super) fn token_after(&self, kept: usize) -> String {
        let mut payload = self.start.clone();
        match &self.rows {
            CursorRows::Ids(ids) => {
                if let Some(id) = kept.checked_sub(1).and_then(|last| ids.get(last)) {
                    payload.after = Some(*id);
                }
            }
            CursorRows::Offset => payload.off = payload.off.saturating_add(kept as u64),
            CursorRows::Query(starts) => {
                if let Some(start) = starts.get(kept) {
                    start.position(&mut payload);
                }
            }
        }
        self.cursors.encode(&payload)
    }

    pub(super) fn ttl_seconds(&self) -> u64 {
        self.cursors.ttl().as_secs()
    }

    /// Give the scan its live-cursor slot, once a token of it is handed out.
    /// Refused when the scan is new and the connection is at its cursor cap,
    /// or when its request is too long for a token.
    pub(super) fn register(&self) -> Result<(), McpError> {
        CursorManager::check_length(&self.token_after(0))?;
        self.cursors
            .register(&[&self.start.cid], self.opens_scan, self.start.iat)
    }
}

/// The start of the next call after a cut, for the page's tool.
pub(super) enum ResumeAt {
    Offset(u64),
    Cursor {
        token: String,
        ttl_seconds: u64,
    },
    /// The tool does not page.
    Unsupported,
}

/// The page the budget shaper works on: the call that produced it, the scan
/// position of its rows, and the time they were read at.
pub(super) struct PageSource<'a> {
    pub(super) tool: &'a str,
    pub(super) args: &'a Value,
    pub(super) rows: PageRows<'a>,
    pub(super) read: ReadPoints,
}

#[cfg(test)]
mod tests;
