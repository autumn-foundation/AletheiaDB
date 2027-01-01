//! Knock-ons: which records should have changed by now because a linked one did?
//!
//! Someone records that Acme moved to Berlin. The people who work there still
//! have an office in Munich, and nothing on their own records says that this is
//! out of date. But when other companies moved, the offices of their people
//! moved with them. [`knock_ons`](super::AletheiaDB::knock_ons) learns such pairs
//! across an edge and lists the records that were left behind.
//!
//! This is [`loose_ends`](super::AletheiaDB::loose_ends) with an edge between the
//! two properties. The edge has a history of its own: only those who worked at
//! Acme when it moved, and still do, are expected to follow.
//!
//! A company of a thousand people moves once. So the unit of evidence is the
//! change, not the person: each change counts for one, with the part of the
//! linked records that followed it.
//!
//! Where the history also says what such a record changes *to*, each of them comes
//! with a [`Suggestion`]: the new value of the cause, or the one that the other
//! linked records took. Both rules are tested on the past changes first.
//!
//! The rules and their limits are in `docs/plans/2026-12-29-knock-ons.md` and
//! `docs/plans/2026-12-31-knock-on-suggestions.md`.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use super::loose_ends::{
    DEFAULT_MIN_LIFT, DEFAULT_MIN_SHARE, DEFAULT_WINDOW, Record, validate_thresholds,
};
use super::recheck::measure;
use super::{Cohort, CoverageScope, DEFAULT_STALENESS_LIMIT, HalfLifeOptions, same_value};
use crate::core::error::Result;
use crate::core::history::EntityHistory;
use crate::core::id::{EntityId, NodeId};
use crate::core::property::PropertyValue;
use crate::core::temporal::Timestamp;
use crate::query::Direction;

/// What to look for. See [`AletheiaDB::knock_ons`](super::AletheiaDB::knock_ons).
#[derive(Debug, Clone)]
pub struct KnockOnQuery {
    /// The label of the nodes that change first: `Company`.
    pub cause: String,
    /// The type of the edges between the two: `WORKS_AT`.
    pub edge_type: String,
    /// The label of the nodes that should follow: `Person`.
    pub affected: String,
    /// Which way the edges run, seen from the cause. Only matters if both ends
    /// can have the same label.
    pub direction: Direction,
    /// List only what this node left behind. The pairs are still learned from
    /// every node.
    pub changed: Option<NodeId>,
    /// A record follows a change if it changes within this long of it in valid
    /// time, before or after.
    pub window: Duration,
    /// The share of linked records that must follow, averaged over the changes.
    /// Greater than 0, at most 1.
    pub min_share: f64,
    /// How many times as large that must be as at any other moment. At least 1.
    pub min_lift: f64,
    /// Most knock-ons listed. The counts cover every one.
    pub limit: usize,
    /// Scan options. An `as_of_transaction_time` in the past gives the answer as
    /// it read then; one in the future reads as now. `min_events` is how many
    /// changes of one property are needed to say what follows them. The entity
    /// cap applies to each label and to the edges.
    pub options: HalfLifeOptions,
}

impl KnockOnQuery {
    /// Everything that `affected` nodes left behind when a `cause` node changed
    /// that an `edge_type` edge links them to, in either direction.
    #[must_use]
    pub fn new(
        cause: impl Into<String>,
        edge_type: impl Into<String>,
        affected: impl Into<String>,
    ) -> Self {
        Self {
            cause: cause.into(),
            edge_type: edge_type.into(),
            affected: affected.into(),
            direction: Direction::Both,
            changed: None,
            window: DEFAULT_WINDOW,
            min_share: DEFAULT_MIN_SHARE,
            min_lift: DEFAULT_MIN_LIFT,
            limit: DEFAULT_STALENESS_LIMIT,
            options: HalfLifeOptions::default(),
        }
    }

    /// Set [`direction`](Self::direction).
    #[must_use]
    pub const fn with_direction(mut self, direction: Direction) -> Self {
        self.direction = direction;
        self
    }

