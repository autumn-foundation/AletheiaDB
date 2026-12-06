//! Pure interval math for AQL temporal joins (Issue #3379).
//!
//! This module holds the *storage-free* semantic core behind AQL temporal
//! joins: given each participating entity's reconstructed **valid-time**
//! timeline (as believed at a pinned transaction time), it aligns them at
//! matching valid-time coordinates over a range, in one of two modes:
//!
//! * **event-aligned** ([`AlignMode::Events`]) — the SQL `ASOF JOIN` analog.
//!   For each version-change instant of a *driver* entity within the range,
//!   every participant is sampled at "its most recent state at or before that
//!   instant". One output row per driver event.
//! * **interval-overlap** ([`AlignMode::Overlap`]) — the piecewise maximal
//!   sub-intervals over the range during which *all* participants' states (and
//!   any gating edge) co-held constant, i.e. the intersection of the
//!   participating valid intervals. One output row per non-empty sub-interval.
//!
//! Keeping this logic separate from the executor iterator lets the subtle
//! half-open interval-boundary rules be exhaustively unit-tested without a
//! database — the CI correctness fixture (Issue #3379 AC6) lives in this
//! module's tests.
//!
//! # Boundary contract (falsifiable)
//!
//! All ranges and presence intervals are **half-open** `[from, to)`, matching
//! the storage model and the #3363 temporal-window convention. A change-point
//! or edge interval whose `valid_from` equals an alignment instant *starts*
//! that instant and is therefore **included** at it (a version does not
//! contribute to an instant strictly before its `valid_from`). A version at
//! exactly `to` is excluded from the range. No output row ever pairs states
//! that did not co-hold under this rule.

use crate::core::property::PropertyMap;

/// Hard cap on the number of alignment instants (event mode) or sub-interval
/// boundaries (overlap mode) a single join may generate, guarding against a
/// caller pairing a huge range with highly volatile entities.
pub const MAX_ALIGN_INSTANTS: usize = 100_000;

/// The temporal-join alignment mode (Issue #3379).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignMode {
    /// Event-aligned (ASOF): sample participants at each driver change-point.
    Events,
    /// Interval-overlap: piecewise sub-intervals where all states co-held.
    Overlap,
}

/// One believed change-point in an entity's valid-time timeline: the entity's
/// reconstructed state (`properties`) holds over the half-open valid interval
/// `[valid_from, valid_to)`. `valid_to == i64::MAX` marks an open (never
/// retracted / deleted) interval that holds until the next change-point (or
/// forever, for the last one); a finite `valid_to` marks a **closed** interval
/// (a retraction #3230, a delete tombstone, or a gap) after which the entity is
/// **absent** — the covering version stops contributing at `valid_to`.
#[derive(Debug, Clone)]
pub struct ChangePoint {
    /// Valid-time interval start, microseconds since epoch.
    pub valid_from: i64,
    /// Valid-time interval end (exclusive), microseconds since epoch;
    /// `i64::MAX` for an open interval. The entity is absent at/after this
    /// instant unless a later change-point re-establishes it.
    pub valid_to: i64,
    /// The version's reconstructed properties at this change-point.
    pub properties: PropertyMap,
}

/// A believed valid-time timeline for one participant entity: its change-points
/// sorted ascending and deduplicated by `valid_from` (latest belief wins — the
/// caller resolves same-instant supersession before constructing this).
#[derive(Debug, Clone, Default)]
pub struct Timeline {
    /// Ascending, `valid_from`-deduplicated change-points.
    pub changes: Vec<ChangePoint>,
}

impl Timeline {
    /// Build a timeline from unsorted change-points, sorting ascending by
    /// `valid_from`. Callers must have already resolved same-`valid_from`
    /// supersession (see the executor's believed-version reconstruction).
    #[must_use]
    pub fn from_changes(mut changes: Vec<ChangePoint>) -> Self {
        changes.sort_by_key(|c| c.valid_from);
        Timeline { changes }
    }

    /// Index of the version covering `instant`: the most recent change-point at
    /// or before `instant` (`valid_from <= instant`), **provided that
    /// change-point's valid interval still covers `instant`** (`instant <
    /// valid_to`). Returns `None` if the entity did not yet exist, or its
    /// covering version's valid interval has closed (a retraction / delete /
    /// valid-time gap): a closed or deleted node is **absent**, not present
    /// forever (Issue #3379 correctness — symmetric with the edge-gate path).
    #[must_use]
    pub fn sample_index_at(&self, instant: i64) -> Option<usize> {
        // changes is ascending; find the last one with valid_from <= instant.
        let idx = self.changes.iter().rposition(|c| c.valid_from <= instant)?;
        // Honor the covering version's closed valid_to: at/after it the entity
        // is absent (retraction #3230 / delete / gap before the next version).
        if instant >= self.changes[idx].valid_to {
            None
        } else {
            Some(idx)
        }
    }
}

