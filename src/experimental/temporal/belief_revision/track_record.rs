//! Source track record: how often has each source been right?
//!
//! Joins provenance (who said it) and version history (what became of it).
//! [`source_track_record`](super::AletheiaDB::source_track_record) splits every
//! write into *claims*, one per property value the write set, and decides each
//! claim's [`ClaimFate`] from the writes to the same property that came after
//! it.
//!
//! The score is agreement with the record as it stands now: a claim nobody ever
//! checked counts as upheld, and a fix counts against a claim only if it was
//! written with the `valid_from` of the value it fixes. The rule and its limits
//! are in `docs/plans/2026-12-24-source-track-record.md`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;

use super::invalid_argument;
use crate::core::error::Result;
use crate::core::history::{EntityHistory, VersionInfo};
use crate::core::id::EntityId;
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::lineage::LineageRef;
use crate::core::namespace::is_reserved_property_key;
use crate::core::property::PropertyValue;
use crate::core::provenance::Provenance;
use crate::core::temporal::Timestamp;

/// Entities of each kind scanned when the caller sets no cap.
pub const DEFAULT_TRACK_RECORD_ENTITIES: usize = 50_000;
/// Mistakes listed per source when the caller sets no cap.
pub const DEFAULT_LISTED_MISTAKES: usize = 20;

/// What became of a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClaimFate {
    /// Still what the record says.
    Holds,
    /// Still on record for the time it was about; a different value, or a
    /// retraction, took over at a later valid time.
    Outdated,
    /// The record of that same moment was corrected to something else.
    Mistaken,
    /// Its entity was deleted, or retracted from its own start, while the claim
    /// stood. Says nothing about whether it was right, so it is not scored.
    Withdrawn,
}

impl ClaimFate {
    /// Lowercase token for JSON / display surfaces.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Holds => "holds",
            Self::Outdated => "outdated",
            Self::Mistaken => "mistaken",
            Self::Withdrawn => "withdrawn",
        }
    }
}

/// Scope and bounds for [`source_track_record`](super::AletheiaDB::source_track_record).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackRecordQuery {
    /// Only entities whose current node label or edge type is this.
    pub label: Option<String>,
    /// Only claims about this property.
    pub property_key: Option<String>,
    /// Only claims by this source. Corrections by others still count.
    pub source: Option<String>,
    /// Most nodes, and most edges, to scan, lowest ids first. The storage-wide
    /// `max_schema_as_of_entities` cap also applies.
    pub max_entities: usize,
    /// Most mistakes to list per source, latest correction first. The counts
    /// cover all of them.
    pub max_mistakes: usize,
}

impl Default for TrackRecordQuery {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackRecordQuery {
    /// Every source, over the whole store.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            label: None,
            property_key: None,
            source: None,
            max_entities: DEFAULT_TRACK_RECORD_ENTITIES,
            max_mistakes: DEFAULT_LISTED_MISTAKES,
        }
    }

    /// Only entities with this node label or edge type.
    #[must_use]
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Only claims about this property.
    #[must_use]
    pub fn with_property_key(mut self, key: impl Into<String>) -> Self {
        self.property_key = Some(key.into());
        self
    }

    /// Only claims by this source.
    #[must_use]
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Scan at most this many nodes and this many edges.
    #[must_use]
    pub const fn with_max_entities(mut self, max_entities: usize) -> Self {
        self.max_entities = max_entities;
        self
    }

    /// List at most this many mistakes per source.
    #[must_use]
    pub const fn with_max_mistakes(mut self, max_mistakes: usize) -> Self {
        self.max_mistakes = max_mistakes;
        self
    }

    pub(super) fn validate(&self) -> Result<()> {
        if self.max_entities == 0 {
            return Err(invalid_argument("max_entities", "must be greater than 0"));
        }
        for (name, filter) in [
            ("label", &self.label),
            ("property_key", &self.property_key),
            ("source", &self.source),
        ] {
            if filter.as_deref() == Some("") {
                return Err(invalid_argument(name, "must not be empty"));
            }
        }
        Ok(())
    }
}