    /// Set [`changed`](Self::changed).
    #[must_use]
    pub const fn for_changed(mut self, node: NodeId) -> Self {
        self.changed = Some(node);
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

    /// The cause and the affected label, as cohorts. The second is `None` if it
    /// is the same one.
    pub(super) fn nodes(&self) -> (Cohort, Option<Cohort>) {
        let affected = (self.affected != self.cause).then(|| self.affected.clone());
        (
            Cohort::NodeLabel(self.cause.clone()),
            affected.map(Cohort::NodeLabel),
        )
    }

    pub(super) fn edges(&self) -> Cohort {
        Cohort::EdgeType(self.edge_type.clone())
    }
}

/// A property that changes when one of a linked node does.
#[derive(Debug, Clone, PartialEq)]
pub struct KnockOnPair {
    /// The property that changes on the cause.
    pub changed: String,
    /// The one that follows on the linked nodes.
    pub follower: String,
    /// Changes of `changed` with a full window behind them and at least one
    /// linked node that had a value for `follower`.
    pub changes: usize,
    /// The share of those linked nodes that followed, averaged over the changes.
    pub share: f64,
    /// The same average over all moments: what `share` would be if the two were
    /// unrelated.
    pub background: f64,
    /// Of the nodes that followed, the share that took the new value of
    /// `changed`, averaged over the changes that anyone followed. `None` if there
    /// are fewer than `min_events` of those.
    pub copied: Option<f64>,
    /// Of the nodes that followed, the share that took the value that most of the
    /// others did, averaged over the changes that two or more followed. `None` if
    /// there are fewer than `min_events` of those.
    pub agreed: Option<f64>,
}

/// Where a [`Suggestion`] comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionBasis {
    /// The new value of the property that changed on the cause.
    Cause,
    /// The value that most of the linked nodes that did follow this change took.
    Peers,
}

/// What a fact left behind should probably say now.
#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    /// The value. It can be the one the fact has already. Writing it settles the
    /// knock-on either way.
    pub value: PropertyValue,
    /// The rule that gave it.
    pub basis: SuggestionBasis,
    /// How often that rule was right about the past changes:
    /// [`KnockOnPair::copied`] or [`KnockOnPair::agreed`].
    pub reliability: f64,
}

/// A fact that stayed as it was when a linked node changed.
#[derive(Debug, Clone, PartialEq)]
pub struct KnockOn {
    /// The node it is on.
    pub node: NodeId,
    /// The property left behind.
    pub property: String,
    /// Valid time since which it has had its value.
    pub held_since: Timestamp,
    /// The linked node whose change should have come with one here. If there are
    /// several such changes, the one with the largest share, then the latest.
    pub cause: NodeId,
    /// The property that changed there.
    pub because: String,
    /// Valid time of that change.
    pub changed_at: Timestamp,
    /// The share of linked nodes that follow such a change.
    pub share: f64,
    /// End of the window. Overdue if in the past; until then the change may
    /// still be on its way.
    pub due_by: Timestamp,
    /// What it should probably say, if one of the two rules was right in at least
    /// `min_share` of the past cases and has an answer here. The better one, or
    /// [`SuggestionBasis::Cause`] if they are equal.
    pub suggestion: Option<Suggestion>,
}

/// The answer to a [`KnockOnQuery`].
#[derive(Debug, Clone, PartialEq)]
pub struct KnockOns {
    /// The facts left behind, latest change first, up to the query's limit.
    pub items: Vec<KnockOn>,
    /// All of them, listed or not.
    pub total: usize,
    /// Of those, how many are past their window.
    pub overdue: usize,
    /// The pairs found across the edge, by name. Empty if none is regular enough
    /// or there are too few changes to tell.
    pub pairs: Vec<KnockOnPair>,
    /// Whether a scan stopped at the entity cap.
    pub sampled: bool,
    /// Nodes and edges left out because their first versions cannot be read.
    pub entities_skipped: usize,
    /// Properties of single nodes left out because a crypto-shred erasure means
    /// their values cannot be compared.
    pub erased: usize,
    /// Which storage tiers the scan covered.
    pub coverage: CoverageScope,
}

