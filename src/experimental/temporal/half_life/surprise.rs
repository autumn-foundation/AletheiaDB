//! Surprising changes: which values changed sooner than values of their kind do?
//!
//! Joins the changes recorded since a moment and how long values used to last
//! before it. Most changes are what one would expect.
//! [`surprising_changes`](super::AletheiaDB::surprising_changes) picks out the
//! early ones: an employer that is replaced after three days, where others last
//! for years. Either something happened, or one of the two writes is wrong.
//!
//! Each property is judged by its own past. The chance that a value is replaced
//! so soon counts the new change among the past ones, so it is never below one in
//! the number of values watched to that age, plus one. Few precedents make nothing
//! surprising.
//!
//! The rules and their limits are in
//! `docs/plans/2027-01-01-surprising-changes.md`.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use super::recheck::{Lifespan, measure, measure_properties};
use super::shift::Side;
use super::{
    Cohort, CoverageScope, DEFAULT_STALENESS_LIMIT, HalfLifeOptions, invalid_argument,
    micros_to_duration,
};
use crate::core::error::Result;
use crate::core::history::{EntityHistory, VersionInfo};
use crate::core::id::EntityId;
use crate::core::lineage::LineageRef;
use crate::core::property::PropertyValue;
use crate::core::temporal::Timestamp;

/// The [`SurpriseQuery::max_chance`] when the caller sets none.
pub const DEFAULT_MAX_CHANCE: f64 = 0.05;

/// Chances this close are equal: they are products of many fractions.
const ROUNDING: f64 = 1e-9;

/// What to judge. See
/// [`AletheiaDB::surprising_changes`](super::AletheiaDB::surprising_changes).
#[derive(Debug, Clone)]
pub struct SurpriseQuery {
    /// Whose changes to judge. For a label or edge type, each property on its
    /// own; for a property, that one.
    pub cohort: Cohort,
    /// Transaction time after which a change is new, such as the end of the last
    /// session. What was on record then is what new changes are judged by.
    pub since: Timestamp,
    /// A change is surprising if the chance that a value is replaced so soon is
    /// at most this. Between 0 and 1, both excluded. About this share of ordinary
    /// changes is listed too.
    pub max_chance: f64,
    /// Most changes listed. The counts cover all of them.
    pub limit: usize,
    /// Scan options. An `as_of_transaction_time` in the past gives the answer as
    /// it read then; one in the future reads as now. `min_events` is how many
    /// values must have been watched to the age of a change to judge it.
    pub options: HalfLifeOptions,
}

impl SurpriseQuery {
    /// The changes in `cohort` recorded after `since`, at [`DEFAULT_MAX_CHANCE`].
    #[must_use]
    pub fn new(cohort: Cohort, since: Timestamp) -> Self {
        Self {
            cohort,
            since,
            max_chance: DEFAULT_MAX_CHANCE,
            limit: DEFAULT_STALENESS_LIMIT,
            options: HalfLifeOptions::default(),
        }
    }

