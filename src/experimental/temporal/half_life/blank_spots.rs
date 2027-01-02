//! Blank spots: what should be on record by now, and is not?
//!
//! The other half-life reads judge the facts that are there. This one looks for
//! those that are missing. Most people get an email within two days of being
//! added; one was added a month ago and has none. Nobody wrote anything wrong, so
//! no read of what is stored shows it.
//!
//! [`blank_spots`](super::AletheiaDB::blank_spots) learns from the history of a
//! cohort how soon each property is usually recorded, and lists the records that
//! are past that age without it. A record that is still young is not blamed, and
//! does not count against the property either.
//!
//! All ages here are in transaction time: the question is when the database
//! learned something, not since when it was true.
//!
//! The rules and their limits are in `docs/plans/2027-01-02-blank-spots.md`.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use super::{
    Cohort, CoverageScope, DEFAULT_STALENESS_LIMIT, HalfLifeOptions, invalid_argument,
    micros_to_duration,
};
use crate::core::error::Result;
use crate::core::history::{EntityHistory, VersionInfo};
use crate::core::id::EntityId;
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::namespace::is_reserved_property_key;
use crate::core::temporal::Timestamp;

/// The [`BlankSpotQuery::min_share`] when the caller sets none.
pub const DEFAULT_EXPECTED_SHARE: f64 = 0.9;

/// Shares this close are equal: they are sums of many fractions.
const ROUNDING: f64 = 1e-9;

/// What to look for. See
/// [`AletheiaDB::blank_spots`](super::AletheiaDB::blank_spots).
#[derive(Debug, Clone)]
pub struct BlankSpotQuery {
    /// Whose properties to look at: all those of a label or edge type, or one.
    pub cohort: Cohort,
    /// A property is expected from the age by which this share of the records has
    /// it. Between 0 and 1, both excluded.
    pub min_share: f64,
    /// Leave out records first written before this transaction time: they teach
    /// nothing and are not listed. For a property that came into use, or went out
    /// of it, at a known moment.
    pub since: Option<Timestamp>,
    /// Most blank spots listed. The counts cover all of them.
    pub limit: usize,
    /// Scan options. An `as_of_transaction_time` in the past gives the answer as
    /// it read then; one in the future reads as now. `min_events` is how many
    /// records must have been watched to an age to learn from it.
    pub options: HalfLifeOptions,
}

impl BlankSpotQuery {
    /// The blank spots in `cohort`, at [`DEFAULT_EXPECTED_SHARE`].
    #[must_use]
    pub fn new(cohort: Cohort) -> Self {
        Self {
            cohort,
            min_share: DEFAULT_EXPECTED_SHARE,
            since: None,
            limit: DEFAULT_STALENESS_LIMIT,
            options: HalfLifeOptions::default(),
        }
    }

    /// Set [`min_share`](Self::min_share).
    #[must_use]
    pub const fn with_min_share(mut self, min_share: f64) -> Self {
        self.min_share = min_share;
        self
    }

    /// Set [`since`](Self::since).
    #[must_use]
    pub const fn with_since(mut self, since: Timestamp) -> Self {
        self.since = Some(since);
        self
    }

    /// Set [`limit`](Self::limit).
    #[must_use]
    pub const fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Set [`options`](Self::options).
    #[must_use]
    pub fn with_options(mut self, options: HalfLifeOptions) -> Self {
        self.options = options;
        self
    }
}

/// A property that records of the cohort usually have.
#[derive(Debug, Clone, PartialEq)]
pub struct ExpectedProperty {
    /// The property.
    pub property: String,
    /// The age by which at least [`BlankSpotQuery::min_share`] of the records have
    /// it. Zero if they are usually created with it.
    pub within: Duration,
    /// The share of records that get it in the end, as far as was watched.
    pub share: f64,
    /// Records that were ever given it.
    pub recorded: usize,
    /// Records past the age that were never given it, listed or not.
    pub missing: usize,
}

