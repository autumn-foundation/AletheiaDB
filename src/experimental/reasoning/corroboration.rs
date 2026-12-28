//! Corroboration audit: is the agreement behind a derived fact independent?
//!
//! Trust propagation's noisy-OR combinator ([`TrustCombinator::NoisyOr`],
//! Issue #3382) treats every premise of a conclusion as independent evidence:
//! three premises at `0.6` give `1 - 0.4^3 = 0.936`. The trust guide documents
//! the approximation: when the premises all derive from one shared upstream
//! fact, that fact's influence is counted once per premise. An agent that
//! ingests one press release, writes three summaries of it, and concludes from
//! the three summaries reports `0.936` for what is one `0.6` source. That is an
//! echo, not corroboration.
//!
//! This module finds those echoes. It joins the trust evaluator's own
//! combination of a derived fact with the evaluator's head-following reads
//! graph (the one [`trust_dependents`](AletheiaDB::trust_dependents) walks
//! backwards), groups the premises whose evidence overlaps, and recomputes the
//! combination with each group counted once.
//!
//! # Rule
//!
//! For a live derived fact `F` at transaction time now (valid time now):
//!
//! 1. The **premises** of `F` are the sources cited by the lineage record of
//!    `F`'s visible head. Each premise's **contribution** is the value the
//!    evaluator combined for it (`None` when a missing confidence was dropped
//!    by `MissingConfidencePolicy::Ignore`).
//! 2. The **evidence** of a premise is the premise itself and every fact the
//!    evaluator reads to compute it, transitively: each fact resolves to its
//!    visible head and only the head's lineage is followed.
//! 3. Two premises are **correlated** when their evidence sets intersect.
//!    **Evidence groups** are the connected components of that relation, so
//!    two premises that share nothing directly but both share with a third
//!    land in one group.
//! 4. A group's **strongest** contribution stands for the whole group. The
//!    **adjusted** confidence combines the group maxima with `F`'s combinator.
//!    Under weakest-link, duplicated evidence cannot inflate a minimum, so
//!    `adjusted == computed`. Under noisy-OR, `adjusted <= computed`, equal
//!    exactly when every group holds one contributing premise.
//! 5. A premise that is retracted or absent forces the combination to `0.0`
//!    under both combinators; such a fact reports `adjusted == computed == 0`.
//! 6. **Inflation** is `computed - adjusted`. An echo is a fact whose
//!    inflation is positive.
//!
//! When every group member is a copy of one source (each premise derived from
//! the same root at that root's confidence), the adjusted value is the exact
//! possible-worlds probability: the guide's `noisy_or{b = 0.6, c = 0.6}` from a
//! shared `r = 0.6` reports `computed = 0.84`, `adjusted = 0.6`. In general it
//! corrects only `F`'s own combination; a noisy-OR premise that is itself
//! inflated is reported as its own finding by the audit.
//!
//! Each group also names its **shared evidence**: the leaf facts (no visible
//! lineage, or retracted) that two or more of its members read. Those are
//! the sources the "agreement" actually rests on.
//!
//! # Cost and safety
//!
//! Read-only: no write, no stored index, no new lock. One call reads every
//! lineage record once and builds the reads graph under one `historical` read
//! guard (as [`trust_dependents`](AletheiaDB::trust_dependents) does); each
//! examined fact then takes one more read guard for its combination. Evidence
//! is a breadth-first walk per premise, so a fact costs
//! `O(premises x evidence)`. Gated behind `semantic-reasoning`.
//!
//! Plan: `docs/plans/2026-12-15-corroboration-audit.md`.
//!
//! # Breaking sets
//!
//! [`AletheiaDB::breaking_sets`] asks the follow-up question: independent or
//! not, **how many premises must be wrong before this conclusion falls below a
//! line**, and which ones? It is the minimal-cut-set question of fault tree
//! analysis, asked of a derivation.
//!
//! 1. The **premises** are the live leaves the trust evaluator reads for the
//!    conclusion, at one transaction time and valid time (now).
//! 2. A premise is **discredited** when its head is read as if it had declared
//!    confidence `0.0`: what
//!    [`computed_confidence`](AletheiaDB::computed_confidence) reports once the
//!    premise is rewritten at `0.0`. This is milder than a retraction, which
//!    zeroes every direct dependent even under noisy-OR and so hides
//!    corroboration.
//! 3. A **breaking set** is a set of premises that, discredited together, puts
//!    the conclusion strictly below the threshold. It is **minimal** when no
//!    proper subset breaks the conclusion. Discrediting a premise never raises
//!    a confidence, so every superset of a breaking set breaks too, and the
//!    minimal sets describe all of them.
//! 4. Sets are searched by size, smallest first, up to `max_size` premises and
//!    `max_evaluations` what-if evaluations. `searched_size` is the largest
//!    size searched completely: every minimal set up to that size is listed.
//!
//! Plan: `docs/plans/2026-12-22-breaking-sets.md`.
//!
//! # Example
//!
//! ```rust
//! # #[cfg(feature = "semantic-reasoning")]
//! # fn main() -> aletheiadb::core::error::Result<()> {
//! use aletheiadb::AletheiaDB;
//! use aletheiadb::experimental::reasoning::corroboration::CorroborationQuery;
//!
//! let db = AletheiaDB::new()?;
//! let audit = db.corroboration_audit(&CorroborationQuery::new())?;
//! for echo in &audit.findings {
//!     println!(
//!         "{:?}: computed {:.3}, independent evidence supports {:.3} ({} line(s))",
//!         echo.fact.entity,
//!         echo.computed,
//!         echo.adjusted,
//!         echo.independent_lines(),
//!     );
//! }
//! # Ok(())
//! # }
//! # #[cfg(not(feature = "semantic-reasoning"))]
//! # fn main() {}
//! ```

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use crate::AletheiaDB;
use crate::core::error::{Error, QueryError, Result};
use crate::core::id::{EntityId, VersionId};
use crate::core::lineage::LineageRef;
use crate::core::temporal::{Timestamp, time};
use crate::experimental::reasoning::trust_propagation::{TrustCombinator, clamp01, combine_values};