/// A claim that was corrected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mistake {
    /// The write that made the claim.
    pub claim: LineageRef,
    /// The property it was about.
    pub property_key: String,
    /// The write whose value stands in its place.
    pub corrected_by: LineageRef,
    /// The source of that write, if it named one.
    pub corrected_by_source: Option<String>,
    /// When the correction was recorded.
    pub corrected_at: Timestamp,
}

/// Stated confidence against outcome, over the scored claims that stated one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Calibration {
    /// Scored claims that stated a confidence (at least 1).
    pub claims: usize,
    /// Mean confidence they stated.
    pub mean_confidence: f64,
    /// Share of them that was upheld.
    pub upheld_rate: f64,
}

impl Calibration {
    /// Mean stated confidence less the upheld rate: positive for a source that
    /// claims more than it delivers.
    #[must_use]
    pub const fn overconfidence(&self) -> f64 {
        self.mean_confidence - self.upheld_rate
    }
}

/// One source's record.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceTrackRecord {
    /// The source, as its writes named it.
    pub source: String,
    /// Claims with fate [`ClaimFate::Holds`].
    pub holds: usize,
    /// Claims with fate [`ClaimFate::Outdated`].
    pub outdated: usize,
    /// Claims with fate [`ClaimFate::Mistaken`].
    pub mistaken: usize,
    /// Claims with fate [`ClaimFate::Withdrawn`].
    pub withdrawn: usize,
    /// How many of `outdated` were overtaken by a write that did not name this
    /// source. For a property that cannot change in the world, these are
    /// contradictions.
    pub outdated_by_others: usize,
    /// How many of `mistaken` this source corrected itself.
    pub self_corrected: usize,
    /// Stated confidence against outcome; `None` if no scored claim stated one.
    pub stated: Option<Calibration>,
    /// Its mistakes, latest correction first, at most
    /// [`TrackRecordQuery::max_mistakes`].
    pub mistakes: Vec<Mistake>,
}

impl SourceTrackRecord {
    /// Claims that count towards the rate: every fate but `Withdrawn`.
    #[must_use]
    pub const fn scored(&self) -> usize {
        self.holds + self.outdated + self.mistaken
    }

    /// Share of scored claims that were never corrected; `None` without any.
    #[must_use]
    pub fn upheld_rate(&self) -> Option<f64> {
        (self.scored() > 0).then(|| (self.holds + self.outdated) as f64 / self.scored() as f64)
    }

    /// The confidence this record supports: `(upheld + 1) / (scored + 2)`
    /// (Laplace's rule of succession), so a short record stays near 0.5.
    #[must_use]
    pub fn estimated_confidence(&self) -> f64 {
        (self.holds + self.outdated + 1) as f64 / (self.scored() + 2) as f64
    }
}

/// Result of [`source_track_record`](super::AletheiaDB::source_track_record).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TrackRecordReport {
    /// One record per source, lowest estimated confidence first, then by name.
    pub sources: Vec<SourceTrackRecord>,
    /// Claims in scope whose write named no source.
    pub unattributed_claims: usize,
    /// Entities whose claims were judged.
    pub entities_scanned: usize,
    /// Entities left out because part of their history has left the hot tier.
    pub entities_skipped: usize,
    /// Properties left out, counted per entity, because crypto-shred erased a
    /// value: it can no longer be compared.
    pub erased_properties: usize,
    /// `true` when a cap left entities out.
    pub sampled: bool,
}

/// One property value one write set, and what became of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Claim {
    /// Index of the write in the history.
    pub(super) write: usize,
    pub(super) key: InternedString,
    pub(super) fate: ClaimFate,
    /// Index of the write that ended it, for `Outdated` and `Mistaken`.
    pub(super) by: Option<usize>,
}

/// A property's timeline: valid start to (write index, value set there), `None`
/// for a removal.
type Timeline<'a> = BTreeMap<Timestamp, (usize, Option<&'a PropertyValue>)>;

fn same_value(a: Option<&PropertyValue>, b: Option<&PropertyValue>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.semantically_equal(b),
        (None, None) => true,
        _ => false,
    }
}

