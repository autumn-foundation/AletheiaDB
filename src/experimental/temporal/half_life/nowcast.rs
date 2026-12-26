//! Nowcast: how many facts began in a window, counting those not recorded yet.
//!
//! Joins the two time axes. The lag from a fact's valid start to its first
//! record says how late this kind of fact tends to arrive, so
//! [`nowcast`](super::AletheiaDB::nowcast) can read a recent count for what it
//! is: the part that has been heard so far.
//!
//! The lags on record are a biased sample. A fact that began yesterday is only
//! there if it took less than a day, so recent facts make the lag look short.
//! [`LagCurve`] corrects for that (right truncation) the way
//! [`KmCurve`](super::KmCurve) corrects for facts that have not ended yet.
//!
//! The rules and their limits are in `docs/plans/2026-12-26-nowcast.md`.

use std::collections::BTreeMap;
use std::time::Duration;

use super::recheck::same_value;
use super::{Cohort, CoverageScope, HalfLifeOptions, invalid_argument, micros_to_duration};
use crate::core::error::Result;
use crate::core::history::EntityHistory;
use crate::core::property::PropertyValue;
use crate::core::temporal::Timestamp;

/// The [`NowcastQuery::settled_share`] when the caller sets none.
pub const DEFAULT_SETTLED_SHARE: f64 = 0.95;

/// What to count. See [`AletheiaDB::nowcast`](super::AletheiaDB::nowcast).
#[derive(Debug, Clone)]
pub struct NowcastQuery {
    /// The kind of fact. For a label or edge type, a fact begins when a record
    /// does; for a property, whenever its value changes.
    pub cohort: Cohort,
    /// Start of the window in valid time, included.
    pub from: Timestamp,
    /// End of the window in valid time, excluded.
    pub to: Timestamp,
    /// The share of facts that must have arrived for the window to count as
    /// settled. Greater than 0, at most 1.
    pub settled_share: f64,
    /// Scan options. An `as_of_transaction_time` in the past gives the nowcast
    /// as it read then, to compare with what was recorded since; one in the
    /// future reads as now. `min_events` is how many facts must be old enough to
    /// have shown a lag before that lag is measured.
    pub options: HalfLifeOptions,
}

impl NowcastQuery {
    /// Count the facts of `cohort` that began in `[from, to)`.
    #[must_use]
    pub fn new(cohort: Cohort, from: Timestamp, to: Timestamp) -> Self {
        Self {
            cohort,
            from,
            to,
            settled_share: DEFAULT_SETTLED_SHARE,
            options: HalfLifeOptions::default(),
        }
    }

    /// Set [`settled_share`](Self::settled_share).
    #[must_use]
    pub const fn with_settled_share(mut self, share: f64) -> Self {
        self.settled_share = share;
        self
    }

    /// Set [`options`](Self::options).
    #[must_use]
    pub const fn with_options(mut self, options: HalfLifeOptions) -> Self {
        self.options = options;
        self
    }

    pub(super) fn validate(&self, now: i64) -> Result<()> {
        if self.from >= self.to {
            return Err(invalid_argument("from", "from must be before to"));
        }
        if self.to.wallclock() > now {
            return Err(invalid_argument(
                "to",
                "to must not be after the time of the analysis",
            ));
        }
        if !(self.settled_share > 0.0 && self.settled_share <= 1.0) {
            return Err(invalid_argument(
                "settled_share",
                "settled_share must be greater than 0 and at most 1",
            ));
        }
        Ok(())
    }
}

/// How long facts take to be recorded: the share recorded within each lag.
///
/// Relative to the facts recorded within [`Nowcast::horizon`]. Nothing is known
/// of those that take longer.
#[derive(Debug, Clone, PartialEq)]
pub struct LagCurve {
    /// `(lag_micros, share)` at each lag seen, ascending. The last share is 1.
    pub steps: Vec<(i64, f64)>,
}

impl LagCurve {
    /// The share of facts recorded within `age` microseconds of their start.
    #[must_use]
    pub fn heard_within(&self, age: i64) -> f64 {
        let passed = self.steps.partition_point(|&(lag, _)| lag <= age);
        passed.checked_sub(1).map_or(0.0, |last| self.steps[last].1)
    }

    /// The shortest lag, in microseconds, within which `share` of the facts are
    /// recorded.
    #[must_use]
    pub fn lag_for(&self, share: f64) -> Option<i64> {
        let step = self.steps.partition_point(|&(_, s)| s < share);
        self.steps.get(step).map(|&(lag, _)| lag)
    }

    /// The shortest lag any share of the facts is known to make.
    fn shortest(&self) -> Option<i64> {
        self.steps.iter().find(|s| s.1 > 0.0).map(|s| s.0)
    }
}

/// How many facts began in the window, counting those still on their way.
#[derive(Debug, Clone, PartialEq)]
pub struct NowcastEstimate {
    /// The estimated count. Never less than [`Nowcast::recorded`].
    pub expected: f64,
    /// Standard error of `expected`, taking the lag curve as exact. The real
    /// error is larger when the curve comes from few facts.
    pub std_error: f64,
    /// End of the part of the window that `expected` corrects, excluded. Earlier
    /// than the window's end if no fact is ever recorded that soon: a fact after
    /// this counts only if it is on record.
    pub measured_to: Timestamp,
}

