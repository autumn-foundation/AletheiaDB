//! Volatility shift: is this kind of fact changing faster than it used to?
//!
//! Every other half-life read pools a cohort's whole history, so it assumes that
//! facts keep changing at the rate they always did.
//! [`volatility_shift`](super::AletheiaDB::volatility_shift) tests that: it cuts
//! valid time at a split and compares the two sides.
//!
//! Changes per day on each side would mislead, because many facts are likeliest
//! to change while they are new, and a cohort's facts are not equally old on both
//! sides. So only facts of equal age are compared (the log-rank test). A fact that
//! was alive across the split counts on each side for the ages it had there.
//!
//! The rules and their limits are in
//! `docs/plans/2026-12-27-volatility-shift.md`.

use std::time::Duration;

use super::recheck::{Lifespan, measure};
use super::{Cohort, CoverageScope, HalfLifeOptions, invalid_argument, micros_to_duration};
use crate::core::error::Result;
use crate::core::history::EntityHistory;
use crate::core::property::PropertyValue;
use crate::core::temporal::Timestamp;

/// The [`VolatilityShiftQuery::min_z`] when the caller sets none. When nothing
/// has shifted, about 1 answer in 100 passes it by chance.
pub const DEFAULT_MIN_Z: f64 = 2.576;

const DAY_MICROS: i64 = 86_400_000_000;

/// What to compare. See
/// [`AletheiaDB::volatility_shift`](super::AletheiaDB::volatility_shift).
#[derive(Debug, Clone)]
pub struct VolatilityShiftQuery {
    /// The kind of fact. For a label or edge type, the fact is the whole
    /// record; for a property, it is that property's value.
    pub cohort: Cohort,
    /// The valid time that ends the first period and starts the second. A change
    /// at exactly this time belongs to the first. Choose it for a reason other
    /// than how the changes look: the likeliest-looking split of a steady history
    /// also seems to be a shift.
    pub split: Timestamp,
    /// Start of the first period in valid time. `None` for all of history.
    pub from: Option<Timestamp>,
    /// End of the second period in valid time, included. `None` for now. Changes
    /// that are not recorded yet make the last days look calm, so leave out as
    /// many as this kind of fact takes to be recorded.
    pub to: Option<Timestamp>,
    /// How many standard errors from no difference count as a shift. Raise it to
    /// compare many cohorts at once.
    pub min_z: f64,
    /// Scan options. An `as_of_transaction_time` in the past gives the answer as
    /// it read then; one in the future reads as now. The comparison needs as much
    /// evidence as `min_events` changes give when both periods are equally large.
    pub options: HalfLifeOptions,
}

impl VolatilityShiftQuery {
    /// Compare `cohort` before and after `split`.
    #[must_use]
    pub fn new(cohort: Cohort, split: Timestamp) -> Self {
        Self {
            cohort,
            split,
            from: None,
            to: None,
            min_z: DEFAULT_MIN_Z,
            options: HalfLifeOptions::default(),
        }
    }

    /// Set [`from`](Self::from).
    #[must_use]
    pub const fn starting(mut self, from: Timestamp) -> Self {
        self.from = Some(from);
        self
    }

    /// Set [`to`](Self::to).
    #[must_use]
    pub const fn ending(mut self, to: Timestamp) -> Self {
        self.to = Some(to);
        self
    }

    /// Set [`min_z`](Self::min_z).
    #[must_use]
    pub const fn with_min_z(mut self, min_z: f64) -> Self {
        self.min_z = min_z;
        self
    }

    /// Set [`options`](Self::options).
    #[must_use]
    pub fn with_options(mut self, options: HalfLifeOptions) -> Self {
        self.options = options;
        self
    }
}

/// Whether the rate of change moved at the split.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShiftVerdict {
    /// Facts of equal age change more often after the split.
    Faster,
    /// Facts of equal age change less often after the split.
    Slower,
    /// The difference is no larger than chance would give. A small shift can
    /// still hide in it.
    NotShown,
    /// Too few changes to compare, or no facts of equal age on both sides.
    InsufficientData,
}

/// One side of the split.
#[derive(Debug, Clone, PartialEq)]
pub struct ShiftPeriod {
    /// Facts that stopped being true in this period.
    pub changes: usize,
    /// How many would have, had facts of each age changed equally often on both
    /// sides.
    pub expected: f64,
    /// Time that facts were watched in this period, added up over all of them.
    pub watched: Duration,
    /// The median time a fact survives at this period's rates. `None` with fewer
    /// than `min_events` changes, or if fewer than half would have changed by the
    /// greatest age seen.
    pub half_life: Option<Duration>,
    /// The most changes within any 24 hours. If it is most of `changes`, look for
    /// a bulk edit before believing the rate.
    pub busiest_day: usize,
}