    /// Set [`max_chance`](Self::max_chance).
    #[must_use]
    pub const fn with_max_chance(mut self, max_chance: f64) -> Self {
        self.max_chance = max_chance;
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

/// A value that was replaced or removed unusually soon.
#[derive(Debug, Clone, PartialEq)]
pub struct Surprise {
    /// The property that changed.
    pub property: String,
    /// The entity, at the version that last stated the value.
    pub stated_by: LineageRef,
    /// The entity, at the version that says what took its place. One of the two is
    /// where to look for a mistake.
    pub changed_by: LineageRef,
    /// When the change was recorded.
    pub recorded_at: Timestamp,
    /// Valid time from which the value held.
    pub held_from: Timestamp,
    /// How long it held, in valid time.
    pub lasted: Duration,
    /// The chance that a value of this property is replaced this soon or sooner.
    pub chance: f64,
    /// How many earlier values were watched to this age, changed or not.
    pub watched: usize,
}

/// The answer to a [`SurpriseQuery`].
#[derive(Debug, Clone, PartialEq)]
pub struct Surprises {
    /// The surprising changes, smallest chance first and then latest first, up to
    /// the query's limit.
    pub items: Vec<Surprise>,
    /// Surprising changes, listed or not.
    pub surprising: usize,
    /// All changes recorded after [`SurpriseQuery::since`]. Compare `surprising`
    /// with [`SurpriseQuery::max_chance`] of this: about so many are listed when
    /// nothing is unusual.
    pub changes: usize,
    /// Of those, changes that cannot be judged: fewer than `min_events` earlier
    /// values were watched to that age.
    pub unjudged: usize,
    /// Whether the scan stopped at the entity cap.
    pub sampled: bool,
    /// Entities left out because their first versions cannot be read.
    pub entities_skipped: usize,
    /// Properties left out, counted per entity, because a crypto-shred erasure
    /// means their values cannot be compared.
    pub erased: usize,
    /// Which storage tiers the scan covered.
    pub coverage: CoverageScope,
}

/// How long the earlier values of one property lasted.
struct Precedents {
    past: Side,
    /// The chance of a change by each age at which one happened, for a value that
    /// joins the past ones. Ascending.
    steps: Vec<(i64, f64)>,
}

/// The chance that a value is replaced at some age or sooner, and what it rests on.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Chance {
    /// The chance that it is replaced before that age.
    sooner: f64,
    by_then: f64,
    /// Earlier values watched to that age.
    watched: usize,
}

impl Precedents {
    fn new(mut past: Side) -> Self {
        past.sort();
        let mut chance = 0.0;
        let steps = past
            .changes
            .chunk_by(|a, b| a == b)
            .map(|tied| {
                chance += (1.0 - chance) * share(tied.len(), past.at_risk(tied[0]));
                (tied[0], chance)
            })
            .collect();
        Self { past, steps }
    }

    /// The product-limit estimate with the change itself added: one more value at
    /// risk at every age up to `age`, and one more change there.
    fn chance(&self, age: i64) -> Chance {
        let earlier = self.steps.partition_point(|&(a, _)| a < age);
        let sooner = earlier.checked_sub(1).map_or(0.0, |i| self.steps[i].1);
        let watched = self.past.at_risk(age);
        let here = share(self.past.changes_at(age) + 1, watched);
        Chance {
            sooner,
            by_then: sooner + (1.0 - sooner) * here,
            watched,
        }
    }
}

/// `changed` out of `watched` and one more.
fn share(changed: usize, watched: usize) -> f64 {
    // Counts, far below the 2^53 an f64 holds exactly.
    changed as f64 / (watched + 1) as f64
}

/// What is known of one property.
#[derive(Default)]
struct Track {
    past: Side,
    new: Vec<Change>,
}

/// A change to judge.
struct Change {
    stated_by: LineageRef,
    changed_by: LineageRef,
    recorded_at: Timestamp,
    held_from: Timestamp,
    lasted: i64,
}

/// Valid time, in microseconds, at which a lifespan ended or was last seen.
fn end_of(lifespan: &Lifespan) -> i64 {
    lifespan
        .since
        .wallclock()
        .saturating_add(lifespan.observed.duration_micros)
}

/// Collects one entity at a time, then judges the changes.
pub(super) struct Judge<'q> {
    query: &'q SurpriseQuery,
    now: i64,
    tracks: BTreeMap<String, Track>,
    pub(super) sampled: bool,
    pub(super) entities_skipped: usize,
    erased: usize,
}

impl<'q> Judge<'q> {
    pub(super) fn new(query: &'q SurpriseQuery, now: i64) -> Result<Self> {
        if query.since.wallclock() > now {
            return Err(invalid_argument(
                "since",
                "since must not be after the time of the analysis",
            ));
        }
        if !(query.max_chance > 0.0 && query.max_chance < 1.0) {
            return Err(invalid_argument(
                "max_chance",
                "max_chance must be greater than 0 and less than 1",
            ));
        }
        if query.limit == 0 {
            return Err(invalid_argument("limit", "limit must be greater than 0"));
        }
        Ok(Self {
            query,
            now,
            tracks: BTreeMap::new(),
            sampled: false,
            entities_skipped: 0,
            erased: 0,
        })
    }

    /// The lifespans of each property to judge as of valid time `now`, and how many
    /// properties were left out as erased.
    fn lifespans(
        &self,
        versions: &[VersionInfo],
        now: i64,
        is_erased: impl Fn(&PropertyValue) -> bool,
    ) -> (Vec<(String, Vec<Lifespan>)>, usize) {
        let cohort = &self.query.cohort;
        if let Cohort::NodeProperty { key, .. } = cohort {
            let found = measure(versions, cohort, now, is_erased);
            return (vec![(key.clone(), found.lifespans)], found.erased);
        }
        let found = measure_properties(versions, now, is_erased);
        let each = found.properties.into_iter().map(|(key, l, _)| (key, l));
        (each.collect(), found.erased)
    }