/// Slack for comparing an average of fractions with a threshold: ten times 4/5
/// must pass for 0.8.
const ROUNDING: f64 = 1e-9;

/// `share` without the error of its sum, so that equal averages compare equal.
fn rounded(share: f64) -> f64 {
    (share / ROUNDING).round()
}

/// A share of the linked nodes, averaged over changes.
#[derive(Debug, Clone, Copy, Default)]
struct Average {
    changes: usize,
    shares: f64,
}

impl Average {
    /// Count one change, at which it was `part` of `whole` nodes. No nodes, no
    /// evidence.
    fn add(&mut self, part: usize, whole: usize) {
        if whole > 0 {
            self.changes += 1;
            self.shares += part as f64 / whole as f64;
        }
    }

    /// The average, if there are at least `min_changes`.
    fn over(&self, min_changes: usize) -> Option<f64> {
        (self.changes >= min_changes).then(|| self.shares / self.changes as f64)
    }
}

/// What the past changes say about a pair.
#[derive(Debug, Default)]
struct Evidence {
    followed: Average,
    copied: Average,
    agreed: Average,
}

/// The nodes linked to a cause when it changed that had a value for a property.
#[derive(Debug, Default)]
struct Linked<'a> {
    count: usize,
    /// What those that followed had when the window closed. `None` if they had
    /// removed it.
    followed: Vec<Option<&'a PropertyValue>>,
}

/// The value that more than half of `values` are, and how many that is.
fn majority<'a>(values: &[Option<&'a PropertyValue>]) -> Option<(&'a PropertyValue, usize)> {
    // Boyer-Moore: pair off different values, and only a majority can be left.
    let mut left: Option<&PropertyValue> = None;
    let mut lead = 0_usize;
    for &value in values.iter().flatten() {
        if lead == 0 {
            left = Some(value);
        }
        if same_value(left, Some(value)) {
            lead += 1;
        } else {
            lead -= 1;
        }
    }
    let count = values.iter().filter(|v| same_value(**v, left)).count();
    left.filter(|_| 2 * count > values.len())
        .map(|v| (v, count))
}

/// When two nodes were linked, ascending and apart. A link that still stands
/// ends at `i64::MAX`.
type Spans = Vec<(i64, i64)>;

/// Collects the nodes and edges, then finds the pairs and what they left open.
pub(super) struct Finder<'q> {
    query: &'q KnockOnQuery,
    now: i64,
    window: i64,
    causes: HashMap<NodeId, Record>,
    /// `None` if the two labels are the same.
    affected: Option<HashMap<NodeId, Record>>,
    /// By cause, then by affected node.
    links: BTreeMap<NodeId, BTreeMap<NodeId, Spans>>,
    pub(super) sampled: bool,
    pub(super) entities_skipped: usize,
    erased: usize,
}

impl<'q> Finder<'q> {
    pub(super) fn new(query: &'q KnockOnQuery, now: i64) -> Result<Self> {
        let window = validate_thresholds(
            query.window,
            query.min_share,
            query.min_lift,
            query.limit,
            now,
        )?;
        Ok(Self {
            query,
            now,
            window,
            causes: HashMap::new(),
            affected: (query.affected != query.cause).then(HashMap::new),
            links: BTreeMap::new(),
            sampled: false,
            entities_skipped: 0,
            erased: 0,
        })
    }

    /// Count what a scan could not read.
    pub(super) const fn scanned(&mut self, (sampled, skipped): (bool, usize)) {
        self.sampled |= sampled;
        self.entities_skipped += skipped;
    }

    /// Drop what was not on record yet at the time asked about.
    fn known(&self, history: &mut EntityHistory) {
        if let Some(as_of) = self.query.options.as_of_transaction_time {
            history
                .versions
                .retain(|v| v.temporal.transaction_time().start() <= as_of);
        }
    }

