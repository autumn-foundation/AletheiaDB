//! Loose ends: which facts should have changed by now because another one did?
//!
//! Someone records that Alice changed employer. Her work email, title and office
//! stay as they were, and no other read calls them stale: they are as old as
//! they were yesterday. But the history of everyone else shows that a new
//! employer comes with a new work email within weeks.
//! [`loose_ends`](super::AletheiaDB::loose_ends) learns those pairs and lists the
//! facts that were left behind.
//!
//! A property that changes all the time also changes after every other one, so a
//! pair only counts if the change comes much more often there than at any other
//! moment.
//!
//! The rules and their limits are in `docs/plans/2026-12-28-loose-ends.md`.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use super::recheck::measure_properties;
use super::{Cohort, CoverageScope, DEFAULT_STALENESS_LIMIT, HalfLifeOptions, invalid_argument};
use crate::core::error::Result;
use crate::core::history::EntityHistory;
use crate::core::id::EntityId;
use crate::core::property::PropertyValue;
use crate::core::temporal::Timestamp;

/// The [`LooseEndsQuery::window`] when the caller sets none: 30 days.
pub const DEFAULT_WINDOW: Duration = Duration::from_hours(30 * 24);

/// The [`LooseEndsQuery::min_share`] when the caller sets none.
pub const DEFAULT_MIN_SHARE: f64 = 0.8;

/// The [`LooseEndsQuery::min_lift`] when the caller sets none.
pub const DEFAULT_MIN_LIFT: f64 = 2.0;

/// What to look for. See [`AletheiaDB::loose_ends`](super::AletheiaDB::loose_ends).
#[derive(Debug, Clone)]
pub struct LooseEndsQuery {
    /// The node label or edge type whose records teach which properties change
    /// together. A property cohort is refused.
    pub cohort: Cohort,
    /// List only what this entity left behind. The pairs are still learned from
    /// the whole cohort.
    pub entity: Option<EntityId>,
    /// Two properties change together if they change within this long of each
    /// other in valid time, in either order.
    pub window: Duration,
    /// The share of changes to one property that must come with a change to the
    /// other. Greater than 0, at most 1.
    pub min_share: f64,
    /// How many times as often that must be as at any other moment. At least 1.
    pub min_lift: f64,
    /// Most loose ends listed. The counts cover every one.
    pub limit: usize,
    /// Scan options. An `as_of_transaction_time` in the past gives the answer as
    /// it read then; one in the future reads as now. `min_events` is how many
    /// changes of one property are needed to say what comes with them.
    pub options: HalfLifeOptions,
}

impl LooseEndsQuery {
    /// Every loose end in `cohort`.
    #[must_use]
    pub fn new(cohort: Cohort) -> Self {
        Self {
            cohort,
            entity: None,
            window: DEFAULT_WINDOW,
            min_share: DEFAULT_MIN_SHARE,
            min_lift: DEFAULT_MIN_LIFT,
            limit: DEFAULT_STALENESS_LIMIT,
            options: HalfLifeOptions::default(),
        }
    }

    /// Set [`entity`](Self::entity).
    #[must_use]
    pub const fn for_entity(mut self, entity: EntityId) -> Self {
        self.entity = Some(entity);
        self
    }

    /// Set [`window`](Self::window).
    #[must_use]
    pub const fn within(mut self, window: Duration) -> Self {
        self.window = window;
        self
    }

    /// Set [`min_share`](Self::min_share).
    #[must_use]
    pub const fn with_min_share(mut self, share: f64) -> Self {
        self.min_share = share;
        self
    }