/// The answer to a [`VolatilityShiftQuery`].
#[derive(Debug, Clone, PartialEq)]
pub struct VolatilityShift {
    /// Whether facts change faster or slower after the split.
    pub verdict: ShiftVerdict,
    /// How many times as often a fact changes after the split as one of the same
    /// age did before. `None` with insufficient data, or if nothing comparable
    /// changed before.
    pub rate_ratio: Option<f64>,
    /// The difference in standard errors, positive for faster. `None` with
    /// insufficient data.
    pub z: Option<f64>,
    /// The period up to the split.
    pub before: ShiftPeriod,
    /// The period after it.
    pub after: ShiftPeriod,
    /// Whether the scan stopped at the entity cap.
    pub sampled: bool,
    /// Entities left out because their first versions are no longer in the hot
    /// tier.
    pub entities_skipped: usize,
    /// Property values, or for a property cohort entities, left out because a
    /// crypto-shred erasure means they cannot be compared.
    pub erased: usize,
    /// Which storage tiers the scan covered.
    pub coverage: CoverageScope,
}

/// The stretches of fact lifetimes that fall in one period, as ages.
#[derive(Debug, Default)]
pub(super) struct Side {
    /// Age at which each fact came under watch.
    pub(super) entries: Vec<i64>,
    /// Age at which each stopped being watched, whether or not it changed.
    pub(super) exits: Vec<i64>,
    /// The exits that were changes.
    pub(super) changes: Vec<i64>,
    /// Valid time of each change.
    pub(super) changed_at: Vec<i64>,
    pub(super) watched: Duration,
}

impl Side {
    /// Add the part of a lifespan that falls in the period `(from, to]`.
    pub(super) fn add(&mut self, lifespan: &Lifespan, from: i64, to: i64) {
        let since = lifespan.since.wallclock();
        let end = since.saturating_add(lifespan.observed.duration_micros);
        // What nobody had recorded yet could not be seen to change: the value
        // first recorded is the one that had lasted until then.
        let start = since.max(lifespan.recorded.wallclock()).max(from);
        let stop = end.min(to);
        if start >= stop {
            return;
        }
        self.entries.push(start.saturating_sub(since));
        self.exits.push(stop.saturating_sub(since));
        self.watched = self
            .watched
            .saturating_add(micros_to_duration(stop.saturating_sub(start)));
        if !lifespan.observed.censored && end <= to {
            self.changes.push(stop.saturating_sub(since));
            self.changed_at.push(end);
        }
    }

    pub(super) fn sort(&mut self) {
        self.entries.sort_unstable();
        self.exits.sort_unstable();
        self.changes.sort_unstable();
        self.changed_at.sort_unstable();
    }

    /// Facts under watch just before `age`.
    pub(super) fn at_risk(&self, age: i64) -> usize {
        // An exit is later than its entry, so this takes away only facts counted.
        self.entries.partition_point(|&e| e < age) - self.exits.partition_point(|&e| e < age)
    }

    pub(super) fn changes_at(&self, age: i64) -> usize {
        self.changes.partition_point(|&c| c <= age) - self.changes.partition_point(|&c| c < age)
    }

    /// The age by which half of the facts have changed at this side's rates.
    fn median(&self) -> Option<i64> {
        let mut survival = 1.0;
        self.changes.chunk_by(|a, b| a == b).find_map(|tied| {
            survival *= 1.0 - tied.len() as f64 / self.at_risk(tied[0]) as f64;
            (survival <= 0.5).then_some(tied[0])
        })
    }

    fn busiest_day(&self) -> usize {
        let within_a_day = |(i, &first): (usize, &i64)| {
            let end = first.saturating_add(DAY_MICROS);
            self.changed_at.partition_point(|&t| t < end) - i
        };
        self.changed_at
            .iter()
            .enumerate()
            .map(within_a_day)
            .max()
            .unwrap_or(0)
    }

    fn report(&self, expected: f64, min_events: usize) -> ShiftPeriod {
        let enough = self.changes.len() >= min_events;
        ShiftPeriod {
            changes: self.changes.len(),
            expected,
            watched: self.watched,
            half_life: self.median().filter(|_| enough).map(micros_to_duration),
            busiest_day: self.busiest_day(),
        }
    }
}

/// Two sides compared at every age at which something changed.
#[derive(Debug, Default)]
struct Comparison {
    /// Changes expected on each side if it made no difference.
    expected_before: f64,
    expected_after: f64,
    /// Variance of the number of changes after the split, given the totals.
    variance: f64,
    /// Mantel-Haenszel weights; their quotient is the rate ratio.
    more_after: f64,
    more_before: f64,
}