/// Findings returned when the caller sets no limit.
pub const DEFAULT_CORROBORATION_LIMIT: usize = 100;
/// Largest number of findings a caller may ask for.
pub const MAX_CORROBORATION_LIMIT: usize = 10_000;

/// Largest breaking set searched for when the caller sets no size.
pub const DEFAULT_BREAKING_SIZE: usize = 3;
/// Largest breaking set a caller may search for.
pub const MAX_BREAKING_SIZE: usize = 8;
/// What-if evaluations spent when the caller sets no budget.
pub const DEFAULT_BREAKING_EVALUATIONS: usize = 10_000;
/// Largest number of what-if evaluations a caller may ask for.
pub const MAX_BREAKING_EVALUATIONS: usize = 1_000_000;

/// One premise of a derived fact and what it contributed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PremiseSupport {
    /// The premise as the derived fact's lineage record cites it.
    pub premise: LineageRef,
    /// The value the trust evaluator combined for it; `None` when its missing
    /// confidence was dropped by `MissingConfidencePolicy::Ignore`.
    pub contribution: Option<f64>,
}

/// Premises whose evidence overlaps, directly or through other members.
#[derive(Debug, Clone, PartialEq)]
pub struct EvidenceGroup {
    /// Members, in the order the lineage record cites them.
    pub premises: Vec<PremiseSupport>,
    /// Leaf facts read by two or more members, ascending. Empty for a
    /// one-member group.
    pub shared_evidence: Vec<EntityId>,
    /// The largest member contribution; `None` when every member was dropped.
    pub strongest: Option<f64>,
}

/// How independent the support of one derived fact is.
#[derive(Debug, Clone, PartialEq)]
pub struct Corroboration {
    /// The visible head whose lineage was combined.
    pub fact: LineageRef,
    /// The combinator its label's trust policy applies.
    pub combinator: TrustCombinator,
    /// The computed confidence, as
    /// [`computed_confidence`](AletheiaDB::computed_confidence) reports it.
    pub computed: f64,
    /// The combination with each evidence group counted once.
    pub adjusted: f64,
    /// `computed - adjusted`, never negative.
    pub inflation: f64,
    /// Evidence groups, ordered by their first member's citation position.
    pub groups: Vec<EvidenceGroup>,
}