    /// Set [`min_lift`](Self::min_lift).
    #[must_use]
    pub const fn with_min_lift(mut self, lift: f64) -> Self {
        self.min_lift = lift;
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

    /// Check the query and return its window in microseconds.
    fn validate(&self, now: i64) -> Result<i64> {
        if matches!(self.cohort, Cohort::NodeProperty { .. }) {
            return Err(invalid_argument(
                "cohort",
                "cohort must be a node label or an edge type",
            ));
        }
        validate_thresholds(self.window, self.min_share, self.min_lift, self.limit, now)
    }
}

/// Check what the queries for pairs have in common, and return the window in
/// microseconds.
pub(super) fn validate_thresholds(
    window: Duration,
    min_share: f64,
    min_lift: f64,
    limit: usize,
    now: i64,
) -> Result<i64> {
    if !(min_share > 0.0 && min_share <= 1.0) {
        return Err(invalid_argument(
            "min_share",
            "min_share must be greater than 0 and at most 1",
        ));
    }
    if !(min_lift.is_finite() && min_lift >= 1.0) {
        return Err(invalid_argument(
            "min_lift",
            "min_lift must be a number of at least 1",
        ));
    }
    if limit == 0 {
        return Err(invalid_argument("limit", "limit must be greater than 0"));
    }
    i64::try_from(window.as_micros())
        .ok()
        .filter(|&window| window > 0)
        .filter(|&window| {
            now.checked_add(window)
                .is_some_and(|end| Timestamp::new(end, 0).is_ok())
        })
        .ok_or_else(|| {
            invalid_argument(
                "window",
                "window must be at least a microsecond and end in representable time",
            )
        })
}

/// A property that changes along with another one.
#[derive(Debug, Clone, PartialEq)]
pub struct Companion {
    /// The property that changes.
    pub changed: String,
    /// The one that changes with it.
    pub companion: String,
    /// Changes of `changed` with a full window behind them, on records that had a
    /// value for `companion`.
    pub chances: usize,
    /// Of those, how many came with a change of `companion`.
    pub together: usize,
    /// The share of all moments that have a change of `companion` within the
    /// window: what `together / chances` would be if the two were unrelated.
    pub background: f64,
}

impl Companion {
    /// The share of changes that came with a change of the companion.
    #[must_use]
    pub fn share(&self) -> f64 {
        // Counts, far below the 2^53 an f64 holds exactly.
        self.together as f64 / self.chances as f64
    }
}

/// A fact that stayed as it was when the facts around it changed.
#[derive(Debug, Clone, PartialEq)]
pub struct LooseEnd {
    /// The record it is on.
    pub entity: EntityId,
    /// The property left behind.
    pub property: String,
    /// Valid time since which it has had its value.
    pub held_since: Timestamp,
    /// The property whose change should have come with one here. If there are
    /// several, the one with the largest share.
    pub because: String,
    /// Valid time of that change.
    pub changed_at: Timestamp,
    /// The share of such changes that came with a change of `property`.
    pub share: f64,
    /// End of the window. Overdue if in the past; until then the change may
    /// still be on its way.
    pub due_by: Timestamp,
}

/// The answer to a [`LooseEndsQuery`].
#[derive(Debug, Clone, PartialEq)]
pub struct LooseEnds {
    /// The facts left behind, latest change first, up to the query's limit.
    pub items: Vec<LooseEnd>,
    /// All of them, listed or not.
    pub total: usize,
    /// Of those, how many are past their window.
    pub overdue: usize,
    /// The pairs found in the cohort, by name. Empty if none is regular enough or
    /// there are too few changes to tell.
    pub companions: Vec<Companion>,
    /// Whether the scan stopped at the entity cap.
    pub sampled: bool,
    /// Entities left out because their first versions cannot be read.
    pub entities_skipped: usize,
    /// Properties of single entities left out because a crypto-shred erasure
    /// means their values cannot be compared.
    pub erased: usize,
    /// Which storage tiers the scan covered.
    pub coverage: CoverageScope,
}

/// The value a property has now.
#[derive(Debug, Clone, Copy)]
pub(super) struct Current {
    pub(super) since: Timestamp,
    /// Transaction time of the first write that dated a value from `since`.
    pub(super) recorded: Timestamp,
    /// Transaction time of the write that last stated it.
    pub(super) confirmed: Timestamp,
}

/// One property of one entity, in valid time.
#[derive(Debug)]
pub(super) struct Track {
    pub(super) key: String,
    /// When it had a value, as `(start, end]`, one run per value.
    pub(super) held: Vec<(i64, i64)>,
    /// The value of each of those runs.
    values: Vec<Option<PropertyValue>>,
    /// When a value was replaced or removed, ascending. The end of the entity
    /// itself is not a change.
    pub(super) changes: Vec<i64>,
    pub(super) current: Option<Current>,
}

impl Track {
    /// Whether it had a value just before `t`.
    pub(super) fn held_before(&self, t: i64) -> bool {
        let next = self.held.partition_point(|&(_, end)| end < t);
        self.held.get(next).is_some_and(|&(start, _)| start < t)
    }

