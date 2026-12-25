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
use crate::core::temporal::time;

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
        start: CursorPayload,
        /// The id of each row of a keyset scan. `None` for `traverse`, which
        /// resumes at an offset.
        ids: Option<Vec<u64>>,
    },
}

impl PagePositions {
    /// Attach the positions to a handler's result.
    pub(super) fn attach_to(&self, result: &mut CallToolResult) {
        if let Ok(value) = serde_json::to_value(self) {
            result
                .meta
                .get_or_insert_default()
                .insert(META_KEY.to_string(), value);
        }
    }

    /// Take the positions off a result, which leaves it as the client gets it.
    pub(super) fn take_from(result: &mut CallToolResult) -> Option<Self> {
        serde_json::from_value(Self::strip(result)?).ok()
    }

    /// [`Self::take_from`] without reading the positions.
    pub(super) fn strip(result: &mut CallToolResult) -> Option<Value> {
        let meta = result.meta.as_mut()?;
        let value = meta.remove(META_KEY);
        if meta.is_empty() {
            result.meta = None;
        }
        value
    }
}

/// How the shaper finds the scan position of a cut.
pub(super) enum PageRows<'a> {
    /// Row `n` of the page is at `offset + n`.
    Contiguous,
    /// Row `n` of the page is at the `n`-th of these offsets.
    Offsets(Vec<u64>),
    /// The scan resumes from a token.
    Cursor(CutCursor<'a>),
}

impl<'a> PageRows<'a> {
    pub(super) fn new(positions: Option<PagePositions>, cursors: &'a CursorManager) -> Self {
        match positions {
            None => Self::Contiguous,
            Some(PagePositions::Offsets(offsets)) => Self::Offsets(offsets),
            Some(PagePositions::Cursor { start, ids }) => {
                Self::Cursor(CutCursor::new(cursors, start, ids))
            }
        }
    }
}

/// Signs the token that resumes a cut cursor page at its first dropped row.
pub(super) struct CutCursor<'a> {
    cursors: &'a CursorManager,
    start: CursorPayload,
    ids: Option<Vec<u64>>,
    /// The scan has no live-cursor slot yet: the uncut page was the whole scan.
    opens_scan: bool,
}

impl<'a> CutCursor<'a> {
    fn new(cursors: &'a CursorManager, mut start: CursorPayload, ids: Option<Vec<u64>>) -> Self {
        let opens_scan = start.cid.is_empty();
        if opens_scan {
            start.cid = CursorManager::random_id();
        }
        start.iat = time::now().wallclock();
        Self {
            cursors,
            start,
            ids,
            opens_scan,
        }
    }

    /// The token of the scan after the first `kept` rows of this page.
    pub(super) fn token_after(&self, kept: usize) -> String {
        let mut payload = self.start.clone();
        match &self.ids {
            Some(ids) => {
                if let Some(id) = kept.checked_sub(1).and_then(|last| ids.get(last)) {
                    payload.after = Some(*id);
                }
            }
            None => payload.off = payload.off.saturating_add(kept as u64),
        }
        self.cursors.encode(&payload)
    }

    pub(super) fn ttl_seconds(&self) -> u64 {
        self.cursors.ttl().as_secs()
    }

    /// Give the scan its live-cursor slot, once a token of it is handed out.
    /// Refused when the scan is new and the connection is at its cursor cap.
    pub(super) fn register(&self) -> Result<(), McpError> {
        self.cursors
            .register(&self.start.cid, self.opens_scan, self.start.iat)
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

/// The page the budget shaper works on: the call that produced it and the
/// scan position of its rows.
pub(super) struct PageSource<'a> {
    pub(super) tool: &'a str,
    pub(super) args: &'a Value,
    pub(super) rows: PageRows<'a>,
}

#[cfg(test)]
mod tests;