impl Corroboration {
    /// Evidence groups that contribute a value: the number of independent
    /// lines of evidence behind the fact.
    #[must_use]
    pub fn independent_lines(&self) -> usize {
        self.groups.iter().filter(|g| g.strongest.is_some()).count()
    }

    /// Premises that contribute a value.
    #[must_use]
    pub fn contributing_premises(&self) -> usize {
        self.groups
            .iter()
            .flat_map(|g| &g.premises)
            .filter(|p| p.contribution.is_some())
            .count()
    }
}

/// Bounds for [`AletheiaDB::corroboration_audit`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CorroborationQuery {
    /// Most findings to return (`1..=MAX_CORROBORATION_LIMIT`).
    pub limit: usize,
    /// Report only facts whose inflation is strictly above this
    /// (`0.0 <= min_inflation < 1.0`).
    pub min_inflation: f64,
}

impl Default for CorroborationQuery {
    fn default() -> Self {
        Self::new()
    }
}

impl CorroborationQuery {
    /// Every echo, default limit.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            limit: DEFAULT_CORROBORATION_LIMIT,
            min_inflation: 0.0,
        }
    }

    /// Return at most `limit` findings.
    #[must_use]
    pub const fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Report only inflation strictly above `min_inflation`.
    #[must_use]
    pub const fn with_min_inflation(mut self, min_inflation: f64) -> Self {
        self.min_inflation = min_inflation;
        self
    }
}

/// The answer to [`AletheiaDB::corroboration_audit`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CorroborationAudit {
    /// Echoes, largest inflation first, then by fact.
    pub findings: Vec<Corroboration>,
    /// Live derived facts whose combination was examined.
    pub facts_checked: usize,
    /// More findings passed the threshold than `limit` allowed.
    pub truncated: bool,
}

/// What to break, and how hard to search (see
/// [`AletheiaDB::breaking_sets`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BreakingSetQuery {
    /// The conclusion under test.
    pub conclusion: EntityId,
    /// The line it must fall strictly below (`0.0 < threshold <= 1.0`).
    pub threshold: f64,
    /// Largest set searched for (`1..=MAX_BREAKING_SIZE`).
    pub max_size: usize,
    /// Most what-if evaluations spent (`1..=MAX_BREAKING_EVALUATIONS`).
    pub max_evaluations: usize,
}

impl BreakingSetQuery {
    /// The sets that put `conclusion` below `threshold`, default bounds.
    #[must_use]
    pub const fn new(conclusion: EntityId, threshold: f64) -> Self {
        Self {
            conclusion,
            threshold,
            max_size: DEFAULT_BREAKING_SIZE,
            max_evaluations: DEFAULT_BREAKING_EVALUATIONS,
        }
    }

    /// Search for sets of at most `max_size` premises.
    #[must_use]
    pub const fn with_max_size(mut self, max_size: usize) -> Self {
        self.max_size = max_size;
        self
    }

    /// Spend at most `max_evaluations` what-if evaluations.
    #[must_use]
    pub const fn with_max_evaluations(mut self, max_evaluations: usize) -> Self {
        self.max_evaluations = max_evaluations;
        self
    }

    fn validate(&self) -> Result<()> {
        if !(self.threshold > 0.0 && self.threshold <= 1.0) {
            return Err(invalid(
                "threshold",
                format!("must be in (0.0, 1.0], got {}", self.threshold),
            ));
        }
        for (name, value, max) in [
            ("max_size", self.max_size, MAX_BREAKING_SIZE),
            (
                "max_evaluations",
                self.max_evaluations,
                MAX_BREAKING_EVALUATIONS,
            ),
        ] {
            if value == 0 || value > max {
                return Err(invalid(
                    name,
                    format!("must be between 1 and {max}, got {value}"),
                ));
            }
        }
        Ok(())
    }
}