    /// The value it has at `t`, which is not after the time of the analysis.
    pub(super) fn value_at(&self, t: i64) -> Option<&PropertyValue> {
        let runs = self.held.partition_point(|&(start, _)| start <= t);
        let last = runs.checked_sub(1)?;
        let (start, end) = self.held[last];
        // The run that still stands ends at the time of the analysis, and may have
        // begun then.
        let holds = t < end || t == start || (t == end && self.changes.binary_search(&t).is_err());
        self.values[last].as_ref().filter(|_| holds)
    }

    /// Whether it changed in `[from, to]`.
    pub(super) fn changed_within(&self, from: i64, to: i64) -> bool {
        let next = self.changes.partition_point(|&c| c < from);
        self.changes.get(next).is_some_and(|&c| c <= to)
    }

    /// Whether the last change of the two before `t` was one here that `other`
    /// had not answered. A change answers all those of the other property since
    /// its own last one, however late.
    fn waits_for(&self, other: &Self, t: i64) -> bool {
        let before = |track: &Self| track.changes.partition_point(|&c| c < t);
        let (mut mine, mut theirs) = (
            self.changes[..before(self)].iter().peekable(),
            other.changes[..before(other)].iter().peekable(),
        );
        // Which of the two is ahead of the other, if either is.
        let mut ahead = Ordering::Equal;
        loop {
            let next = match (mine.peek(), theirs.peek()) {
                (None, None) => return ahead.is_gt(),
                (Some(_), None) => Ordering::Greater,
                (None, Some(_)) => Ordering::Less,
                (Some(m), Some(t)) => t.cmp(m),
            };
            if next.is_ge() {
                mine.next();
            }
            if next.is_le() {
                theirs.next();
            }
            ahead = if ahead == next.reverse() {
                Ordering::Equal
            } else {
                next
            };
        }
    }

    /// The times with a change no further than `window` away, ascending and
    /// apart.
    pub(super) fn near_changes(&self, window: i64) -> Vec<(i64, i64)> {
        let mut near: Vec<(i64, i64)> = Vec::with_capacity(self.changes.len());
        for &change in &self.changes {
            let (start, end) = (change.saturating_sub(window), change.saturating_add(window));
            match near.last_mut() {
                Some(last) if start <= last.1 => last.1 = end,
                _ => near.push((start, end)),
            }
        }
        near
    }