/// The log-rank test. Both sides must be sorted.
fn compare(before: &Side, after: &Side) -> Comparison {
    let mut ages = [&before.changes[..], &after.changes[..]].concat();
    ages.sort_unstable();
    let mut sum = Comparison::default();
    for tied in ages.chunk_by(|a, b| a == b) {
        // Counts, far below the 2^53 an f64 holds exactly.
        let changed = tied.len() as f64;
        let changed_after = after.changes_at(tied[0]) as f64;
        let risk_after = after.at_risk(tied[0]) as f64;
        // At least one, the fact that changed.
        let risk = before.at_risk(tied[0]) as f64 + risk_after;
        let (share_before, share_after) = (1.0 - risk_after / risk, risk_after / risk);

        sum.expected_before += changed * share_before;
        sum.expected_after += changed * share_after;
        if risk > 1.0 {
            sum.variance += changed * share_before * share_after * (risk - changed) / (risk - 1.0);
        }
        sum.more_after += changed_after * share_before;
        sum.more_before += (changed - changed_after) * share_after;
    }
    sum
}

/// Collects one entity at a time, then compares the periods.
pub(super) struct Comparer<'q> {
    query: &'q VolatilityShiftQuery,
    /// End of the second period.
    to: i64,
    before: Side,
    after: Side,
    pub(super) sampled: bool,
    pub(super) entities_skipped: usize,
    erased: usize,
}

impl<'q> Comparer<'q> {
    pub(super) fn new(query: &'q VolatilityShiftQuery, now: i64) -> Result<Self> {
        let split = query.split.wallclock();
        let to = query.to.map_or(now, |t| t.wallclock());
        if to > now {
            return Err(invalid_argument(
                "to",
                "to must not be after the time of the analysis",
            ));
        }
        if split >= to {
            return Err(invalid_argument(
                "split",
                "split must be before the end of the second period",
            ));
        }
        if query.from.is_some_and(|from| from.wallclock() >= split) {
            return Err(invalid_argument("from", "from must be before split"));
        }
        if !(query.min_z.is_finite() && query.min_z > 0.0) {
            return Err(invalid_argument("min_z", "min_z must be a positive number"));
        }
        Ok(Self {
            query,
            to,
            before: Side::default(),
            after: Side::default(),
            sampled: false,
            entities_skipped: 0,
            erased: 0,
        })
    }

    /// Add one entity's complete history. `is_erased` marks a value that can no
    /// longer be compared.
    pub(super) fn add(
        &mut self,
        mut history: EntityHistory,
        is_erased: impl Fn(&PropertyValue) -> bool,
    ) {
        if let Some(as_of) = self.query.options.as_of_transaction_time {
            history
                .versions
                .retain(|v| v.temporal.transaction_time().start() <= as_of);
        }
        let measured = measure(&history.versions, &self.query.cohort, self.to, is_erased);
        self.erased += measured.erased;
        let from = self.query.from.map_or(i64::MIN, |t| t.wallclock());
        let split = self.query.split.wallclock();
        for lifespan in &measured.lifespans {
            self.before.add(lifespan, from, split);
            self.after.add(lifespan, split, self.to);
        }
    }

    pub(super) fn finish(mut self) -> VolatilityShift {
        self.before.sort();
        self.after.sort();
        let min_events = self.query.options.min_events;
        let found = compare(&self.before, &self.after);
        // n changes split evenly have variance n / 4. A lopsided comparison has
        // less for the same n, and one with no ages in common has none.
        let enough = found.variance >= min_events as f64 / 4.0;
        let changes = self.after.changes.len() as f64;
        let z = enough.then(|| (changes - found.expected_after) / found.variance.sqrt());
        VolatilityShift {
            verdict: match z {
                None => ShiftVerdict::InsufficientData,
                Some(z) if z >= self.query.min_z => ShiftVerdict::Faster,
                Some(z) if z <= -self.query.min_z => ShiftVerdict::Slower,
                Some(_) => ShiftVerdict::NotShown,
            },
            rate_ratio: (enough && found.more_before > 0.0)
                .then(|| found.more_after / found.more_before),
            z,
            before: self.before.report(found.expected_before, min_events),
            after: self.after.report(found.expected_after, min_events),
            sampled: self.sampled,
            entities_skipped: self.entities_skipped,
            erased: self.erased,
            coverage: CoverageScope::hot_only(),
        }
    }
}

#[cfg(test)]
mod tests;