/// A property that should be on record by now, and is not.
#[derive(Debug, Clone, PartialEq)]
pub struct BlankSpot {
    /// The node or edge.
    pub entity: EntityId,
    /// The property it was never given.
    pub property: String,
    /// When the entity was first recorded.
    pub recorded_at: Timestamp,
    /// When the property was to be expected: [`ExpectedProperty::within`] later.
    pub due_at: Timestamp,
    /// The share of records that have the property by the age of this one.
    pub share: f64,
}

/// The answer to a [`BlankSpotQuery`].
#[derive(Debug, Clone, PartialEq)]
pub struct BlankSpots {
    /// The blank spots, largest share first and then latest due first, up to the
    /// query's limit.
    pub items: Vec<BlankSpot>,
    /// Blank spots, listed or not.
    pub total: usize,
    /// What the records of this cohort usually have, by name.
    pub expected: Vec<ExpectedProperty>,
    /// Records this was learned from.
    pub records: usize,
    /// Whether the scan stopped at the entity cap.
    pub sampled: bool,
    /// Entities left out because their first versions cannot be read.
    pub entities_skipped: usize,
    /// Which storage tiers the scan covered.
    pub coverage: CoverageScope,
}

/// One entity of the cohort.
struct Record {
    entity: EntityId,
    recorded_at: Timestamp,
    /// Age at which it was last watched: now, or when it was deleted.
    watched: i64,
    gone: bool,
}

/// When one property was first given to one record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Arrival {
    /// Index of the record.
    record: usize,
    /// Age of the record then.
    age: i64,
}

/// The share of records that have a property, by each age at which one got it.
/// Ascending in both.
///
/// This is one less the usual survival estimate, with the property still missing
/// as what survives. It stops at the last age that `min_records` were watched to.
/// `watched` holds the last watched age of every record, and `arrived` that of
/// the records with the property; both ascending, as are `ages`.
fn shares(ages: &[i64], arrived: &[i64], watched: &[i64], min_records: usize) -> Vec<(i64, f64)> {
    let before = |sorted: &[i64], age: i64| sorted.partition_point(|&a| a < age);
    let mut share = 0.0;
    let mut steps = Vec::new();
    for tied in ages.chunk_by(|a, b| a == b) {
        let age = tied[0];
        // Watched to this age, less those of them that had it already.
        let without =
            watched.len() - before(watched, age) - (before(ages, age) - before(arrived, age));
        if without < min_records {
            break;
        }
        // Counts, far below the 2^53 an f64 holds exactly.
        share += (1.0 - share) * tied.len() as f64 / without as f64;
        steps.push((age, share));
    }
    steps
}

/// Index of the version that deleted or retracted the entity, if one did.
fn gone_at(versions: &[VersionInfo]) -> Option<usize> {
    let mut head = None;
    versions.iter().position(|version| {
        let valid = version.temporal.valid_time();
        let at_head = head.is_none_or(|h| h <= valid.start());
        if at_head {
            head = Some(valid.start());
        }
        // A backfill is closed too, but starts before the head.
        at_head && valid.is_closed()
    })
}

/// Collects one entity at a time, then compares them.
pub(super) struct Finder<'q> {
    query: &'q BlankSpotQuery,
    now: i64,
    records: Vec<Record>,
    arrivals: HashMap<InternedString, Vec<Arrival>>,
    pub(super) sampled: bool,
    pub(super) entities_skipped: usize,
}

impl<'q> Finder<'q> {
    pub(super) fn new(query: &'q BlankSpotQuery, now: i64) -> Result<Self> {
        if !(query.min_share > 0.0 && query.min_share < 1.0) {
            return Err(invalid_argument(
                "min_share",
                "min_share must be greater than 0 and less than 1",
            ));
        }
        if query.limit == 0 {
            return Err(invalid_argument("limit", "limit must be greater than 0"));
        }
        Ok(Self {
            query,
            now,
            records: Vec::new(),
            arrivals: HashMap::new(),
            sampled: false,
            entities_skipped: 0,
        })
    }