    /// Time in `[from, to]` that it had a value, and the part of that with a
    /// change no further than `window` away.
    fn exposure(&self, from: i64, to: i64, window: i64) -> (i64, i64) {
        let near = self.near_changes(window);
        let overlap = |a: (i64, i64), b: (i64, i64)| (a.1.min(b.1) - a.0.max(b.0)).max(0);
        let (mut watched, mut covered) = (0, 0);
        for &run in &self.held {
            let run = (run.0.max(from), run.1.min(to));
            if run.0 < run.1 {
                watched += run.1 - run.0;
                let first = near.partition_point(|n| n.1 <= run.0);
                covered += near[first..]
                    .iter()
                    .take_while(|n| n.0 < run.1)
                    .map(|&n| overlap(run, n))
                    .sum::<i64>();
            }
        }
        (watched, covered)
    }
}

/// One entity's history, read as properties.
#[derive(Debug)]
pub(super) struct Record {
    entity: EntityId,
    /// Valid time from which changes to it would have been seen: its first
    /// record, or its first change if that is earlier.
    pub(super) from: i64,
    /// Its end, or the time of the analysis.
    pub(super) until: i64,
    pub(super) tracks: Vec<Track>,
}

impl Record {
    /// Read `history`, an entity's versions from its first write, as of valid
    /// time `now`. `None` if there is nothing to compare in it. Also returns how
    /// many properties were left out because `is_erased` marks a value of theirs.
    pub(super) fn read(
        entity: EntityId,
        history: &EntityHistory,
        now: i64,
        is_erased: impl Fn(&PropertyValue) -> bool,
    ) -> (Option<Self>, usize) {
        let written = |index: usize| {
            let version = &history.versions[index];
            version.temporal.transaction_time().start()
        };
        let measured = measure_properties(&history.versions, now, is_erased);
        let tracks: Vec<_> = measured
            .properties
            .into_iter()
            .map(|(key, lifespans, standing)| {
                let end = |l: &super::recheck::Lifespan| {
                    l.since
                        .wallclock()
                        .saturating_add(l.observed.duration_micros)
                };
                let value = |l: &super::recheck::Lifespan| {
                    history.versions[l.stated_by].properties.get(&key).cloned()
                };
                Track {
                    values: lifespans.iter().map(value).collect(),
                    held: lifespans
                        .iter()
                        .map(|l| (l.since.wallclock(), end(l)))
                        .collect(),
                    changes: lifespans
                        .iter()
                        .filter(|l| !l.observed.censored)
                        .map(end)
                        .filter(|&t| Some(t) != measured.gone_from)
                        .collect(),
                    current: standing.zip(lifespans.last()).map(|(s, last)| Current {
                        since: s.since,
                        recorded: last.recorded,
                        confirmed: written(s.confirmed_by),
                    }),
                    key,
                }
            })
            .collect();
        let record = (!tracks.is_empty()).then(|| {
            let first_change = tracks.iter().filter_map(|t| t.changes.first()).min();
            let first_record = written(0).wallclock();
            Self {
                entity,
                from: first_change.map_or(first_record, |&t| t.min(first_record)),
                until: measured.gone_from.unwrap_or(now),
                tracks,
            }
        });
        (record, measured.erased)
    }
}

/// Collects one entity at a time, then finds the pairs and what they left open.
pub(super) struct Finder<'q> {
    query: &'q LooseEndsQuery,
    now: i64,
    window: i64,
    records: Vec<Record>,
    pub(super) sampled: bool,
    pub(super) entities_skipped: usize,
    erased: usize,
}

impl<'q> Finder<'q> {
    pub(super) fn new(query: &'q LooseEndsQuery, now: i64) -> Result<Self> {
        Ok(Self {
            query,
            now,
            window: query.validate(now)?,
            records: Vec::new(),
            sampled: false,
            entities_skipped: 0,
            erased: 0,
        })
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
        let (record, erased) = Record::read(entity, &history, self.now, is_erased);
        self.erased += erased;
        self.records.extend(record);
    }