/// Premises that, discredited together, put the conclusion below the line,
/// none of which can be left out.
#[derive(Debug, Clone, PartialEq)]
pub struct BreakingSet {
    /// The premises, as their visible heads, ascending by entity. Empty when
    /// the conclusion is already below the line.
    pub premises: Vec<LineageRef>,
    /// The conclusion's computed confidence with them discredited.
    pub confidence: f64,
}

/// The answer to [`AletheiaDB::breaking_sets`].
#[derive(Debug, Clone, PartialEq)]
pub struct BreakingSets {
    /// The conclusion's computed confidence now.
    pub confidence: f64,
    /// Live leaves the evaluator reads for the conclusion.
    pub premises: Vec<LineageRef>,
    /// Minimal breaking sets found, fewest premises first, then in premise
    /// order.
    pub sets: Vec<BreakingSet>,
    /// Every set of this many premises or fewer was accounted for. Below
    /// `max_size` only when the evaluation budget ran out.
    pub searched_size: usize,
    /// The evaluator hit its hard depth backstop: premises beyond it are not
    /// listed, and the values treat the cut facts as leaves.
    pub truncated: bool,
}

impl BreakingSets {
    /// The fewest premises that must be wrong for the conclusion to fall below
    /// the line: `Some(0)` when it is already below it, `Some(1)` when a single
    /// premise carries it. `None` when no such set was found, which proves
    /// that more than `searched_size` premises must be wrong.
    ///
    /// When the budget runs out part-way through a size, sets of that size may
    /// already be listed; the answer is still the minimum, because every
    /// smaller size was searched completely.
    #[must_use]
    pub fn resilience(&self) -> Option<usize> {
        self.sets.first().map(|set| set.premises.len())
    }
}

/// What [`minimal_breaking_sets`] found: each minimal set as ascending
/// indexes with the value its evaluation returned, and the largest size
/// searched completely.
type SetSearch = (Vec<(Vec<usize>, f64)>, usize);

/// Every minimal subset of `0..n` with at most `max_size` members for which
/// `breaks` returns a value, by size and then lexicographically, spending at
/// most `budget` calls. The empty set is not tried.
///
/// `breaks` must be monotone (a superset of a breaking set breaks). A
/// candidate that contains a found set is then skipped without a call, and
/// whatever is found has no smaller breaking subset, because all smaller sizes
/// were searched first.
fn minimal_breaking_sets(
    n: usize,
    max_size: usize,
    budget: usize,
    mut breaks: impl FnMut(&[usize]) -> Result<Option<f64>>,
) -> Result<SetSearch> {
    let mut found: Vec<(Vec<usize>, f64)> = Vec::new();
    let mut spent = 0;
    for size in 1..=max_size.min(n) {
        let mut candidate: Vec<usize> = (0..size).collect();
        loop {
            let covered = found
                .iter()
                .any(|(set, _)| set.iter().all(|i| candidate.binary_search(i).is_ok()));
            if !covered {
                if spent == budget {
                    return Ok((found, size - 1));
                }
                spent += 1;
                if let Some(value) = breaks(&candidate)? {
                    found.push((candidate.clone(), value));
                }
            }
            if !next_combination(&mut candidate, n) {
                break;
            }
        }
    }
    Ok((found, max_size))
}

/// Advance `candidate` (ascending indexes below `n`) to the next combination
/// of the same size in lexicographic order; `false` after the last one.
fn next_combination(candidate: &mut [usize], n: usize) -> bool {
    let size = candidate.len();
    let Some(slot) = (0..size).rfind(|&i| candidate[i] < n - size + i) else {
        return false;
    };
    let first = candidate[slot] + 1;
    for (offset, index) in candidate[slot..].iter_mut().enumerate() {
        *index = first + offset;
    }
    true
}