    /// Add one entity's complete history.
    pub(super) fn add(&mut self, entity: EntityId, history: &EntityHistory) {
        let recorded = |v: &VersionInfo| v.temporal.transaction_time().start();
        let as_of = self.query.options.as_of_transaction_time;
        // Oldest record first.
        let visible = history
            .versions
            .partition_point(|v| as_of.is_none_or(|t| recorded(v) <= t));
        let versions = &history.versions[..visible];
        let Some(recorded_at) = versions.first().map(recorded) else {
            return;
        };
        if self.query.since.is_some_and(|since| recorded_at < since) {
            return;
        }
        let age_at = |micros: i64| micros.saturating_sub(recorded_at.wallclock()).max(0);

        let gone = gone_at(versions);
        let record = self.records.len();
        for version in versions {
            let age = age_at(recorded(version).wallclock());
            for (key, _) in version.properties.iter() {
                let arrivals = self.arrivals.entry(*key).or_default();
                if arrivals.last().is_none_or(|last| last.record != record) {
                    arrivals.push(Arrival { record, age });
                }
            }
        }
        let until = gone.map_or(self.now, |i| recorded(&versions[i]).wallclock());
        self.records.push(Record {
            entity,
            recorded_at,
            watched: age_at(until),
            gone: gone.is_some(),
        });
    }

    /// The properties to look at, by name. Engine bookkeeping is not one.
    fn properties(&mut self) -> BTreeMap<String, Vec<Arrival>> {
        let only = match &self.query.cohort {
            Cohort::NodeProperty { key, .. } => Some(key.as_str()),
            Cohort::NodeLabel(_) | Cohort::EdgeType(_) => None,
        };
        std::mem::take(&mut self.arrivals)
            .into_iter()
            .filter_map(|(key, arrivals)| {
                let name = GLOBAL_INTERNER.resolve_with(key, |name| {
                    let wanted = only.map_or(!is_reserved_property_key(name), |k| k == name);
                    wanted.then(|| name.to_owned())
                })??;
                Some((name, arrivals))
            })
            .collect()
    }

    pub(super) fn finish(mut self) -> Result<BlankSpots> {
        let min_share = self.query.min_share - ROUNDING;
        let mut watched: Vec<i64> = self.records.iter().map(|r| r.watched).collect();
        watched.sort_unstable();

        let (mut items, mut expected) = (Vec::new(), Vec::new());
        for (property, arrivals) in self.properties() {
            let mut ages: Vec<i64> = arrivals.iter().map(|a| a.age).collect();
            ages.sort_unstable();
            let mut arrived: Vec<i64> = arrivals
                .iter()
                .map(|a| self.records[a.record].watched)
                .collect();
            arrived.sort_unstable();
            let steps = shares(&ages, &arrived, &watched, self.query.options.min_events);
            let Some(&(within, _)) = steps.iter().find(|&&(_, share)| share >= min_share) else {
                continue;
            };
            let share_by = |age: i64| {
                let passed = steps.partition_point(|&(a, _)| a <= age);
                passed.checked_sub(1).map_or(0.0, |i| steps[i].1)
            };

            let listed = items.len();
            for (index, record) in self.records.iter().enumerate() {
                // In the order the records were added.
                let has_it = || arrivals.binary_search_by_key(&index, |a| a.record).is_ok();
                if record.gone || record.watched < within || has_it() {
                    continue;
                }
                let due = record.recorded_at.wallclock().saturating_add(within);
                items.push(BlankSpot {
                    entity: record.entity,
                    property: property.clone(),
                    recorded_at: record.recorded_at,
                    due_at: Timestamp::new(due, 0)?,
                    share: share_by(record.watched),
                });
            }
            expected.push(ExpectedProperty {
                property,
                within: micros_to_duration(within),
                share: share_by(i64::MAX),
                recorded: arrivals.len(),
                missing: items.len() - listed,
            });
        }

        let total = items.len();
        items.sort_by(|a, b| {
            let rest = |s: &BlankSpot| (Reverse(s.due_at), s.entity);
            b.share
                .total_cmp(&a.share)
                .then_with(|| rest(a).cmp(&rest(b)))
                .then_with(|| a.property.cmp(&b.property))
        });
        items.truncate(self.query.limit);
        Ok(BlankSpots {
            items,
            total,
            expected,
            records: self.records.len(),
            sampled: self.sampled,
            entities_skipped: self.entities_skipped,
            coverage: CoverageScope::all_tiers(),
        })
    }
}

#[cfg(test)]
mod tests;