/// The answer to a [`NowcastQuery`].
#[derive(Debug, Clone, PartialEq)]
pub struct Nowcast {
    /// Facts on record that began in the window.
    pub recorded: usize,
    /// The corrected count. `None` if the lag is not known, if no fact is ever
    /// recorded as soon as this window asks, or if nothing is recorded and
    /// something could still be on its way.
    pub estimate: Option<NowcastEstimate>,
    /// When [`NowcastQuery::settled_share`] of the facts in the window will have
    /// been recorded. In the past if they have been.
    pub settled_at: Option<Timestamp>,
    /// How long facts of this kind take to be recorded. `None` if fewer than
    /// `min_events` can tell.
    pub lags: Option<LagCurve>,
    /// The longest lag that could be measured: `min_events` facts are at least
    /// this old.
    pub horizon: Option<Duration>,
    /// Facts that began after the first record of this kind, whose lags say how
    /// late facts arrive.
    pub learned_from: usize,
    /// Of those, facts that took longer than the horizon. They are left out of
    /// the curve and never corrected for.
    pub beyond_horizon: usize,
    /// Facts older than the first record of this kind. They were loaded, not
    /// late, so they say nothing about the lag.
    pub predating: usize,
    /// Whether the scan stopped at the entity cap. If so, every count here is
    /// too low.
    pub sampled: bool,
    /// Entities left out because their first versions are no longer in the hot
    /// tier.
    pub entities_skipped: usize,
    /// Entities left out because a crypto-shred erasure means their values
    /// cannot be compared.
    pub erased: usize,
    /// Which storage tiers the scan covered.
    pub coverage: CoverageScope,
}

/// A fact on record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Arrival {
    /// Valid time at which it began.
    began: Timestamp,
    /// Transaction time of the first write that said so.
    recorded: Timestamp,
}

impl Arrival {
    /// Zero for a fact recorded before it began.
    fn lag(&self) -> i64 {
        self.recorded
            .wallclock()
            .saturating_sub(self.began.wallclock())
            .max(0)
    }

    /// Time since it began. A fact on record has had time for its own lag, even
    /// if the clock was read before a concurrent write.
    fn age(&self, now: i64) -> i64 {
        now.saturating_sub(self.began.wallclock()).max(self.lag())
    }
}

/// The facts in one entity's history: the record itself, or each change to
/// `key`.
fn arrivals(history: &EntityHistory, key: Option<&str>, as_of: Option<Timestamp>) -> Vec<Arrival> {
    let mut first_said: BTreeMap<Timestamp, Timestamp> = BTreeMap::new();
    // The state the next write is applied to. Updates are patches, so a value
    // shared with it was carried over, not stated.
    let mut head: Option<(Timestamp, Option<&PropertyValue>)> = None;
    let mut gone_from = None;
    for version in &history.versions {
        let recorded = version.temporal.transaction_time().start();
        if as_of.is_some_and(|t| recorded > t) {
            break;
        }
        let valid = version.temporal.valid_time();
        let value = key.and_then(|k| version.properties.get(k));
        let begins = match (key, head) {
            (_, None) => key.is_none() || value.is_some(),
            (None, Some(_)) => false,
            (Some(_), Some((_, held))) => value.is_some() && !same_value(held, value),
        };
        if begins {
            first_said.entry(valid.start()).or_insert(recorded);
        }
        if head.is_none_or(|(start, _)| start <= valid.start()) {
            // A closed interval is a deletion or a retraction, unless it is a
            // backfill, which ends where a later write begins.
            if valid.is_closed() {
                gone_from = Some(valid.end());
                break;
            }
            head = Some((valid.start(), value));
        }
    }
    first_said
        .into_iter()
        // What was taken back from its own start never began.
        .filter(|&(began, _)| gone_from.is_none_or(|end| began < end))
        .map(|(began, recorded)| Arrival { began, recorded })
        .collect()
}

/// The lag curve of facts given as `(lag, age)`, each with `lag <= age`.
///
/// The product-limit estimator for right-truncated data (Lynden-Bell): of the
/// facts old enough to have shown a lag `l` and recorded within it, the share
/// that took exactly `l`. The product of the rest, from the longest lag down, is
/// the share recorded sooner.
fn lag_curve(facts: &[(i64, i64)]) -> LagCurve {
    let mut lags: Vec<i64> = facts.iter().map(|f| f.0).collect();
    let mut ages: Vec<i64> = facts.iter().map(|f| f.1).collect();
    lags.sort_unstable();
    ages.sort_unstable();

    let mut steps = Vec::new();
    let mut share = 1.0;
    let mut within = lags.len();
    while let Some(&lag) = within.checked_sub(1).and_then(|last| lags.get(last)) {
        let sooner = lags.partition_point(|&l| l < lag);
        // A fact younger than `lag` was recorded sooner than `lag`, so this
        // takes away only facts counted in `within`.
        let at_risk = within - ages.partition_point(|&a| a < lag);
        steps.push((lag, share));
        // Counts, far below the 2^53 an f64 holds exactly.
        share *= 1.0 - (within - sooner) as f64 / at_risk as f64;
        within = sooner;
    }
    steps.reverse();
    LagCurve { steps }
}

