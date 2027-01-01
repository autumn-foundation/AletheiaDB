//! Recheck schedule: which facts to check again, and when.
//!
//! Joins the cohort's survival curve and each fact's version history.
//! [`fact_freshness`](super::AletheiaDB::fact_freshness) scores a fact by its
//! age, so a ten-year-old address that was checked yesterday still reads as
//! stale. [`recheck_schedule`](super::AletheiaDB::recheck_schedule) asks the
//! conditional question: the fact was known true when it was last confirmed, so
//! how likely is it to have lasted since, and when does that fall to
//! [`RecheckQuery::floor`]? Writing a fact's value again confirms it and moves
//! its date.
//!
//! The rules and their limits are in
//! `docs/plans/2026-12-25-recheck-schedule.md`.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::{
    Cohort, DEFAULT_STALENESS_LIMIT, HalfLifeOptions, KmCurve, Observation, VolatilityStats,
    invalid_argument, same_value, summarize_with_curve,
};
use crate::core::error::Result;
use crate::core::history::{EntityHistory, VersionInfo};
use crate::core::id::EntityId;
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::lineage::LineageRef;
use crate::core::namespace::is_reserved_property_key;
use crate::core::property::PropertyValue;
use crate::core::temporal::Timestamp;

/// The [`RecheckQuery::floor`] when the caller sets none.
pub const DEFAULT_RECHECK_FLOOR: f64 = 0.8;

/// What to schedule. See [`AletheiaDB::recheck_schedule`](super::AletheiaDB::recheck_schedule).
#[derive(Debug, Clone)]
pub struct RecheckQuery {
    /// The kind of fact. For a label or edge type, the fact is the whole
    /// record; for a property, it is that property's value.
    pub cohort: Cohort,
    /// A fact is due once the probability that it is still true has fallen to
    /// this. Between 0 and 1, both excluded.
    pub floor: f64,
    /// Most facts listed. The counts cover every fact.
    pub limit: usize,
    /// Scan options. An `as_of_transaction_time` in the future is a forecast:
    /// what will be overdue then if nobody checks anything.
    pub options: HalfLifeOptions,
}

impl RecheckQuery {
    /// A schedule for `cohort` at [`DEFAULT_RECHECK_FLOOR`].
    #[must_use]
    pub fn new(cohort: Cohort) -> Self {
        Self {
            cohort,
            floor: DEFAULT_RECHECK_FLOOR,
            limit: DEFAULT_STALENESS_LIMIT,
            options: HalfLifeOptions::default(),
        }
    }

    /// Set [`floor`](Self::floor).
    #[must_use]
    pub const fn with_floor(mut self, floor: f64) -> Self {
        self.floor = floor;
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

    pub(super) fn validate(&self) -> Result<()> {
        if !(self.floor > 0.0 && self.floor < 1.0) {
            return Err(invalid_argument(
                "floor",
                "floor must be greater than 0 and less than 1",
            ));
        }
        if self.limit == 0 {
            return Err(invalid_argument("limit", "limit must be greater than 0"));
        }
        Ok(())
    }
}

/// One fact and when to check it again.
#[derive(Debug, Clone, PartialEq)]
pub struct RecheckItem {
    /// The fact, at the version that last confirmed it.
    pub fact: LineageRef,
    /// Valid time since which the fact has held.
    pub since: Timestamp,
    /// Transaction time of the write that last stated it.
    pub confirmed_at: Timestamp,
    /// Probability that it is still true, given that it was at `confirmed_at`.
    pub still_true: f64,
    /// When that probability reaches the floor. Overdue if in the past.
    pub due_at: Timestamp,
}

/// Facts of one kind in the order to check them.
#[derive(Debug, Clone, PartialEq)]
pub struct RecheckSchedule {
    /// Scheduled facts, earliest due first, up to the query's limit.
    pub items: Vec<RecheckItem>,
    /// Facts with a due date, listed or not.
    pub scheduled: usize,
    /// Of those, how many are due already.
    pub overdue: usize,
    /// Standing facts with no due date: the cohort has too little data, or too
    /// few of its facts have been seen to change at that age to tell.
    pub unscheduled: usize,
    /// The survival statistics the dates come from. Unlike in
    /// [`knowledge_half_life`](super::AletheiaDB::knowledge_half_life), a
    /// backdated correction does not end a lifespan here.
    pub stats: VolatilityStats,
    /// Entities left out because their first versions are no longer in the hot
    /// tier.
    pub entities_skipped: usize,
    /// Property values, or for a property cohort entities, left out because a
    /// crypto-shred erasure means they cannot be compared.
    pub erased: usize,
}

/// The fact that stands at the end of an entity's history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Standing {
    /// Valid time since which it has held.
    pub(super) since: Timestamp,
    /// Index of the version that last stated it.
    pub(super) confirmed_by: usize,
}