/// Partition premises into evidence groups: connected components of "their
/// evidence sets intersect". Each group lists premise indexes ascending;
/// groups are ordered by their smallest index.
#[must_use]
pub fn evidence_groups(evidence: &[BTreeSet<EntityId>]) -> Vec<Vec<usize>> {
    let mut parent: Vec<usize> = (0..evidence.len()).collect();
    let mut owner: HashMap<EntityId, usize> = HashMap::new();
    for (index, facts) in evidence.iter().enumerate() {
        for fact in facts {
            match owner.get(fact) {
                Some(&other) => union(&mut parent, index, other),
                None => {
                    owner.insert(*fact, index);
                }
            }
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for index in 0..evidence.len() {
        let root = find(&mut parent, index);
        groups.entry(root).or_default().push(index);
    }
    let mut groups: Vec<Vec<usize>> = groups.into_values().collect();
    groups.sort_unstable_by_key(|g| g.first().copied());
    groups
}

fn find(parent: &mut [usize], mut index: usize) -> usize {
    while parent[index] != index {
        parent[index] = parent[parent[index]];
        index = parent[index];
    }
    index
}

fn union(parent: &mut [usize], a: usize, b: usize) {
    let (ra, rb) = (find(parent, a), find(parent, b));
    // The smaller index stays the representative, so a group's root is its
    // first member.
    if ra < rb {
        parent[rb] = ra;
    } else {
        parent[ra] = rb;
    }
}

/// The largest contribution among `members`; `None` when all were dropped.
#[must_use]
pub fn strongest(contributions: &[Option<f64>], members: &[usize]) -> Option<f64> {
    members
        .iter()
        .filter_map(|&i| contributions.get(i).copied().flatten())
        .map(clamp01)
        .reduce(f64::max)
}

/// `combinator` over each group's strongest contribution. Under
/// weakest-link this equals the plain combination (a minimum ignores
/// duplicates), so the plain combination is returned.
#[must_use]
pub fn adjusted_confidence(
    contributions: &[Option<f64>],
    groups: &[Vec<usize>],
    combinator: TrustCombinator,
) -> f64 {
    match combinator {
        TrustCombinator::WeakestLink => combine_values(contributions, combinator).0,
        TrustCombinator::NoisyOr => {
            let maxima: Vec<Option<f64>> = groups
                .iter()
                .map(|members| strongest(contributions, members))
                .collect();
            combine_values(&maxima, combinator).0
        }
    }
}

/// `start` and every fact it reads transitively over `reads` (fact -> the
/// facts its value reads). Facts absent from `reads` are leaves.
fn evidence_of(reads: &HashMap<EntityId, Vec<EntityId>>, start: EntityId) -> BTreeSet<EntityId> {
    let mut seen: BTreeSet<EntityId> = BTreeSet::from([start]);
    let mut queue: VecDeque<EntityId> = VecDeque::from([start]);
    while let Some(fact) = queue.pop_front() {
        for &next in reads.get(&fact).map_or(&[][..], Vec::as_slice) {
            if seen.insert(next) {
                queue.push_back(next);
            }
        }
    }
    seen
}

fn invalid(parameter: &str, reason: String) -> Error {
    Error::Query(QueryError::InvalidParameter {
        parameter: parameter.to_string(),
        reason,
    })
}

impl AletheiaDB {
    /// How independent the support of `fact`'s computed confidence is (see the
    /// [module docs](self) for the rule). Nothing is written.
    ///
    /// Returns `Ok(None)` when `fact`'s visible head is retracted or deleted,
    /// or has no lineage: there is no combination to audit.
    ///
    /// # Errors
    ///
    /// A not-found storage error if `fact` does not exist.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn corroboration(&self, fact: EntityId) -> Result<Option<Corroboration>> {
        let Some(head) = self.newest_version(fact)? else {
            return Ok(None);
        };
        let tt = time::now();
        let reads = self.trust_reads(tt);
        Ok(self.corroboration_at(head, &reads, tt))
    }

    /// Every live derived fact whose computed confidence counts shared
    /// evidence more than once, largest inflation first. Nothing is written.
    ///
    /// # Errors
    ///
    /// `QueryError::InvalidParameter` (`INVALID_ARGUMENT`) when `limit` is `0`
    /// or above [`MAX_CORROBORATION_LIMIT`], or `min_inflation` is not in
    /// `[0.0, 1.0)`.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn corroboration_audit(&self, query: &CorroborationQuery) -> Result<CorroborationAudit> {
        if query.limit == 0 || query.limit > MAX_CORROBORATION_LIMIT {
            return Err(invalid(
                "limit",
                format!(
                    "must be between 1 and {MAX_CORROBORATION_LIMIT}, got {}",
                    query.limit
                ),
            ));
        }
        if !(0.0..1.0).contains(&query.min_inflation) {
            return Err(invalid(
                "min_inflation",
                format!("must be in [0.0, 1.0), got {}", query.min_inflation),
            ));
        }
        let tt = time::now();
        let reads = self.trust_reads(tt);
        let mut facts_checked = 0;
        let mut findings: Vec<Corroboration> = Vec::new();
        let heads = self.derived_facts();
        for head in heads.into_iter().filter(|h| reads.contains_key(&h.entity)) {
            let Some(found) = self.corroboration_at(head, &reads, tt) else {
                continue;
            };
            facts_checked += 1;
            if found.inflation > query.min_inflation {
                findings.push(found);
            }
        }
        findings.sort_by(|a, b| {
            b.inflation
                .total_cmp(&a.inflation)
                .then_with(|| a.fact.entity.cmp(&b.fact.entity))
        });
        let truncated = findings.len() > query.limit;
        findings.truncate(query.limit);
        Ok(CorroborationAudit {
            findings,
            facts_checked,
            truncated,
        })
    }

    /// The smallest sets of premises that, if they all turned out to be
    /// worthless, would put `query.conclusion` below `query.threshold` (see
    /// [Breaking sets](self#breaking-sets) for the rule). Nothing is written.
    ///
    /// A conclusion with no lineage is its own single premise. One that is
    /// already below the line, or is retracted or deleted (it scores `0.0`),
    /// reports one empty set.
    ///
    /// Each what-if walks the conclusion's lineage closure again, and `p`
    /// premises have `p choose k` sets of size `k`, so `max_evaluations` is
    /// what bounds the cost. The `historical` read guard is taken per
    /// evaluation, not held across the search.
    ///
    /// # Errors
    ///
    /// - `QueryError::InvalidParameter` (`INVALID_ARGUMENT`) when `threshold`
    ///   is not in `(0.0, 1.0]`, or `max_size` or `max_evaluations` is `0` or
    ///   above its maximum.
    /// - A not-found storage error if the conclusion does not exist.
    #[must_use = "this Result must be used; ignoring errors can lead to silent failures"]
    pub fn breaking_sets(&self, query: &BreakingSetQuery) -> Result<BreakingSets> {
        query.validate()?;
        let Some(conclusion) = self.newest_version(query.conclusion)? else {
            return Err(invalid("conclusion", "has no recorded version".to_string()));
        };
        let tt = time::now();

        // The evaluator asks about every live leaf it reads, so recording the
        // questions yields its premises without a second walk to keep in step.
        let read: RefCell<BTreeSet<VersionId>> = RefCell::default();
        let (confidence, _, truncated) =
            self.computed_confidence_if_rerated(conclusion, tt, &|version| {
                read.borrow_mut().insert(version);
                None
            })?;
        let premises = self.version_refs(&read.into_inner());

        let (sets, searched_size) = if confidence < query.threshold {
            (vec![(Vec::new(), confidence)], query.max_size)
        } else {
            minimal_breaking_sets(
                premises.len(),
                query.max_size,
                query.max_evaluations,
                |members| {
                    let discredited: HashSet<VersionId> =
                        members.iter().map(|&i| premises[i].version).collect();
                    let (_, after, _) =
                        self.computed_confidence_if_rerated(conclusion, tt, &|version| {
                            discredited.contains(&version).then_some(0.0)
                        })?;
                    Ok((after < query.threshold).then_some(after))
                },
            )?
        };
        let sets = sets
            .into_iter()
            .map(|(members, confidence)| BreakingSet {
                premises: members.iter().map(|&i| premises[i]).collect(),
                confidence,
            })
            .collect();
        Ok(BreakingSets {
            confidence,
            premises,
            sets,
            searched_size,
            truncated,
        })
    }

    /// Each version with the entity it belongs to, ascending by entity.
    fn version_refs(&self, versions: &BTreeSet<VersionId>) -> Vec<LineageRef> {
        let historical = self.historical.read();
        let mut refs: Vec<LineageRef> = versions
            .iter()
            .filter_map(|&version| {
                let entity = historical
                    .node_version_any_tier(version)
                    .map(|v| EntityId::Node(v.node_id))
                    .or_else(|| {
                        historical
                            .edge_version_any_tier(version)
                            .map(|v| EntityId::Edge(v.edge_id))
                    })?;
                Some(LineageRef::new(entity, version))
            })
            .collect();
        refs.sort_unstable_by_key(|r| r.entity);
        refs
    }

    /// The newest listed version of `fact`.
    fn newest_version(&self, fact: EntityId) -> Result<Option<LineageRef>> {
        let version = match fact {
            EntityId::Node(id) => self
                .get_node_history(id)?
                .versions
                .last()
                .map(|v| v.version_id),
            EntityId::Edge(id) => self
                .get_edge_history(id)?
                .versions
                .last()
                .map(|v| v.version_id),
        };
        Ok(version.map(|version| LineageRef::new(fact, version)))
    }

    /// The evaluator's reads graph at `tt`: each live derived fact -> the
    /// facts its visible head's lineage cites.
    fn trust_reads(&self, tt: Timestamp) -> HashMap<EntityId, Vec<EntityId>> {
        self.trust_inputs_as_of(&self.derived_facts(), tt)
            .into_iter()
            .map(|(head, sources)| (head.entity, sources.iter().map(|s| s.entity).collect()))
            .collect()
    }

    /// One recorded derived version per entity, ordered by entity.
    fn derived_facts(&self) -> Vec<LineageRef> {
        self.lineage
            .records()
            .into_iter()
            .map(|record| (record.derived.entity, record.derived))
            .collect::<BTreeMap<EntityId, LineageRef>>()
            .into_values()
            .collect()
    }

    fn corroboration_at(
        &self,
        fact: LineageRef,
        reads: &HashMap<EntityId, Vec<EntityId>>,
        tt: Timestamp,
    ) -> Option<Corroboration> {
        let combination = self.trust_combination(fact, tt)?;
        let evidence: Vec<BTreeSet<EntityId>> = combination
            .inputs
            .iter()
            .map(|input| evidence_of(reads, input.source.entity))
            .collect();
        let contributions: Vec<Option<f64>> = combination
            .inputs
            .iter()
            .map(|input| input.contribution)
            .collect();
        let member_groups = evidence_groups(&evidence);
        let dominated = combination.inputs.iter().any(|input| input.dominating);
        let adjusted = if dominated {
            combination.value
        } else {
            adjusted_confidence(&contributions, &member_groups, combination.combinator)
        };
        let groups = member_groups
            .iter()
            .map(|members| EvidenceGroup {
                premises: members
                    .iter()
                    .map(|&i| PremiseSupport {
                        premise: combination.inputs[i].source,
                        contribution: contributions[i],
                    })
                    .collect(),
                shared_evidence: shared_leaves(&evidence, members, reads),
                strongest: strongest(&contributions, members),
            })
            .collect();
        Some(Corroboration {
            fact: combination.head,
            combinator: combination.combinator,
            computed: combination.value,
            adjusted,
            inflation: (combination.value - adjusted).max(0.0),
            groups,
        })
    }
}

/// Leaf facts (not derived in `reads`) in the evidence of two or more
/// `members`, ascending.
fn shared_leaves(
    evidence: &[BTreeSet<EntityId>],
    members: &[usize],
    reads: &HashMap<EntityId, Vec<EntityId>>,
) -> Vec<EntityId> {
    let mut seen_by: BTreeMap<EntityId, usize> = BTreeMap::new();
    for &member in members {
        for fact in &evidence[member] {
            *seen_by.entry(*fact).or_default() += 1;
        }
    }
    seen_by
        .into_iter()
        .filter(|(fact, count)| *count >= 2 && !reads.contains_key(fact))
        .map(|(fact, _)| fact)
        .collect()
}

#[cfg(test)]
mod breaking_tests;
#[cfg(test)]
mod tests;