/// A set of believed half-open valid intervals `[from, to)` during which a
/// gating edge is present (`to == i64::MAX` for an open interval). Used to gate
/// a participant that is reached via a relationship whose own validity changes
/// over the range (Issue #3379 AC2: edge validity honored at each instant).
#[derive(Debug, Clone, Default)]
pub struct PresenceIntervals {
    /// Half-open `[from, to)` intervals; may overlap/abut (union semantics).
    pub intervals: Vec<(i64, i64)>,
}

impl PresenceIntervals {
    /// Whether the gate is open at `instant` (some interval contains it).
    #[must_use]
    pub fn present_at(&self, instant: i64) -> bool {
        self.intervals
            .iter()
            .any(|(s, e)| instant >= *s && instant < *e)
    }
}

/// A participant in a temporal join: its own state timeline plus an optional
/// connecting-edge presence gate. The participant is considered *present* at an
/// instant iff it has a state sample there **and** its gate (if any) is open.
#[derive(Debug, Clone)]
pub struct Participant {
    /// The participant's believed valid-time state timeline.
    pub timeline: Timeline,
    /// Optional connecting-edge validity gate. `None` means ungated (e.g. the
    /// driver itself, or a participant bound by explicit id).
    pub gate: Option<PresenceIntervals>,
}

impl Participant {
    /// Construct an ungated participant from a timeline.
    #[must_use]
    pub fn ungated(timeline: Timeline) -> Self {
        Participant {
            timeline,
            gate: None,
        }
    }

    /// Whether the gate (if any) is open at `instant`.
    fn gate_open_at(&self, instant: i64) -> bool {
        self.gate.as_ref().is_none_or(|g| g.present_at(instant))
    }

    /// The sampled change-point index at `instant`, honoring the gate: `None`
    /// if the entity has no state at/before `instant` or the gate is closed.
    #[must_use]
    pub fn sample_index_at(&self, instant: i64) -> Option<usize> {
        if self.gate_open_at(instant) {
            self.timeline.sample_index_at(instant)
        } else {
            None
        }
    }

    /// Whether the participant is present (state + gate) at `instant`.
    #[must_use]
    pub fn present_at(&self, instant: i64) -> bool {
        self.sample_index_at(instant).is_some()
    }
}

/// The alignment coordinate stamped on each output row (Issue #3379 AC4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignCoordinate {
    /// Event-aligned: the single valid-time instant (microseconds since epoch).
    Instant(i64),
    /// Interval-overlap: the half-open `[from, to)` sub-interval it holds over.
    Interval {
        /// Inclusive start (microseconds since epoch).
        from: i64,
        /// Exclusive end (microseconds since epoch).
        to: i64,
    },
}

/// One aligned output row: the alignment coordinate plus, for each participant
/// (in participant order), the index of its sampled change-point, or `None`
/// when the participant was absent at that coordinate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlignedRow {
    /// The valid-time coordinate this row corresponds to.
    pub coordinate: AlignCoordinate,
    /// Per-participant sampled change-point index (`None` == absent).
    pub sample_index: Vec<Option<usize>>,
}

/// Errors from alignment. Mapped by the converter/executor to structured
/// [`crate::core::error::QueryError`]s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlignError {
    /// `to <= from`.
    EmptyRange,
    /// No participants were supplied.
    NoParticipants,
    /// The driver index is out of range for event-aligned mode.
    DriverOutOfRange,
    /// The range/volatility pair would generate more than
    /// [`MAX_ALIGN_INSTANTS`] instants or boundaries.
    TooManyInstants(usize),
}

/// Map an [`AlignError`] to the structured [`crate::core::error::Error`] the
/// executor/MCP surface renders (an `InvalidParameter` / `UnsupportedFeature`
/// [`crate::core::error::QueryError`]), mirroring the converter's
/// `window_error_to_query_error`. Produces a human-readable sentence rather
/// than a `Debug`-formatted enum (so the `TooManyInstants` cap names the
/// [`MAX_ALIGN_INSTANTS`] limit instead of surfacing `TooManyInstants(100001)`).
#[must_use]
pub(crate) fn align_error_to_query_error(err: AlignError) -> crate::core::error::Error {
    use crate::core::error::{Error, QueryError};
    let reason = match err {
        AlignError::EmptyRange => {
            "the valid-time range end must be strictly after the start".to_string()
        }
        AlignError::NoParticipants => {
            "a temporal join requires at least one participant entity".to_string()
        }
        AlignError::DriverOutOfRange => {
            "the event-aligned driver is not a bound participant in the pattern".to_string()
        }
        AlignError::TooManyInstants(n) => format!(
            "the valid-time range and entity volatility would generate {n} alignment \
             instants / boundaries, exceeding the limit of {MAX_ALIGN_INSTANTS}; narrow the \
             range or reduce the number of participants"
        ),
    };
    Error::Query(QueryError::InvalidParameter {
        parameter: "temporal join".to_string(),
        reason,
    })
}