    /// Add one node's complete history. `is_affected` says that it came from the
    /// scan of the second label, `is_erased` marks a value that can no longer be
    /// compared.
    pub(super) fn add_node(
        &mut self,
        node: NodeId,
        mut history: EntityHistory,
        is_affected: bool,
        is_erased: impl Fn(&PropertyValue) -> bool,
    ) {
        self.known(&mut history);
        let (record, erased) = Record::read(EntityId::Node(node), &history, self.now, is_erased);
        self.erased += erased;
        let side = self.affected.as_mut().filter(|_| is_affected);
        if let Some(record) = record {
            side.unwrap_or(&mut self.causes).insert(node, record);
        }
    }

    /// Add one edge's complete history.
    pub(super) fn add_edge(&mut self, source: NodeId, target: NodeId, mut history: EntityHistory) {
        self.known(&mut history);
        // Only its beginning and end are used, so no value needs comparing.
        let edges = self.query.edges();
        let lifespans = measure(&history.versions, &edges, self.now, |_| false).lifespans;
        let (Some(first), Some(last)) = (lifespans.first(), lifespans.last()) else {
            return;
        };
        let end = if last.observed.censored {
            i64::MAX
        } else {
            last.since.wallclock() + last.observed.duration_micros
        };
        let span = (first.since.wallclock(), end);
        let mut link = |cause: NodeId, affected: NodeId| {
            if cause != affected {
                let linked = self.links.entry(cause).or_default();
                linked.entry(affected).or_default().push(span);
            }
        };
        if self.query.direction != Direction::Incoming {
            link(source, target);
        }
        if self.query.direction != Direction::Outgoing {
            link(target, source);
        }
    }

    /// The nodes linked to `cause`, with their records.
    fn linked(&self, cause: NodeId) -> impl Iterator<Item = (NodeId, &Record, &Spans)> {
        let affected = self.affected.as_ref().unwrap_or(&self.causes);
        let linked = self.links.get(&cause).into_iter().flatten();
        linked.filter_map(|(&node, spans)| Some((node, affected.get(&node)?, spans)))
    }

    /// The pairs of properties that change together across the edge.
    fn pairs(&self) -> Vec<KnockOnPair> {
        let mut changes: HashMap<&str, usize> = HashMap::new();
        for track in self.causes.values().flat_map(|r| &r.tracks) {
            *changes.entry(&track.key).or_default() += track.changes.len();
        }

        // Per property: time watched, and the share near a change summed over it.
        let mut found: BTreeMap<(&str, &str), Evidence> = BTreeMap::new();
        let mut moments: HashMap<&str, (f64, f64)> = HashMap::new();
        for &node in self.links.keys() {
            let Some(cause) = self.causes.get(&node) else {
                continue;
            };
            for (key, (watched, near)) in self.exposure(node, cause) {
                let sum = moments.entry(key).or_default();
                sum.0 += watched;
                sum.1 += near;
            }
            // A later change has its window cut short.
            let full = cause.until.saturating_sub(self.window);
            for leader in &cause.tracks {
                if changes[leader.key.as_str()] < self.query.options.min_events {
                    continue;
                }
                for &t in leader.changes.iter().take_while(|&&t| t <= full) {
                    let closes = t + self.window;
                    let new = leader.value_at(closes);
                    for (key, linked) in self.followed(node, t, closes) {
                        let pair = found.entry((&leader.key, key)).or_default();
                        let values = &linked.followed;
                        pair.followed.add(values.len(), linked.count);
                        if new.is_some() {
                            let copies = values.iter().filter(|v| same_value(**v, new));
                            pair.copied.add(copies.count(), values.len());
                        }
                        if values.len() > 1 {
                            // Asked about one node, the others vote.
                            let right = majority(values)
                                .map(|(_, count)| count)
                                .filter(|count| 2 * (count - 1) > values.len() - 1);
                            pair.agreed.add(right.unwrap_or(0), values.len());
                        }
                    }
                }
            }
        }
        found
            .into_iter()
            .filter_map(|((changed, follower), evidence)| {
                let min_events = self.query.options.min_events;
                let share = evidence.followed.over(min_events)?;
                // Unwatched, nothing says how often it changes anyway.
                let &(watched, near) = moments.get(follower)?;
                Some(KnockOnPair {
                    changed: changed.to_owned(),
                    follower: follower.to_owned(),
                    changes: evidence.followed.changes,
                    share,
                    background: near / watched,
                    copied: evidence.copied.over(min_events),
                    agreed: evidence.agreed.over(min_events),
                })
            })
            .filter(|p| {
                let share = p.share + ROUNDING;
                share >= self.query.min_share && share >= self.query.min_lift * p.background
            })
            .collect()
    }