/// Every claim in one entity's complete history, in write order, except those
/// about a key in `skip`.
pub(super) fn judge_claims(
    history: &EntityHistory,
    gone: bool,
    skip: &HashSet<InternedString>,
) -> Vec<Claim> {
    let start = |v: &VersionInfo| v.temporal.valid_time().start();
    let recorded = |i: usize| history.versions[i].temporal.transaction_time().start();

    let mut timelines: HashMap<InternedString, Timeline<'_>> = HashMap::new();
    let mut set: Vec<(usize, InternedString)> = Vec::new();
    // The state the next write is applied to, which its other properties are
    // carried over from.
    let mut head: Option<&VersionInfo> = None;
    let (writes, ending) = match history.versions.split_last() {
        Some((last, earlier)) if gone => (earlier, Some(last)),
        _ => (&history.versions[..], None),
    };

    for (index, version) in writes.iter().enumerate() {
        let valid = version.temporal.valid_time();
        let base = head.map(|h| &h.properties);
        for (key, value) in version.properties.iter() {
            let before = base.and_then(|b| b.get_by_interned_key(key));
            if skip.contains(key) || same_value(before, Some(value)) {
                continue;
            }
            timelines
                .entry(*key)
                .or_default()
                .insert(valid.start(), (index, Some(value)));
            set.push((index, *key));
        }
        for (key, _) in base.into_iter().flat_map(|b| b.iter()) {
            if !skip.contains(key) && !version.properties.contains_interned_key(key) {
                timelines
                    .entry(*key)
                    .or_default()
                    .insert(valid.start(), (index, None));
            }
        }
        if head.is_none_or(|h| start(h) <= valid.start()) {
            head = Some(version);
        }
    }

    set.into_iter()
        .filter_map(|(write, key)| {
            let version = &history.versions[write];
            let value = version.properties.get_by_interned_key(&key);
            let timeline = timelines.get(&key)?;
            let from = start(version);
            let &(standing, now) = timeline.get(&from)?;
            let (fate, by) = if !same_value(value, now) {
                (ClaimFate::Mistaken, Some(standing))
            } else if let Some((_, &(by, _))) = timeline
                .range((Bound::Excluded(from), Bound::Unbounded))
                .find(|(_, (_, later))| !same_value(value, *later))
            {
                (ClaimFate::Outdated, Some(by))
            } else {
                match ending.map(|e| e.temporal.valid_time()) {
                    None => (ClaimFate::Holds, None),
                    // A retraction leaves the time before it standing; a
                    // deletion leaves an empty interval.
                    Some(left) if left.start() < left.end() => {
                        (ClaimFate::Outdated, Some(writes.len()))
                    }
                    Some(_) => (ClaimFate::Withdrawn, None),
                }
            };
            // Replaced before its own transaction committed: never on record.
            let never_recorded =
                fate == ClaimFate::Mistaken && by.is_some_and(|by| recorded(by) == recorded(write));
            (!never_recorded).then_some(Claim {
                write,
                key,
                fate,
                by,
            })
        })
        .collect()
}

fn source_of(version: &VersionInfo) -> Option<&str> {
    version.provenance.as_ref().and_then(Provenance::source)
}

/// One source's running totals.
#[derive(Default)]
struct Tally {
    holds: usize,
    outdated: usize,
    mistaken: usize,
    withdrawn: usize,
    outdated_by_others: usize,
    self_corrected: usize,
    stated: usize,
    stated_sum: f64,
    stated_upheld: usize,
    mistakes: Vec<Mistake>,
}

/// Folds entity histories into a [`TrackRecordReport`].
pub(super) struct TrackRecorder<'q> {
    query: &'q TrackRecordQuery,
    tallies: BTreeMap<String, Tally>,
    pub(super) report: TrackRecordReport,
}

impl<'q> TrackRecorder<'q> {
    pub(super) fn new(query: &'q TrackRecordQuery) -> Self {
        Self {
            query,
            tallies: BTreeMap::new(),
            report: TrackRecordReport::default(),
        }
    }