/// A run of time over which one fact held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Lifespan {
    /// Valid time at which it began.
    pub(super) since: Timestamp,
    /// Transaction time of the first write that dated a fact from `since`.
    pub(super) recorded: Timestamp,
    /// How long it lasted, or has lasted so far.
    pub(super) observed: Observation,
    /// Index of the version that last stated it.
    pub(super) stated_by: usize,
    /// Index of the version that says what took its place. `None` if it still
    /// stands, or ended only because the entity is gone.
    pub(super) changed_by: Option<usize>,
}

/// What one entity's history says about a cohort.
#[derive(Debug, Default)]
pub(super) struct Measured {
    pub(super) lifespans: Vec<Lifespan>,
    /// The fact that stands now, if any.
    pub(super) standing: Option<Standing>,
    /// Property values, or for a property cohort entities, left out because a
    /// crypto-shred erasure means they cannot be compared.
    pub(super) erased: usize,
}

/// Which part of an entity's record a cohort measures.
struct Tracked<'a> {
    /// The property, or `None` for the whole record.
    key: Option<&'a str>,
    /// Keys no comparison may use: engine bookkeeping and erased values.
    skip: HashSet<InternedString>,
}

impl Tracked<'_> {
    fn stated(&self, version: &VersionInfo) -> bool {
        self.key.is_none_or(|k| version.properties.get(k).is_some())
    }

    fn same(&self, a: &VersionInfo, b: &VersionInfo) -> bool {
        match self.key {
            Some(key) => same_value(a.properties.get(key), b.properties.get(key)),
            None => self.same_record(a, b),
        }
    }

    fn same_record(&self, a: &VersionInfo, b: &VersionInfo) -> bool {
        let covers = |a: &VersionInfo, b: &VersionInfo| {
            a.properties.iter().all(|(key, value)| {
                self.skip.contains(key)
                    || same_value(Some(value), b.properties.get_by_interned_key(key))
            })
        };
        covers(a, b) && covers(b, a)
    }
}

/// One entity's finished and running lifespans as of `now`, and the fact that
/// stands then, if any.
///
/// A lifespan is a run of equal values on the entity's valid timeline, so a
/// correction rewrites one and a restated value extends it.
fn lifespans(
    versions: &[VersionInfo],
    tracked: &Tracked<'_>,
    now: i64,
) -> (Vec<Lifespan>, Option<Standing>) {
    let start = |v: &VersionInfo| v.temporal.valid_time().start();

    // Valid start to the first write that dated a fact from there, and the one
    // that now says what is true from there on.
    let mut timeline: BTreeMap<Timestamp, (usize, usize)> = BTreeMap::new();
    // The state the next write is applied to. Updates are patches, so what a
    // write shares with it was carried over, not stated.
    let mut head: Option<&VersionInfo> = None;
    let mut gone_from = None;
    for (index, version) in versions.iter().enumerate() {
        let valid = version.temporal.valid_time();
        let at_head = head.is_none_or(|h| start(h) <= valid.start());
        // A closed interval is a deletion or a retraction, unless it is a
        // backfill, which ends where a later write begins.
        if at_head && valid.is_closed() {
            gone_from = Some(valid.end().wallclock());
            break;
        }
        if head.is_none_or(|h| !tracked.same(h, version) || tracked.same_record(h, version)) {
            timeline
                .entry(valid.start())
                .and_modify(|(_, last)| *last = index)
                .or_insert((index, index));
        }
        if at_head {
            head = Some(version);
        }
    }

    let until = gone_from.unwrap_or(i64::MAX);
    let mut ended = Vec::new();
    let mut running: Option<(Standing, Timestamp)> = None;
    let lifespan = |(run, recorded): (Standing, Timestamp), observed, changed_by| Lifespan {
        since: run.since,
        recorded,
        observed,
        stated_by: run.confirmed_by,
        changed_by,
    };
    for (&from, &(first, index)) in &timeline {
        if from.wallclock() > now || from.wallclock() >= until {
            break;
        }
        let version = &versions[index];
        if let Some((run, recorded)) = &mut running {
            if tracked.same(&versions[run.confirmed_by], version) {
                run.confirmed_by = index;
                continue;
            }
            let lasted = from.wallclock() - run.since.wallclock();
            ended.push(lifespan(
                (*run, *recorded),
                Observation::event(lasted),
                Some(index),
            ));
        }
        running = tracked.stated(version).then_some((
            Standing {
                since: from,
                confirmed_by: index,
            },
            versions[first].temporal.transaction_time().start(),
        ));
    }
    if let Some(run) = running {
        let since = run.0.since.wallclock();
        let observed = if until <= now {
            Observation::event(until - since)
        } else {
            Observation::censored(now - since)
        };
        ended.push(lifespan(run, observed, None));
    }
    let standing = running.filter(|_| gone_from.is_none()).map(|run| run.0);
    (ended, standing)
}