    /// Per property, the nodes linked to `cause` that had a value just before `t`,
    /// and what those that changed it from `window` before `t` to `closes` had
    /// then. A node counts if it was watched, and stayed linked, until `closes`.
    fn followed(&self, cause: NodeId, t: i64, closes: i64) -> BTreeMap<&str, Linked<'_>> {
        let mut counts: BTreeMap<&str, Linked<'_>> = BTreeMap::new();
        for (_, record, spans) in self.linked(cause) {
            let stayed = spans.iter().any(|&(start, end)| start < t && closes <= end);
            if !stayed || t < record.from || record.until < closes {
                continue;
            }
            for track in record.tracks.iter().filter(|track| track.held_before(t)) {
                let count = counts.entry(&track.key).or_default();
                count.count += 1;
                if track.changed_within(t.saturating_sub(self.window), closes) {
                    count.followed.push(track.value_at(closes));
                }
            }
        }
        counts
    }

    /// What a fact of `pair` should say, if the cause has `new` now and the nodes
    /// that followed have `peers`.
    fn suggest(
        &self,
        pair: &KnockOnPair,
        new: Option<&PropertyValue>,
        peers: &[Option<&PropertyValue>],
    ) -> Option<Suggestion> {
        let by_cause = pair.copied.zip(new);
        let by_peers = pair.agreed.zip(majority(peers).map(|(value, _)| value));
        let rules = [
            (SuggestionBasis::Cause, by_cause),
            (SuggestionBasis::Peers, by_peers),
        ];
        rules
            .into_iter()
            .filter_map(|(basis, rule)| {
                let (reliability, value) = rule?;
                (reliability + ROUNDING >= self.query.min_share).then(|| Suggestion {
                    value: value.clone(),
                    basis,
                    reliability,
                })
            })
            .reduce(|cause, peers| {
                let better = rounded(peers.reliability) > rounded(cause.reliability);
                if better { peers } else { cause }
            })
    }

    /// [`followed`](Self::followed) at every moment at which a change of `cause`
    /// would have counted: per property, the length of that time, and the share
    /// that followed summed over it.
    fn exposure(&self, node: NodeId, cause: &Record) -> HashMap<&str, (f64, f64)> {
        // Per property, where a linked node starts or stops to count, and to
        // have a change near.
        let mut steps: HashMap<&str, Vec<(i64, i32, i32)>> = HashMap::new();
        for (_, record, spans) in self.linked(node) {
            let from = cause.from.max(record.from);
            let until = cause.until.min(record.until);
            for track in &record.tracks {
                let near = track.near_changes(self.window);
                for (held, link) in track
                    .held
                    .iter()
                    .flat_map(|held| spans.iter().map(move |link| (held, link)))
                {
                    let start = held.0.max(link.0).max(from);
                    let end = held.1.min(link.1.min(until).saturating_sub(self.window));
                    if start >= end {
                        continue;
                    }
                    let steps = steps.entry(&track.key).or_default();
                    steps.extend([(start, 1, 0), (end, -1, 0)]);
                    for &(a, b) in &near {
                        let (a, b) = (a.max(start), b.min(end));
                        if a < b {
                            steps.extend([(a, 0, 1), (b, 0, -1)]);
                        }
                    }
                }
            }
        }
        let sum = |mut steps: Vec<(i64, i32, i32)>| {
            steps.sort_unstable();
            let (mut watched, mut followed) = (0.0, 0.0);
            let (mut had, mut near, mut since) = (0, 0, 0);
            for (at, had_step, near_step) in steps {
                if had > 0 {
                    // Micros, far below the 2^53 an f64 holds exactly.
                    let lasted = (at - since) as f64;
                    watched += lasted;
                    followed += lasted * f64::from(near) / f64::from(had);
                }
                had += had_step;
                near += near_step;
                since = at;
            }
            (watched, followed)
        };
        steps.into_iter().map(|(key, s)| (key, sum(s))).collect()
    }

    /// What the last changes of `node` left behind, added to `found`.
    fn left_behind<'a>(
        &'a self,
        node: NodeId,
        pairs: &HashMap<&str, Vec<&KnockOnPair>>,
        found: &mut BTreeMap<(NodeId, &'a str), KnockOn>,
    ) -> Result<()> {
        let tracks = self.causes.get(&node).into_iter().flat_map(|r| &r.tracks);
        for leader in tracks {
            let Some((new, expected)) = leader.current.zip(pairs.get(leader.key.as_str())) else {
                continue;
            };
            let changed_at = new.since.wallclock();
            // The first value a property ever had replaced nothing.
            if leader.changes.last() != Some(&changed_at) {
                continue;
            }
            let closes = (changed_at + self.window).min(self.now);
            let new_value = leader.value_at(closes);
            let so_far = self.followed(node, changed_at, closes);
            for (affected, record, spans) in self.linked(node) {
                // Linked before the change, and ever since.
                if !spans
                    .last()
                    .is_some_and(|&(start, end)| start < changed_at && end == i64::MAX)
                {
                    continue;
                }
                for pair in expected {
                    let Some((track, current)) = record
                        .tracks
                        .iter()
                        .find(|t| t.key == pair.follower)
                        .and_then(|t| Some((t, t.current?)))
                    else {
                        continue;
                    };
                    let settled = !track.held_before(changed_at)
                        || track.changed_within(changed_at.saturating_sub(self.window), i64::MAX)
                        || current.confirmed > new.recorded;
                    let known = found.get(&(affected, track.key.as_str()));
                    let stronger = known.is_none_or(|k| {
                        let by_share = rounded(pair.share).total_cmp(&rounded(k.share));
                        by_share.then(new.since.cmp(&k.changed_at)).is_gt()
                    });
                    if settled || !stronger {
                        continue;
                    }
                    let peers = so_far.get(track.key.as_str());
                    let peers = peers.map_or(&[][..], |linked| &linked.followed);
                    let knock_on = KnockOn {
                        node: affected,
                        property: track.key.clone(),
                        held_since: current.since,
                        cause: node,
                        because: leader.key.clone(),
                        changed_at: new.since,
                        share: pair.share,
                        due_by: Timestamp::new(changed_at + self.window, 0)?,
                        suggestion: self.suggest(pair, new_value, peers),
                    };
                    found.insert((affected, &track.key), knock_on);
                }
            }
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<KnockOns> {
        for spans in self.links.values_mut().flat_map(BTreeMap::values_mut) {
            merge(spans);
        }
        let pairs = self.pairs();
        let mut by_leader: HashMap<&str, Vec<&KnockOnPair>> = HashMap::new();
        for pair in &pairs {
            by_leader.entry(&pair.changed).or_default().push(pair);
        }
        let mut found = BTreeMap::new();
        for &node in self.links.keys() {
            if self.query.changed.is_none_or(|only| only == node) {
                self.left_behind(node, &by_leader, &mut found)?;
            }
        }
        let mut items: Vec<_> = found.into_values().collect();
        // Within one change, the order of the map: by node, then by property.
        items.sort_by_key(|i| (Reverse(i.changed_at), i.cause));
        let overdue = items
            .iter()
            .filter(|i| i.due_by.wallclock() < self.now)
            .count();
        let total = items.len();
        items.truncate(self.query.limit);
        Ok(KnockOns {
            items,
            total,
            overdue,
            pairs,
            sampled: self.sampled,
            entities_skipped: self.entities_skipped,
            erased: self.erased,
            coverage: CoverageScope::all_tiers(),
        })
    }
}

/// Join spans that touch: two edges between the same nodes are one link.
fn merge(spans: &mut Spans) {
    spans.sort_unstable();
    spans.dedup_by(|next, last| {
        let touch = next.0 <= last.1;
        if touch {
            last.1 = last.1.max(next.1);
        }
        touch
    });
}

#[cfg(test)]
mod tests;