    /// Add one entity's complete history. `is_erased` marks a value that can no
    /// longer be compared.
    pub(super) fn add(
        &mut self,
        entity: EntityId,
        history: EntityHistory,
        is_erased: impl Fn(&PropertyValue) -> bool + Copy,
    ) {
        let as_of = self.query.options.as_of_transaction_time;
        let recorded = |v: &VersionInfo| v.temporal.transaction_time().start();
        // Oldest record first.
        let visible = history
            .versions
            .partition_point(|v| as_of.is_none_or(|t| recorded(v) <= t));
        let versions = &history.versions[..visible];
        let known = &versions[..versions.partition_point(|v| recorded(v) <= self.query.since)];

        let since = self.query.since.wallclock();
        let (past, mut erased) = self.lifespans(known, since, is_erased);
        for (property, lifespans) in past {
            let track = self.tracks.entry(property).or_default();
            for mut lifespan in lifespans {
                // A value that only went with its entity was not replaced.
                lifespan.observed.censored = lifespan.changed_by.is_none();
                track.past.add(&lifespan, i64::MIN, since);
            }
        }

        if known.len() < versions.len() {
            // What was on record then about the time up to now, so a change that had
            // been announced is not news.
            let (then, _) = self.lifespans(known, self.now, is_erased);
            let mut foreseen: BTreeMap<String, HashSet<i64>> = BTreeMap::new();
            for (property, lifespans) in then {
                let changed = lifespans.iter().filter(|l| l.changed_by.is_some());
                foreseen.insert(property, changed.map(end_of).collect());
            }
            let (all, erased_by_now) = self.lifespans(versions, self.now, is_erased);
            erased = erased_by_now;
            for (property, lifespans) in all {
                let foreseen = foreseen.get(&property);
                let new = lifespans.iter().filter_map(|lifespan| {
                    let change = &versions[lifespan.changed_by?];
                    let is_new = recorded(change) > self.query.since
                        && foreseen.is_none_or(|ends| !ends.contains(&end_of(lifespan)));
                    let stated_by = versions[lifespan.stated_by].version_id;
                    is_new.then(|| Change {
                        stated_by: LineageRef::new(entity, stated_by),
                        changed_by: LineageRef::new(entity, change.version_id),
                        recorded_at: recorded(change),
                        held_from: lifespan.since,
                        lasted: lifespan.observed.duration_micros,
                    })
                });
                self.tracks.entry(property).or_default().new.extend(new);
            }
        }
        self.erased += erased;
    }

    pub(super) fn finish(self) -> Surprises {
        let query = self.query;
        let (mut items, mut changes, mut unjudged) = (Vec::new(), 0, 0);
        for (property, track) in self.tracks {
            changes += track.new.len();
            if track.new.is_empty() {
                continue;
            }
            let precedents = Precedents::new(track.past);
            for change in track.new {
                let chance = precedents.chance(change.lasted);
                // Enough were replaced even sooner, however few were watched on.
                if chance.sooner > query.max_chance + ROUNDING {
                    continue;
                }
                if chance.watched < query.options.min_events {
                    unjudged += 1;
                } else if chance.by_then <= query.max_chance + ROUNDING {
                    items.push(Surprise {
                        property: property.clone(),
                        stated_by: change.stated_by,
                        changed_by: change.changed_by,
                        recorded_at: change.recorded_at,
                        held_from: change.held_from,
                        lasted: micros_to_duration(change.lasted),
                        chance: chance.by_then,
                        watched: chance.watched,
                    });
                }
            }
        }
        let surprising = items.len();
        items.sort_by(|a, b| {
            let rest = |s: &Surprise| (Reverse(s.recorded_at), s.changed_by.entity);
            a.chance
                .total_cmp(&b.chance)
                .then_with(|| rest(a).cmp(&rest(b)))
                .then_with(|| (&a.property, a.held_from).cmp(&(&b.property, b.held_from)))
        });
        items.truncate(query.limit);
        Surprises {
            items,
            surprising,
            changes,
            unjudged,
            sampled: self.sampled,
            entities_skipped: self.entities_skipped,
            erased: self.erased,
            coverage: CoverageScope::all_tiers(),
        }
    }
}

#[cfg(test)]
mod tests;