/// Keys no comparison may use, engine bookkeeping and erased values, and those of
/// them that were erased.
fn incomparable(
    versions: &[VersionInfo],
    is_erased: impl Fn(&PropertyValue) -> bool,
) -> (HashSet<InternedString>, Vec<InternedString>) {
    let mut skip = HashSet::new();
    let mut erased = Vec::new();
    for (name, value) in versions.iter().flat_map(|v| v.properties.iter()) {
        if skip.contains(name) {
            continue;
        }
        if GLOBAL_INTERNER.resolve_with(*name, is_reserved_property_key) != Some(false) {
            skip.insert(*name);
        } else if is_erased(value) {
            skip.insert(*name);
            erased.push(*name);
        }
    }
    (skip, erased)
}

/// What one entity's history says about each of its properties.
#[derive(Debug, Default)]
pub(super) struct MeasuredProperties {
    /// Each property by name, with its lifespans and the value that stands now.
    pub(super) properties: Vec<(String, Vec<Lifespan>, Option<Standing>)>,
    /// Valid time at which the entity was deleted or retracted, if it was.
    pub(super) gone_from: Option<i64>,
    /// Properties left out because a crypto-shred erasure means their values
    /// cannot be compared.
    pub(super) erased: usize,
}

/// [`measure`] for every property of the entity.
pub(super) fn measure_properties(
    versions: &[VersionInfo],
    now: i64,
    is_erased: impl Fn(&PropertyValue) -> bool,
) -> MeasuredProperties {
    let (skip, erased) = incomparable(versions, is_erased);
    let keys: BTreeSet<String> = versions
        .iter()
        .flat_map(|v| v.properties.iter())
        .filter(|(name, _)| !skip.contains(name))
        .filter_map(|(name, _)| GLOBAL_INTERNER.resolve_with(*name, str::to_owned))
        .collect();
    let mut tracked = Tracked { key: None, skip };
    let (record, _) = lifespans(versions, &tracked, now);
    // The last run of the whole record only ends with the entity.
    let gone_from = record
        .last()
        .filter(|last| !last.observed.censored)
        .map(|last| last.since.wallclock() + last.observed.duration_micros);
    let mut properties = Vec::with_capacity(keys.len());
    for key in &keys {
        tracked.key = Some(key);
        let (lifespans, standing) = lifespans(versions, &tracked, now);
        properties.push((key.clone(), lifespans, standing));
    }
    MeasuredProperties {
        properties,
        gone_from,
        erased: erased.len(),
    }
}

/// What `versions`, one entity's history from its first write, says about
/// `cohort` as of valid time `now`. `is_erased` marks a value that can no longer
/// be compared.
pub(super) fn measure(
    versions: &[VersionInfo],
    cohort: &Cohort,
    now: i64,
    is_erased: impl Fn(&PropertyValue) -> bool,
) -> Measured {
    let key = match cohort {
        Cohort::NodeProperty { key, .. } => Some(key.as_str()),
        Cohort::NodeLabel(_) | Cohort::EdgeType(_) => None,
    };
    let (skip, erased) = incomparable(versions, is_erased);
    let measured = |name: &InternedString| {
        key.is_none_or(|k| GLOBAL_INTERNER.resolve_with(*name, |n| n == k) == Some(true))
    };
    let erased = erased.iter().filter(|name| measured(name)).count();
    if key.is_some() && erased > 0 {
        return Measured {
            erased,
            ..Measured::default()
        };
    }
    let (lifespans, standing) = lifespans(versions, &Tracked { key, skip }, now);
    Measured {
        lifespans,
        standing,
        erased,
    }
}