/// Event-aligned join (Issue #3379, [`AlignMode::Events`]).
///
/// Emits one row per distinct driver change-point instant `T` with
/// `from <= T < to`, sampling every participant at its most recent state at or
/// before `T` (`None` == absent). The driver is always present at its own
/// event. Rows are in ascending instant order.
pub fn align_events(
    participants: &[Participant],
    driver: usize,
    from: i64,
    to: i64,
) -> Result<Vec<AlignedRow>, AlignError> {
    if participants.is_empty() {
        return Err(AlignError::NoParticipants);
    }
    if driver >= participants.len() {
        return Err(AlignError::DriverOutOfRange);
    }
    if to <= from {
        return Err(AlignError::EmptyRange);
    }

    // Distinct driver change-point instants in [from, to), ascending. The
    // driver timeline is already sorted+deduped, so a linear pass suffices.
    let mut instants: Vec<i64> = Vec::new();
    for cp in &participants[driver].timeline.changes {
        if cp.valid_from >= from && cp.valid_from < to {
            if instants.last() != Some(&cp.valid_from) {
                instants.push(cp.valid_from);
            }
            if instants.len() > MAX_ALIGN_INSTANTS {
                return Err(AlignError::TooManyInstants(instants.len()));
            }
        }
    }

    let rows = instants
        .into_iter()
        .map(|t| AlignedRow {
            coordinate: AlignCoordinate::Instant(t),
            sample_index: participants.iter().map(|p| p.sample_index_at(t)).collect(),
        })
        .collect();
    Ok(rows)
}

/// Interval-overlap join (Issue #3379, [`AlignMode::Overlap`]).
///
/// Computes the piecewise maximal sub-intervals tiling `[from, to)` at the
/// union of all participants' change-points and gating-edge boundaries within
/// the range, and emits one row per sub-interval **over which every participant
/// (state + gate) co-held** — sub-intervals where any participant is absent are
/// the empty-overlap gaps and are dropped. Each participant is sampled at the
/// sub-interval's left endpoint (constant across it by construction). Rows are
/// in ascending interval order.
pub fn align_overlap(
    participants: &[Participant],
    from: i64,
    to: i64,
) -> Result<Vec<AlignedRow>, AlignError> {
    if participants.is_empty() {
        return Err(AlignError::NoParticipants);
    }
    if to <= from {
        return Err(AlignError::EmptyRange);
    }

    // Boundary set: `from`, every participant change-point boundary in the
    // range (both `valid_from` — an appearance / value change — and a *closed*
    // `valid_to` — a retraction / delete / gap where the entity becomes
    // absent, Issue #3379), and every gating-edge interval boundary in
    // (from, to). A BTreeSet keeps them sorted and unique. The cap is checked
    // inside the inner loops so the boundary count is tightly bounded (matches
    // `align_events`).
    let mut boundaries: std::collections::BTreeSet<i64> = std::collections::BTreeSet::new();
    boundaries.insert(from);
    for p in participants {
        for cp in &p.timeline.changes {
            if cp.valid_from >= from && cp.valid_from < to {
                boundaries.insert(cp.valid_from);
                if boundaries.len() > MAX_ALIGN_INSTANTS {
                    return Err(AlignError::TooManyInstants(boundaries.len()));
                }
            }
            // A closed valid_to ends the entity's presence: split the tiling
            // there so the sub-interval after it is dropped (absent).
            if cp.valid_to > from && cp.valid_to < to {
                boundaries.insert(cp.valid_to);
                if boundaries.len() > MAX_ALIGN_INSTANTS {
                    return Err(AlignError::TooManyInstants(boundaries.len()));
                }
            }
        }
        if let Some(gate) = &p.gate {
            for (s, e) in &gate.intervals {
                if *s > from && *s < to {
                    boundaries.insert(*s);
                    if boundaries.len() > MAX_ALIGN_INSTANTS {
                        return Err(AlignError::TooManyInstants(boundaries.len()));
                    }
                }
                if *e > from && *e < to {
                    boundaries.insert(*e);
                    if boundaries.len() > MAX_ALIGN_INSTANTS {
                        return Err(AlignError::TooManyInstants(boundaries.len()));
                    }
                }
            }
        }
    }

    // Consecutive boundaries form sub-intervals [b_j, b_{j+1}); the final
    // sub-interval's end is `to`.
    let starts: Vec<i64> = boundaries.into_iter().collect();
    let mut rows = Vec::new();
    for (j, &s) in starts.iter().enumerate() {
        let e = starts.get(j + 1).copied().unwrap_or(to);
        // Sample every participant at the left endpoint; keep the sub-interval
        // only if ALL are present (co-hold), per the overlap contract.
        let sample_index: Vec<Option<usize>> =
            participants.iter().map(|p| p.sample_index_at(s)).collect();
        if sample_index.iter().all(Option::is_some) {
            rows.push(AlignedRow {
                coordinate: AlignCoordinate::Interval { from: s, to: e },
                sample_index,
            });
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests;