    /// Judge one entity's complete history (see [`judge_claims`] for `gone`).
    /// `is_erased` marks a value that can no longer be compared.
    pub(super) fn add(
        &mut self,
        entity: EntityId,
        history: &EntityHistory,
        gone: bool,
        is_erased: impl Fn(&PropertyValue) -> bool,
    ) {
        self.report.entities_scanned += 1;
        // Out of scope: engine bookkeeping, other properties, erased values.
        let mut skip = HashSet::new();
        for (key, value) in history.versions.iter().flat_map(|v| v.properties.iter()) {
            if skip.contains(key) {
                continue;
            }
            let in_scope = GLOBAL_INTERNER
                .resolve_with(*key, |name| {
                    !is_reserved_property_key(name)
                        && self.query.property_key.as_deref().is_none_or(|k| k == name)
                })
                .unwrap_or(false);
            if !in_scope {
                skip.insert(*key);
            } else if is_erased(value) {
                skip.insert(*key);
                self.report.erased_properties += 1;
            }
        }
        for claim in judge_claims(history, gone, &skip) {
            self.count(entity, history, claim);
        }
    }

    fn count(&mut self, entity: EntityId, history: &EntityHistory, claim: Claim) {
        let version = &history.versions[claim.write];
        let Some(source) = source_of(version) else {
            // A source filter leaves unattributed claims out of scope.
            self.report.unattributed_claims += usize::from(self.query.source.is_none());
            return;
        };
        if self.query.source.as_deref().is_some_and(|s| s != source) {
            return;
        }
        let tally = self.tallies.entry(source.to_owned()).or_default();
        let by = claim.by.map(|index| &history.versions[index]);
        let by_same_source = by.and_then(source_of) == Some(source);
        match claim.fate {
            ClaimFate::Holds => tally.holds += 1,
            ClaimFate::Outdated => {
                tally.outdated += 1;
                tally.outdated_by_others += usize::from(!by_same_source);
            }
            ClaimFate::Withdrawn => {
                tally.withdrawn += 1;
                return;
            }
            ClaimFate::Mistaken => {
                tally.mistaken += 1;
                tally.self_corrected += usize::from(by_same_source);
                if let Some(by) = by {
                    tally.mistakes.push(Mistake {
                        claim: LineageRef::new(entity, version.version_id),
                        property_key: GLOBAL_INTERNER
                            .resolve_with(claim.key, str::to_owned)
                            .unwrap_or_default(),
                        corrected_by: LineageRef::new(entity, by.version_id),
                        corrected_by_source: source_of(by).map(str::to_owned),
                        corrected_at: by.temporal.transaction_time().start(),
                    });
                }
            }
        }
        if let Some(confidence) = version.provenance.as_ref().and_then(Provenance::confidence) {
            tally.stated += 1;
            tally.stated_sum += confidence;
            tally.stated_upheld += usize::from(claim.fate != ClaimFate::Mistaken);
        }
    }

    pub(super) fn finish(mut self) -> TrackRecordReport {
        let max_mistakes = self.query.max_mistakes;
        self.report.sources = self
            .tallies
            .into_iter()
            .map(|(source, mut tally)| {
                tally.mistakes.sort_by(|a, b| {
                    (b.corrected_at, b.claim.version, &a.property_key).cmp(&(
                        a.corrected_at,
                        a.claim.version,
                        &b.property_key,
                    ))
                });
                tally.mistakes.truncate(max_mistakes);
                SourceTrackRecord {
                    source,
                    holds: tally.holds,
                    outdated: tally.outdated,
                    mistaken: tally.mistaken,
                    withdrawn: tally.withdrawn,
                    outdated_by_others: tally.outdated_by_others,
                    self_corrected: tally.self_corrected,
                    stated: (tally.stated > 0).then(|| Calibration {
                        claims: tally.stated,
                        mean_confidence: tally.stated_sum / tally.stated as f64,
                        upheld_rate: tally.stated_upheld as f64 / tally.stated as f64,
                    }),
                    mistakes: tally.mistakes,
                }
            })
            .collect();
        // Stable, so equal estimates stay in name order.
        self.report.sources.sort_by(|a, b| {
            a.estimated_confidence()
                .total_cmp(&b.estimated_confidence())
        });
        self.report
    }
}

#[cfg(test)]
mod tests;