/// When a fact confirmed at age `confirmed` falls to `floor`, as an age, and
/// how likely it is to have lasted from there to age `now`.
///
/// `None` if the curve never falls that far. The fact is in the cohort itself,
/// still alive at `now`, so its survival at `confirmed` is never zero.
fn due_age(curve: &KmCurve, confirmed: i64, now: i64, floor: f64) -> (Option<i64>, f64) {
    let known = curve.survival_at(confirmed);
    let target = known * floor;
    let step = curve.steps.partition_point(|&(_, s)| s > target);
    let due = curve.steps.get(step).map(|&(age, _)| age);
    (due, curve.survival_at(now) / known)
}

/// Collects one entity at a time, then schedules them all.
pub(super) struct Scheduler<'q> {
    query: &'q RecheckQuery,
    now: i64,
    observations: Vec<Observation>,
    standing: Vec<(LineageRef, Timestamp, Timestamp)>,
    pub(super) sampled: bool,
    pub(super) entities_skipped: usize,
    erased: usize,
}

impl<'q> Scheduler<'q> {
    pub(super) fn new(query: &'q RecheckQuery, now: i64) -> Self {
        Self {
            query,
            now,
            observations: Vec::new(),
            standing: Vec::new(),
            sampled: false,
            entities_skipped: 0,
            erased: 0,
        }
    }

    /// Add one entity's complete history. `is_erased` marks a value that can no
    /// longer be compared.
    pub(super) fn add(
        &mut self,
        entity: EntityId,
        mut history: EntityHistory,
        is_erased: impl Fn(&PropertyValue) -> bool,
    ) {
        if let Some(as_of) = self.query.options.as_of_transaction_time {
            history
                .versions
                .retain(|v| v.temporal.transaction_time().start() <= as_of);
        }
        let versions = &history.versions;
        let measured = measure(versions, &self.query.cohort, self.now, is_erased);
        self.erased += measured.erased;
        self.observations
            .extend(measured.lifespans.iter().map(|l| l.observed));
        if let Some(standing) = measured.standing {
            let version = &versions[standing.confirmed_by];
            self.standing.push((
                LineageRef::new(entity, version.version_id),
                standing.since,
                version.temporal.transaction_time().start(),
            ));
        }
    }

    pub(super) fn finish(self) -> RecheckSchedule {
        let options = &self.query.options;
        let (mut stats, curve) = summarize_with_curve(
            self.query.cohort.clone(),
            &self.observations,
            options.min_events,
        );
        stats.sampled = self.sampled;

        let standing = self.standing.len();
        let mut items: Vec<RecheckItem> = self
            .standing
            .into_iter()
            .filter_map(|(fact, since, confirmed_at)| {
                let age = |t: i64| t.saturating_sub(since.wallclock()).max(0);
                let (due, still_true) = due_age(
                    &curve,
                    age(confirmed_at.wallclock()),
                    age(self.now),
                    self.query.floor,
                );
                // A date past the end of representable time is no date.
                let due_at = Timestamp::new(since.wallclock().checked_add(due?)?, 0).ok()?;
                Some(RecheckItem {
                    fact,
                    since,
                    confirmed_at,
                    still_true,
                    due_at,
                })
            })
            .collect();
        items.sort_by(|a, b| {
            a.due_at
                .cmp(&b.due_at)
                .then_with(|| a.fact.entity.cmp(&b.fact.entity))
        });
        let scheduled = items.len();
        let overdue = items.partition_point(|i| i.due_at.wallclock() <= self.now);
        items.truncate(self.query.limit);
        RecheckSchedule {
            items,
            scheduled,
            overdue,
            unscheduled: standing - scheduled,
            stats,
            entities_skipped: self.entities_skipped,
            erased: self.erased,
        }
    }
}

#[cfg(test)]
mod tests;