/// Collects one entity at a time, then counts them all.
pub(super) struct Caster<'q> {
    query: &'q NowcastQuery,
    now: i64,
    arrivals: Vec<Arrival>,
    pub(super) sampled: bool,
    pub(super) entities_skipped: usize,
    erased: usize,
}

impl<'q> Caster<'q> {
    pub(super) const fn new(query: &'q NowcastQuery, now: i64) -> Self {
        Self {
            query,
            now,
            arrivals: Vec::new(),
            sampled: false,
            entities_skipped: 0,
            erased: 0,
        }
    }

    /// Add one entity's complete history. `is_erased` marks a value that can no
    /// longer be compared.
    pub(super) fn add(
        &mut self,
        history: &EntityHistory,
        is_erased: impl Fn(&PropertyValue) -> bool,
    ) {
        let key = match &self.query.cohort {
            Cohort::NodeProperty { key, .. } => Some(key.as_str()),
            Cohort::NodeLabel(_) | Cohort::EdgeType(_) => None,
        };
        let mut values = history
            .versions
            .iter()
            .filter_map(|v| v.properties.get(key?));
        if values.any(is_erased) {
            self.erased += 1;
            return;
        }
        let as_of = self.query.options.as_of_transaction_time;
        self.arrivals.extend(arrivals(history, key, as_of));
    }

    pub(super) fn finish(self) -> Result<Nowcast> {
        let Self { query, now, .. } = self;
        let first_record = self.arrivals.iter().map(|a| a.recorded.wallclock()).min();
        // A fact that begins later than now is a plan, and no lag yet.
        let (late, predating): (Vec<&Arrival>, Vec<&Arrival>) = self
            .arrivals
            .iter()
            .filter(|a| a.began.wallclock() <= now)
            .partition(|a| Some(a.began.wallclock()) >= first_record);

        let mut facts: Vec<_> = late.iter().map(|a| (a.lag(), a.age(now))).collect();
        facts.sort_unstable_by_key(|&(_, age)| std::cmp::Reverse(age));
        let horizon = facts.get(query.options.min_events - 1).map(|f| f.1);
        let learned_from = facts.len();
        facts.retain(|&(lag, _)| horizon.is_none_or(|h| lag <= h));
        let beyond_horizon = learned_from - facts.len();
        let lags = horizon.map(|_| lag_curve(&facts));

        let window: Vec<_> = self
            .arrivals
            .iter()
            .filter(|a| query.from <= a.began && a.began < query.to)
            .collect();
        let estimate = match (&lags, horizon) {
            (Some(curve), Some(horizon)) => self.estimate(&window, curve, horizon)?,
            _ => None,
        };
        let settled_at = lags
            .as_ref()
            .and_then(|curve| {
                query
                    .to
                    .wallclock()
                    .checked_add(curve.lag_for(query.settled_share)?)
            })
            // A date past the end of representable time is no date.
            .and_then(|t| Timestamp::new(t, 0).ok());
        Ok(Nowcast {
            recorded: window.len(),
            estimate,
            settled_at,
            lags,
            horizon: horizon.map(micros_to_duration),
            learned_from,
            beyond_horizon,
            predating: predating.len(),
            sampled: self.sampled,
            entities_skipped: self.entities_skipped,
            erased: self.erased,
            coverage: CoverageScope::hot_only(),
        })
    }

    /// Count each recorded fact for all those of its age: if a third of them
    /// are recorded this soon, it stands for three.
    fn estimate(
        &self,
        window: &[&Arrival],
        curve: &LagCurve,
        horizon: i64,
    ) -> Result<Option<NowcastEstimate>> {
        let Some(shortest) = curve.shortest() else {
            return Ok(None);
        };
        // The first moment too recent for any fact to be on record.
        let blind_from = self.now.saturating_sub(shortest).saturating_add(1);
        let measured_to = if self.query.to.wallclock() <= blind_from {
            self.query.to
        } else {
            Timestamp::new(blind_from, 0)?
        };
        if measured_to <= self.query.from {
            return Ok(None);
        }
        let youngest = self.now - measured_to.wallclock() + 1;
        if window.is_empty() && curve.heard_within(youngest) < 1.0 {
            return Ok(None);
        }

        let (mut expected, mut variance) = (0.0, 0.0);
        for fact in window {
            let heard = curve.heard_within(fact.age(self.now));
            if fact.began >= measured_to || fact.lag() > horizon {
                expected += 1.0;
            } else {
                expected += 1.0 / heard;
                variance += (1.0 - heard) / (heard * heard);
            }
        }
        Ok(Some(NowcastEstimate {
            expected,
            std_error: f64::sqrt(variance),
            measured_to,
        }))
    }
}

#[cfg(test)]
mod tests;
