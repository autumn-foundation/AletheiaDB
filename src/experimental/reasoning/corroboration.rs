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

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use crate::AletheiaDB;
use crate::core::error::{Error, QueryError, Result};
use crate::core::id::EntityId;
use crate::core::lineage::LineageRef;
use crate::core::temporal::{Timestamp, time};
use crate::experimental::reasoning::trust_propagation::{TrustCombinator, clamp01, combine_values};

/// Findings returned when the caller sets no limit.
pub const DEFAULT_CORROBORATION_LIMIT: usize = 100;
/// Largest number of findings a caller may ask for.
pub const MAX_CORROBORATION_LIMIT: usize = 10_000;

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
        let head = match fact {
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
        let Some(version) = head else {
            return Ok(None);
        };
        let tt = time::now();
        let reads = self.trust_reads(tt);
        Ok(self.corroboration_at(LineageRef::new(fact, version), &reads, tt))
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
mod tests;