    /// The pairs of properties that change together.
    fn companions(&self) -> Vec<Companion> {
        let mut changes: HashMap<&str, usize> = HashMap::new();
        for track in self.records.iter().flat_map(|r| &r.tracks) {
            *changes.entry(&track.key).or_default() += track.changes.len();
        }
        let changed = |track: &Track, times: usize| changes[track.key.as_str()] >= times;

        // Per pair: chances and hits. Per property: time watched, and time with a
        // change near.
        let mut pairs: BTreeMap<(&str, &str), (usize, usize)> = BTreeMap::new();
        let mut moments: HashMap<&str, (f64, f64)> = HashMap::new();
        for record in &self.records {
            // A later change has its window cut short.
            let full = record.until.saturating_sub(self.window);
            let followers = || record.tracks.iter().filter(|t| changed(t, 1));
            for track in followers() {
                let (watched, covered) = track.exposure(record.from, full, self.window);
                let sum = moments.entry(&track.key).or_default();
                sum.0 += watched as f64;
                sum.1 += covered as f64;
            }
            for leader in &record.tracks {
                if !changed(leader, self.query.options.min_events) {
                    continue;
                }
                for &t in leader.changes.iter().take_while(|&&t| t <= full) {
                    for follower in followers() {
                        if follower.key == leader.key || !follower.held_before(t) {
                            continue;
                        }
                        let pair = pairs.entry((&leader.key, &follower.key)).or_default();
                        pair.0 += 1;
                        pair.1 += usize::from(
                            follower.changed_within(t.saturating_sub(self.window), t + self.window),
                        );
                    }
                }
            }
        }
        pairs
            .into_iter()
            .filter(|(_, (chances, _))| *chances >= self.query.options.min_events)
            .filter_map(|((changed, companion), (chances, together))| {
                let (watched, covered) = moments[companion];
                // Unwatched, nothing says how often it changes anyway.
                (watched > 0.0).then(|| Companion {
                    changed: changed.to_owned(),
                    companion: companion.to_owned(),
                    chances,
                    together,
                    background: covered / watched,
                })
            })
            .filter(|c| {
                c.share() >= self.query.min_share && c.share() >= self.query.min_lift * c.background
            })
            .collect()
    }

    /// What `record` left behind, one entry per property.
    fn left_behind(
        &self,
        record: &Record,
        companions: &HashMap<&str, Vec<&Companion>>,
    ) -> Result<Vec<LooseEnd>> {
        let mut found: BTreeMap<&str, LooseEnd> = BTreeMap::new();
        for leader in &record.tracks {
            let Some((new, expected)) = leader.current.zip(companions.get(leader.key.as_str()))
            else {
                continue;
            };
            let changed_at = new.since.wallclock();
            // The first value a property ever had replaced nothing.
            if leader.changes.last() != Some(&changed_at) {
                continue;
            }
            for companion in expected {
                let Some((track, current)) = record
                    .tracks
                    .iter()
                    .find(|t| t.key == companion.companion)
                    .and_then(|t| Some((t, t.current?)))
                else {
                    continue;
                };
                let settled = !track.held_before(changed_at)
                    || track.changed_within(changed_at.saturating_sub(self.window), i64::MAX)
                    || track.waits_for(leader, changed_at)
                    || current.confirmed > new.recorded;
                let share = companion.share();
                if settled
                    || found
                        .get(track.key.as_str())
                        .is_some_and(|f| f.share >= share)
                {
                    continue;
                }
                let end = LooseEnd {
                    entity: record.entity,
                    property: track.key.clone(),
                    held_since: current.since,
                    because: leader.key.clone(),
                    changed_at: new.since,
                    share,
                    due_by: Timestamp::new(changed_at + self.window, 0)?,
                };
                found.insert(&track.key, end);
            }
        }
        Ok(found.into_values().collect())
    }

    pub(super) fn finish(self) -> Result<LooseEnds> {
        let companions = self.companions();
        let mut by_leader: HashMap<&str, Vec<&Companion>> = HashMap::new();
        for companion in &companions {
            by_leader
                .entry(&companion.changed)
                .or_default()
                .push(companion);
        }
        let mut items = Vec::new();
        for record in &self.records {
            if self.query.entity.is_none_or(|e| e == record.entity) {
                items.extend(self.left_behind(record, &by_leader)?);
            }
        }
        items.sort_by(|a, b| {
            (Reverse(a.changed_at), a.entity, &a.property).cmp(&(
                Reverse(b.changed_at),
                b.entity,
                &b.property,
            ))
        });
        let overdue = items
            .iter()
            .filter(|i| i.due_by.wallclock() < self.now)
            .count();
        let total = items.len();
        items.truncate(self.query.limit);
        Ok(LooseEnds {
            items,
            total,
            overdue,
            companions,
            sampled: self.sampled,
            entities_skipped: self.entities_skipped,
            erased: self.erased,
            coverage: CoverageScope::all_tiers(),
        })
    }
}

#[cfg(test)]
pub(super) mod tests;
