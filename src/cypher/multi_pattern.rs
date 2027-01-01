//! Multi-variable, multi-pattern `MATCH` evaluation (Issue #549).
//!
//! AletheiaDB's standard query pipeline is a Volcano pull-iterator tree whose
//! rows carry exactly **one** entity ([`QueryRow::entity`]). That single-entity
//! shape cannot represent a query that binds and returns more than one variable
//! (`MATCH (a),(b) RETURN a, b`) or joins several comma-separated patterns, so
//! routing such a query through the standard converter silently drops variables
//! or concatenates un-joined scans -- a wrong answer.
//!
//! This module is a **contained** Cypher-level evaluator for the read-only
//! multi-variable subset. It reuses the database's public primitives (label
//! scans, adjacency, property access) and materializes rows carrying
//! [`QueryRow::bindings`] (named `variable -> entity`) and/or
//! [`QueryRow::columns`] (scalar projections). It never disturbs the existing
//! single-entity path: only queries the router
//! ([`super::exec::needs_multi_binding`]) classifies as multi-variable reach it.
//!
//! # v1 semantics
//!
//! * **Relationship-uniqueness (openCypher isomorphism).** Each relationship is
//!   traversed **at most once** within a single `MATCH` clause -- both inside one
//!   pattern and across the comma-separated patterns of the clause. The set of
//!   already-traversed edge ids is threaded through every candidate binding
//!   branch (see [`PartialBinding`]); reusing an edge yields no match, exactly
//!   as openCypher requires (`MATCH (x)-[:R]-(y)-[:R]-(z)` over a single edge
//!   returns zero rows).
//! * **Three-valued `WHERE`.** Predicate evaluation is Kleene three-valued
//!   ([`Tri`]): a comparison with a null/absent operand is `Null`, `NOT Null` is
//!   `Null`, and a row is kept **iff** its predicate evaluates to `True` (both
//!   `Null` and `False` drop it). This makes `WHERE NOT (a.x = 5)` drop a row
//!   whose `a.x` is absent, per openCypher.
//! * **Bounded materialization.** The intermediate binding set is capped at the
//!   configured `max_schema_as_of_entities` limit (see FIX #6) so a pathological
//!   Cartesian product (`MATCH (a),(b),(c)`) cannot exhaust memory; exceeding
//!   the cap is a structured [`CypherError`], never an OOM. The cap is checked
//!   as each binding is added, including inside the first pattern.
//! * **Resource limits.** The matcher polls the query's wall-clock deadline as
//!   it walks, so a match that runs past its timeout stops with
//!   [`CypherError::ResourceExhausted`]. The caller applies the row and memory
//!   dimensions to the result stream.
//! * **WHERE pushdown (Issue #3831).** The matcher checks each top-level `AND`
//!   conjunct when it binds the last variable of that conjunct. If the check
//!   fails, the matcher stops that branch immediately. This keeps the bindings
//!   below the cap when the `WHERE` is selective. The matcher uses pushdown only
//!   if no conjunct can cause an error. If a conjunct can cause an error, the
//!   matcher applies the full predicate after the match. The result rows and
//!   their order do not change.
//! * **Index anchors.** When a pattern's first node has a string or bool
//!   equality on an indexed `(label, property)` -- an inline property or a
//!   pushed `WHERE` conjunct on that node alone -- its candidates come from
//!   the index bucket instead of a scan of every node. A pushed `IN` list, or
//!   an `OR` of equalities on one property, reads one bucket for each value,
//!   and numbers in it compare by value. The element check and
//!   the pushed conjuncts still run on each candidate, so the rows do not
//!   change. A number does not anchor on the equality index, because `=`
//!   compares `Int` and `Float` by value and that index does not. An ordered
//!   index anchors numbers, ranges and `STARTS WITH` too.
//! * **Index anchors on a later node.** When such an index gives far fewer nodes
//!   for a later node than there are first nodes, the matcher walks the edges
//!   back from them and tries only the first nodes it finds (`later_node`).
//! * **`LIMIT` stops the match.** With a `LIMIT` and no `ORDER BY` or
//!   `DISTINCT`, the matcher stops when it has `SKIP + LIMIT` rows
//!   (`first_rows`). They are the first rows of the full match, in the same
//!   order.
//! * **Parameters.** An unbound `$param` in a pattern or in `WHERE` always
//!   causes an error, before the match starts.
//!
//! # House rule
//!
//! Anything this evaluator cannot answer **correctly** is rejected with a
//! structured [`CypherError::UnsupportedFeature`]; it never returns a
//! silently-wrong row. v1 rejects: `OPTIONAL MATCH`, `WITH`, temporal `AS OF`,
//! aggregates in `RETURN`, and variable-length relationships inside a bound
//! pattern.
//!
//! # Remaining v1 limitations
//!
//! Bindings carry cloned entities (not ids) through the Cartesian product, so a
//! wide product clones each entity per branch -- a deliberate simplicity/perf
//! tradeoff. Carrying ids and resolving lazily is tracked as a follow-up
//! (`TODO(perf #549-followup)`).

use std::borrow::Cow;
use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::core::error::Result as CoreResult;
use crate::core::graph::{Edge, Node};
use crate::core::hasher::IdHashBuilder;
use crate::core::id::{EdgeId, NodeId};
use crate::core::property::PropertyValue;
use crate::core::property::numeric::{cmp_int_float, query_eq};
use crate::db::AletheiaDB;
use crate::index::ordered_property_index::{OrderedPropertyIndex, ValueRange};
use crate::query::executor::iterators::{ResolvedKeys, ValueKey};
use crate::query::executor::{EntityResult, QueryResults, QueryRow, ResultIterator};
use crate::query::limits::{LimitDimension, QueryResourceLimits};

use super::ast::{
    CypherCompOp, CypherDirection, CypherExpr, CypherNodePattern, CypherPattern,
    CypherPatternElement, CypherRelPattern, CypherReturn, CypherReturnItem, CypherStatement,
    CypherValue,
};
use super::converter::CypherParameterValue;
use super::error::CypherError;
use super::order_by;

mod first_rows;
mod later_node;

/// An ordered set of `variable -> entity` bindings for one candidate row.
///
// TODO(perf #549-followup): carry entity *ids* instead of cloned entities
// through the Cartesian product; a wide product currently clones each entity
// once per surviving branch.
pub(crate) type Binding = Vec<(String, EntityResult)>;

/// A projected row paired with its still-full pattern binding (needed to
/// evaluate `ORDER BY` expressions and `DISTINCT` keys after projection).
type ProjectedRow = (Binding, QueryRow);

/// A row's evaluated `ORDER BY` sort key: one optional scalar per key
/// expression (`None` == null).
type SortKey = Vec<Option<PropertyValue>>;

/// A candidate binding branch during matching: the `variable -> entity`
/// assignments accumulated so far plus the set of relationship edge ids already
/// traversed by this branch.
///
/// The `used_edges` set enforces openCypher **relationship-uniqueness**: an edge
/// may be traversed at most once per `MATCH` clause. It is threaded through the
/// whole clause -- across every pattern element AND across the comma-separated
/// patterns. The edge walk shares one binding across its branches (push,
/// recurse, pop) and clones it only into a completed row.
#[derive(Clone, Default)]
struct PartialBinding {
    vars: Binding,
    used_edges: HashSet<EdgeId, IdHashBuilder>,
}

/// The completed bindings of a match, and how many of them the caller needs.
struct Matches {
    rows: Vec<PartialBinding>,
    /// The walk stops when `rows` has this many bindings.
    goal: usize,
}

impl Matches {
    /// Collect every binding.
    const fn all() -> Self {
        Self::first(usize::MAX)
    }

    /// Collect the first `goal` bindings.
    const fn first(goal: usize) -> Self {
        Self {
            rows: Vec::new(),
            goal,
        }
    }

    const fn is_full(&self) -> bool {
        self.rows.len() >= self.goal
    }
}

/// Kleene three-valued truth for `WHERE` predicate evaluation.
///
/// openCypher predicates are three-valued: a comparison involving a null/absent
/// operand is `Null`, not `False`. A `WHERE` clause keeps a row **iff** the
/// predicate is [`Tri::True`]; both [`Tri::False`] and [`Tri::Null`] drop it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tri {
    True,
    False,
    Null,
}

impl Tri {
    /// A definite boolean lifts to `True`/`False` (never `Null`).
    fn from_bool(b: bool) -> Tri {
        if b { Tri::True } else { Tri::False }
    }

    /// Kleene negation: `NOT Null = Null`.
    fn not(self) -> Tri {
        match self {
            Tri::True => Tri::False,
            Tri::False => Tri::True,
            Tri::Null => Tri::Null,
        }
    }

    /// Kleene conjunction: any `False` => `False`, else any `Null` => `Null`.
    fn and(self, other: Tri) -> Tri {
        match (self, other) {
            (Tri::False, _) | (_, Tri::False) => Tri::False,
            (Tri::True, Tri::True) => Tri::True,
            _ => Tri::Null,
        }
    }

    /// Kleene disjunction: any `True` => `True`, else any `Null` => `Null`.
    fn or(self, other: Tri) -> Tri {
        match (self, other) {
            (Tri::True, _) | (_, Tri::True) => Tri::True,
            (Tri::False, Tri::False) => Tri::False,
            _ => Tri::Null,
        }
    }
}

/// Entry point: evaluate a multi-variable `MATCH` statement into result rows.
///
/// Invoked from `AletheiaDB::execute_multi_pattern` after the router
/// ([`super::exec::needs_multi_binding`]) has classified the statement as
/// multi-variable. Returns a materialized [`QueryResults`] stream.
///
/// # Errors
///
/// Returns [`CypherError::UnsupportedFeature`] for any construct outside the v1
/// subset (see the module docs), and [`CypherError::SemanticError`] for a
/// structurally malformed pattern or a reference to an unbound variable.
pub fn evaluate(
    db: &AletheiaDB,
    statement: &CypherStatement,
    params: &HashMap<String, CypherParameterValue>,
) -> Result<QueryResults, CypherError> {
    evaluate_limited(db, statement, params, &db.default_query_limits())
}

/// [`evaluate`] under already-resolved per-query resource `limits`.
///
/// The matcher polls `limits.deadline` while it enumerates bindings, so a
/// match that does not finish in time stops with
/// [`CypherError::ResourceExhausted`] instead of running to its end. The
/// caller applies the row and memory dimensions to the returned stream.
///
/// # Errors
///
/// As [`evaluate`], plus [`CypherError::ResourceExhausted`] when the deadline
/// passes during the match.
pub(crate) fn evaluate_limited(
    db: &AletheiaDB,
    statement: &CypherStatement,
    params: &HashMap<String, CypherParameterValue>,
    limits: &QueryResourceLimits,
) -> Result<QueryResults, CypherError> {
    let CypherStatement::Match {
        optional,
        pattern,
        where_clause,
        return_clause,
        temporal,
        // A restricting namespace scope on a multi-pattern MATCH is rejected
        // up front in `plan_cypher` (fail-closed, Issue #3349); only a
        // non-restricting `All` (no filter) reaches the evaluator, which is a
        // no-op here, so the clause is intentionally ignored.
        namespace: _,
        with_clauses,
        optional_matches,
    } = statement
    else {
        return Err(CypherError::UnsupportedFeature(
            "multi-pattern evaluator requires a MATCH statement".to_string(),
        ));
    };

    // ---- v1 rejections (honest structured error, never a silently-wrong row).
    if *optional {
        return Err(CypherError::UnsupportedFeature(
            "OPTIONAL MATCH as the leading clause is not supported by the \
             multi-variable evaluator"
                .to_string(),
        ));
    }
    if !with_clauses.is_empty() {
        return Err(CypherError::UnsupportedFeature(
            "WITH projection is not supported alongside multi-variable pattern \
             binding"
                .to_string(),
        ));
    }
    if !optional_matches.is_empty() {
        return Err(CypherError::UnsupportedFeature(
            "OPTIONAL MATCH is not supported alongside multi-variable pattern \
             binding"
                .to_string(),
        ));
    }
    if temporal.is_some() {
        return Err(CypherError::UnsupportedFeature(
            "temporal AS OF qualifiers are not supported by the multi-variable \
             evaluator; multi-pattern binding is current-state only in v1"
                .to_string(),
        ));
    }
    for item in &return_clause.items {
        if let CypherReturnItem::Expression { expr, .. } = item
            && expr_has_aggregate(expr)
        {
            return Err(CypherError::UnsupportedFeature(
                "aggregation over a multi-variable pattern is not supported; \
                 RETURN the bound variables or their properties directly"
                    .to_string(),
            ));
        }
    }
    for p in pattern {
        for element in &p.elements {
            if let CypherPatternElement::Relationship(rel) = element
                && rel.depth.is_some()
            {
                return Err(CypherError::UnsupportedFeature(
                    "variable-length relationships inside a multi-variable \
                     bound pattern are not supported in v1"
                        .to_string(),
                ));
            }
        }
    }

    let mut return_clause = Cow::Borrowed(return_clause);
    if !return_clause.order_by.is_empty() {
        order_by::resolve_aliases(return_clause.to_mut())?;
    }
    let return_clause = return_clause.as_ref();

    // ---- Match the patterns and apply the WHERE clause (Issue #3831).
    let mut eval = MultiEval::new(
        db,
        params,
        pattern,
        where_clause.as_ref(),
        MatchKind::Read,
        limits.deadline,
    )?;
    eval.resolve_return_keys(return_clause);

    let entity_order = return_star_var_order(pattern);
    let skip = return_clause.skip.unwrap_or(0);
    let limit = return_clause.limit.unwrap_or(usize::MAX);
    let infallible = return_is_infallible(return_clause, pattern, params);

    // ---- Without a sort and without `DISTINCT`, only the first rows of the
    // match are returned, so stop there. An error in a later row must not stay
    // hidden, so this needs a `WHERE` and a `RETURN` that cannot fail.
    let stop_early = return_clause.limit.is_some()
        && return_clause.order_by.is_empty()
        && !return_clause.distinct
        && infallible
        && !matches!(eval.filter, WhereFilter::Post(_));
    let env = if stop_early {
        eval.match_first_rows(pattern, skip.saturating_add(limit))?
    } else {
        eval.match_env(pattern)?
    };

    // ---- Late projection: ORDER BY -> SKIP -> LIMIT on the bindings, then
    // project only the rows that are returned. `ORDER BY` reads the binding,
    // not the projected row, so the order is the same. This is used only if
    // projection can never fail: then projecting fewer rows cannot hide an
    // error. `DISTINCT` needs every projected row, so it projects first.
    if !return_clause.distinct && infallible {
        let mut bindings: Vec<Binding> = env.into_iter().map(|b| b.vars).collect();
        if !return_clause.order_by.is_empty() {
            eval.order_rows(
                &mut bindings,
                |b| b,
                return_clause,
                skip.saturating_add(limit),
            )?;
        }
        let rows = bindings
            .iter()
            .skip(skip)
            .take(limit)
            .map(|binding| eval.project(binding, return_clause, &entity_order))
            .collect::<Result<Vec<QueryRow>, CypherError>>()?;
        return Ok(QueryResults::new(Box::new(VecResultIterator::new(rows))));
    }

    // ---- Projection: each surviving binding becomes a QueryRow.
    let mut projected: Vec<ProjectedRow> = Vec::with_capacity(env.len());
    for binding in env {
        let row = eval.project(&binding.vars, return_clause, &entity_order)?;
        projected.push((binding.vars, row));
    }

    // ---- DISTINCT (dedupe by projected content) -> ORDER BY -> SKIP -> LIMIT.
    if return_clause.distinct {
        projected = distinct_rows(projected);
    }
    if !return_clause.order_by.is_empty() {
        eval.order_rows(
            &mut projected,
            |(binding, _)| binding,
            return_clause,
            skip.saturating_add(limit),
        )?;
    }
    let rows: Vec<QueryRow> = projected
        .into_iter()
        .skip(skip)
        .take(limit)
        .map(|(_, row)| row)
        .collect();

    Ok(QueryResults::new(Box::new(VecResultIterator::new(rows))))
}

/// Match a reading pattern list into its raw per-row variable bindings
/// (Issue #560).
///
/// This exposes the nested-loop pattern matcher used by [`evaluate`] for reuse
/// by the write-statement executor (`crate::cypher::mutation`): it returns every
/// consistent `variable -> entity` binding (all bound node **and** relationship
/// variables), *before* any projection, so the caller can drive `SET` / `DELETE`
/// off the matched entities.
///
/// Current-state only: patterns are matched against the live graph. The caller
/// is responsible for rejecting unsupported reading shapes (variable-length
/// relationships, etc.) before calling.
///
/// # Errors
///
/// Returns [`CypherError::SemanticError`] for a structurally malformed pattern
/// and [`CypherError::UnsupportedFeature`] if the intermediate binding count
/// exceeds the configured cap (mirroring [`evaluate`]).
pub(crate) fn match_bindings(
    db: &AletheiaDB,
    pattern: &[CypherPattern],
    where_clause: Option<&CypherExpr>,
    params: &HashMap<String, CypherParameterValue>,
) -> Result<Vec<Binding>, CypherError> {
    // A write is bounded by its transaction, not by a read deadline.
    let eval = MultiEval::new(db, params, pattern, where_clause, MatchKind::Write, None)?;
    let env = eval.match_env(pattern)?;

    Ok(env.into_iter().map(|b| b.vars).collect())
}

/// Convert a Cypher literal (resolving a `$param`) into a [`PropertyValue`]
/// (Issue #560).
///
/// Shared by the multi-pattern evaluator and the write-statement executor so
/// both resolve inline/`SET`/`CREATE` values identically.
///
/// # Errors
///
/// Returns [`CypherError::ParameterError`] if a referenced `$param` is unbound.
pub(crate) fn cypher_value_to_property(
    value: &CypherValue,
    params: &HashMap<String, CypherParameterValue>,
) -> Result<PropertyValue, CypherError> {
    Ok(match value {
        CypherValue::Null => PropertyValue::Null,
        CypherValue::Bool(b) => PropertyValue::Bool(*b),
        CypherValue::Int(n) => PropertyValue::Int(*n),
        CypherValue::Float(f) => PropertyValue::Float(*f),
        CypherValue::String(s) => PropertyValue::String(std::sync::Arc::from(s.as_str())),
        CypherValue::Vector(v) => PropertyValue::Vector(std::sync::Arc::clone(v)),
        CypherValue::Parameter(name) => {
            let param = params.get(name).ok_or_else(|| {
                CypherError::ParameterError(format!("unbound parameter: ${name}"))
            })?;
            param_to_property(param)
        }
    })
}

/// Which caller runs the matcher. It picks the binding-cap error text.
#[derive(Clone, Copy)]
enum MatchKind {
    /// A read `MATCH` ([`evaluate`]).
    Read,
    /// The reading part of a write statement ([`match_bindings`]).
    Write,
}

impl MatchKind {
    fn cap_message(self, cap: usize) -> String {
        match self {
            Self::Read => format!(
                "multi-pattern result exceeds {cap} intermediate bindings; add a more \
                 selective WHERE filter or labels to narrow the Cartesian product \
                 (configurable via max_schema_as_of_entities)"
            ),
            Self::Write => format!(
                "write reading pattern exceeds {cap} intermediate bindings; add a more \
                 selective WHERE filter or labels to narrow the match (configurable via \
                 max_schema_as_of_entities)"
            ),
        }
    }
}

/// Matcher steps between two reads of the clock once the precise window has
/// passed. A step clones one binding, so 64 steps take microseconds.
const DEADLINE_POLL_STRIDE: usize = 64;

/// Matcher steps at the start that each read the clock, so a slow first
/// step is cut promptly.
const PRECISE_DEADLINE_STEPS: usize = 4096;

/// The variables a predicate reads its operands from.
trait Scope {
    /// The entity bound to `var`, borrowed.
    fn entity(&self, var: &str) -> Option<EntityRef<'_>>;
}

impl Scope for Binding {
    fn entity(&self, var: &str) -> Option<EntityRef<'_>> {
        lookup(self, var).map(EntityRef::from)
    }
}

/// One stored node bound to one variable. The first-node scan tests its
/// conjuncts on this, so a node that fails them is never cloned.
struct NodeScope<'n> {
    var: &'n str,
    node: &'n Node,
}

impl Scope for NodeScope<'_> {
    fn entity(&self, var: &str) -> Option<EntityRef<'_>> {
        (self.var == var).then_some(EntityRef::Node(self.node))
    }
}

/// A borrowed bound entity whose properties a predicate can read.
#[derive(Clone, Copy)]
enum EntityRef<'b> {
    Node(&'b Node),
    Edge(&'b Edge),
    /// A bare id or a null binding: it has no properties to read.
    Bare,
}

impl<'b> From<&'b EntityResult> for EntityRef<'b> {
    fn from(entity: &'b EntityResult) -> Self {
        match entity {
            EntityResult::Node(n) => EntityRef::Node(n),
            EntityResult::Edge(e) => EntityRef::Edge(e),
            EntityResult::NodeId(_) | EntityResult::EdgeId(_) | EntityResult::Null => {
                EntityRef::Bare
            }
        }
    }
}

/// The literals and bound parameters that a statement tests against each
/// candidate, converted to [`PropertyValue`]s once. A string literal is an
/// `Arc<str>`, so converting it for each candidate costs a heap block each.
///
/// An entry is found by the address of its [`CypherValue`] in the statement,
/// which the borrow `'a` keeps in place. A value that is not in the table is
/// converted when it is read.
struct ResolvedLiterals<'a>(Vec<(&'a CypherValue, PropertyValue)>);

impl<'a> ResolvedLiterals<'a> {
    /// Upper bound on the table. The lookup is a linear scan, so a long `IN`
    /// list must not make it slower than the conversion it replaces.
    const MAX_LITERALS: usize = 8;

    /// Resolve the inline properties of `pattern` and the `WHERE` operands.
    fn new(
        pattern: &'a [CypherPattern],
        where_clause: Option<&'a CypherExpr>,
        params: &HashMap<String, CypherParameterValue>,
    ) -> Self {
        let mut values = Vec::new();
        if let Some(expr) = where_clause {
            collect_literals(expr, &mut values);
        }
        values.extend(pattern_properties(pattern).map(|(_, value)| value));
        Self(
            values
                .into_iter()
                .take(Self::MAX_LITERALS)
                .filter_map(|v| Some((v, cypher_value_to_property(v, params).ok()?)))
                .collect(),
        )
    }

    fn get(&self, value: &CypherValue) -> Option<&PropertyValue> {
        self.0
            .iter()
            .find(|(v, _)| std::ptr::eq(*v, value))
            .map(|(_, resolved)| resolved)
    }
}

/// Shared evaluation context: the database handle, bound parameters, the
/// `WHERE` plan, and the limits the matcher enforces as it goes.
struct MultiEval<'a> {
    db: &'a AletheiaDB,
    params: &'a HashMap<String, CypherParameterValue>,
    filter: WhereFilter<'a>,
    kind: MatchKind,
    /// The intermediate-binding cap (`max_schema_as_of_entities`).
    binding_cap: usize,
    /// When the match must stop. `None` = no wall-clock limit.
    deadline: Option<Instant>,
    started: Instant,
    /// Matcher steps taken, for the polling schedule.
    steps: Cell<usize>,
    /// The property keys the statement reads, resolved to interned ids once
    /// per statement so a property read skips the interner lookup.
    keys: ResolvedKeys,
    /// The literals the matcher tests against each candidate, converted once
    /// per statement.
    literals: ResolvedLiterals<'a>,
}

impl<'a> MultiEval<'a> {
    /// Check the parameters, then plan the `WHERE` clause.
    ///
    /// # Errors
    ///
    /// Returns [`CypherError::ParameterError`] if a pattern or the `WHERE`
    /// clause refers to an unbound `$param`. The check does not use the data,
    /// so the error does not depend on which branches the matcher prunes. The
    /// single-entity pipeline also resolves its parameters before it reads data.
    fn new(
        db: &'a AletheiaDB,
        params: &'a HashMap<String, CypherParameterValue>,
        pattern: &'a [CypherPattern],
        where_clause: Option<&'a CypherExpr>,
        kind: MatchKind,
        deadline: Option<Instant>,
    ) -> Result<Self, CypherError> {
        check_params(pattern, where_clause, params)?;
        let mut keys = ResolvedKeys::default();
        if let Some(predicate) = where_clause {
            collect_property_keys(predicate, &mut keys);
        }
        Ok(Self {
            db,
            params,
            filter: plan_where(where_clause, pattern, params),
            kind,
            binding_cap: db.historical.read().max_schema_as_of_entities(),
            deadline,
            started: Instant::now(),
            steps: Cell::new(0),
            keys,
            literals: ResolvedLiterals::new(pattern, where_clause, params),
        })
    }

    /// Also resolve the property keys that `RETURN` and `ORDER BY` read.
    fn resolve_return_keys(&mut self, ret: &CypherReturn) {
        for item in &ret.items {
            if let CypherReturnItem::Expression { expr, .. } = item {
                collect_property_keys(expr, &mut self.keys);
            }
        }
        for item in &ret.order_by {
            collect_property_keys(&item.expr, &mut self.keys);
        }
    }

    /// Count one matcher step and stop the match once the deadline has
    /// passed. Reads the clock on every step for the first
    /// [`PRECISE_DEADLINE_STEPS`], then every [`DEADLINE_POLL_STRIDE`].
    fn tick(&self) -> Result<(), CypherError> {
        let Some(deadline) = self.deadline else {
            return Ok(());
        };
        let step = self.steps.get();
        self.steps.set(step.wrapping_add(1));
        if (step < PRECISE_DEADLINE_STEPS || step.is_multiple_of(DEADLINE_POLL_STRIDE))
            && Instant::now() >= deadline
        {
            return Err(self.deadline_breach());
        }
        Ok(())
    }

    /// Record that the deadline stopped the match, and give the error for it.
    fn deadline_breach(&self) -> CypherError {
        self.db
            .limit_counters
            .record_termination(LimitDimension::WallClockTimeout);
        let limit = self.deadline.map_or(Duration::ZERO, |deadline| {
            deadline.saturating_duration_since(self.started)
        });
        CypherError::ResourceExhausted {
            dimension: LimitDimension::WallClockTimeout.as_str(),
            limit: limit.as_millis() as u64,
            consumed: self.started.elapsed().as_millis() as u64,
            retriable: true,
        }
    }

    /// Push a completed binding, refusing the match once the bindings
    /// collected so far pass the cap.
    fn push_binding(&self, out: &mut Matches, binding: PartialBinding) -> Result<(), CypherError> {
        if out.rows.len() >= self.binding_cap {
            return Err(CypherError::UnsupportedFeature(
                self.kind.cap_message(self.binding_cap),
            ));
        }
        out.rows.push(binding);
        Ok(())
    }
}

impl MultiEval<'_> {
    /// Match each pattern, apply the `WHERE` clause, and return the bindings.
    ///
    /// The match fails when it would hold more bindings than the
    /// `max_schema_as_of_entities` cap (FIX #6). The cap is checked as each
    /// binding is added, so a single pattern cannot grow past it. The matcher
    /// removes the branches that fail a pushed conjunct before they count.
    fn match_env(&self, pattern: &[CypherPattern]) -> Result<Vec<PartialBinding>, CypherError> {
        if !self.constant_conjuncts_hold()? {
            return Ok(Vec::new());
        }

        // First-node candidates (FIX #6). The scan does not use the base binding,
        // so do it one time for each pattern. Do not scan when an earlier
        // pattern binds the first variable: each base binding has it.
        let mut bound_vars: HashSet<&str> = HashSet::new();
        let mut first_memos: Vec<Vec<Node>> = Vec::with_capacity(pattern.len());
        for p in pattern {
            let memo = match p.elements.first() {
                Some(CypherPatternElement::Node(first))
                    if !first
                        .variable
                        .as_deref()
                        .is_some_and(|v| bound_vars.contains(v)) =>
                {
                    let mut memo = self.first_node_candidates(p, first)?;
                    // The pushed conjuncts already pruned the memo, so the
                    // sort moves only the kept nodes.
                    memo.sort_unstable_by_key(|n| n.id);
                    memo
                }
                _ => Vec::new(),
            };
            first_memos.push(memo);
            bound_vars.extend(declared_vars(std::slice::from_ref(p)));
        }

        // Nested-loop matcher. Each branch keeps its own `used_edges` set, so
        // each relationship occurs only one time in the clause (FIX #1).
        let mut env: Vec<PartialBinding> = vec![PartialBinding::default()];
        for (p, first_memo) in pattern.iter().zip(first_memos.iter()) {
            let mut next = Matches::all();
            for base in &env {
                self.match_pattern_extends(p, base, first_memo, &mut next)?;
            }
            env = next.rows;
        }

        // Post-filter (three-valued, FIX #2): keep a row only if it is `Tri::True`.
        if let WhereFilter::Post(predicate) = &self.filter {
            let mut filtered = Vec::with_capacity(env.len());
            for binding in env {
                self.tick()?;
                if self.eval_predicate(predicate, &binding.vars)? == Tri::True {
                    filtered.push(binding);
                }
            }
            env = filtered;
        }
        Ok(env)
    }

    /// Whether the pushed conjuncts that read no variable are all true. If one
    /// is not, no row can match.
    fn constant_conjuncts_hold(&self) -> Result<bool, CypherError> {
        if let WhereFilter::Push(push) = &self.filter {
            for conjunct in &push.constant {
                if self.eval_predicate(conjunct, &Binding::new())? != Tri::True {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Whether `vars` passes each pushed conjunct that `new_vars` completes.
    ///
    /// A conjunct is complete when all its variables have a binding. Call this
    /// one time for each step, with the variables that the step binds. Then the
    /// matcher checks each conjunct one time on each branch.
    ///
    /// `memo_var` is the first variable of a pattern when the node comes from
    /// its pre-filtered memo. The check then skips the conjuncts that read only
    /// that variable, because [`Self::first_node_matches`] checked them.
    fn passes(
        &self,
        vars: &Binding,
        new_vars: &[&str],
        memo_var: Option<&str>,
    ) -> Result<bool, CypherError> {
        let WhereFilter::Push(push) = &self.filter else {
            return Ok(true);
        };
        for (conjunct, reads) in &push.bound {
            if memo_var.is_some_and(|m| reads.as_slice() == [m]) {
                continue;
            }
            if reads.iter().any(|r| new_vars.contains(r))
                && reads.iter().all(|r| lookup(vars, r).is_some())
                && self.eval_predicate(conjunct, vars)? != Tri::True
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The pushed conjuncts that read only `patt`'s variable.
    ///
    /// These conjuncts do not use the base binding, so the matcher checks them
    /// one time for each pattern, not one time for each base binding.
    fn own_conjuncts(&self, patt: &CypherNodePattern) -> Vec<&CypherExpr> {
        let (WhereFilter::Push(push), Some(var)) = (&self.filter, patt.variable.as_deref()) else {
            return Vec::new();
        };
        push.bound
            .iter()
            .filter(|(_, reads)| reads.as_slice() == [var])
            .map(|(conjunct, _)| *conjunct)
            .collect()
    }

    /// Whether `node` satisfies the first node element `patt` and each
    /// conjunct of `own` ([`Self::own_conjuncts`]).
    fn first_node_matches(
        &self,
        node: &Node,
        patt: &CypherNodePattern,
        own: &[&CypherExpr],
    ) -> Result<bool, CypherError> {
        if !self.node_element_matches(node, patt)? {
            return Ok(false);
        }
        let Some(var) = patt.variable.as_deref() else {
            return Ok(true);
        };
        let scope = NodeScope { var, node };
        for conjunct in own {
            if self.eval_predicate(conjunct, &scope)? != Tri::True {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Extend `base` by every assignment that satisfies `pattern`, appending
    /// each resulting [`PartialBinding`] to `out`.
    ///
    /// `first_memo` is the pattern's first-node candidate list precomputed by an
    /// unbound scan (base-independent, so computed once per pattern and reused
    /// across every outer binding -- FIX #6). It is used only when the first
    /// node's variable is not already bound by `base`; a bound first-node
    /// variable resolves to its single existing node instead.
    fn match_pattern_extends(
        &self,
        pattern: &CypherPattern,
        base: &PartialBinding,
        first_memo: &[Node],
        out: &mut Matches,
    ) -> Result<(), CypherError> {
        let Some(CypherPatternElement::Node(first)) = pattern.elements.first() else {
            return Err(CypherError::SemanticError(
                "a graph pattern must start with a node".to_string(),
            ));
        };

        // Candidate first nodes: the single already-bound node (if the first
        // variable is bound in `base`), otherwise the memoized unbound scan.
        let bound_single: Vec<Node>;
        let candidates: &[Node] = match &first.variable {
            Some(var) => match lookup(&base.vars, var) {
                Some(EntityResult::Node(n)) => {
                    if self.node_element_matches(n, first)? {
                        bound_single = vec![n.clone()];
                        &bound_single
                    } else {
                        return Ok(());
                    }
                }
                // A variable already bound to an edge cannot also be a node.
                Some(_) => return Ok(()),
                None => first_memo,
            },
            None => first_memo,
        };

        for node in candidates {
            if out.is_full() {
                break;
            }
            let mut vars = base.vars.clone();
            if let Some(var) = &first.variable
                && lookup(&vars, var).is_none()
            {
                vars.push((var.clone(), EntityResult::Node(node.clone())));
                if !self.passes(&vars, &[var.as_str()], Some(var.as_str()))? {
                    continue;
                }
            }
            let binding = PartialBinding {
                vars,
                used_edges: base.used_edges.clone(),
            };
            self.extend_from(&pattern.elements, 1, binding, node.id, out)?;
        }
        Ok(())
    }

    /// Walk the `(relationship, node)` pairs of a pattern from element `idx`,
    /// starting at `current` node, emitting a completed binding per full
    /// consistent traversal.
    fn extend_from(
        &self,
        elements: &[CypherPatternElement],
        idx: usize,
        mut binding: PartialBinding,
        current: NodeId,
        out: &mut Matches,
    ) -> Result<(), CypherError> {
        self.tick()?;
        if idx >= elements.len() {
            return self.push_binding(out, binding);
        }
        self.extend_edges(elements, idx, &mut binding, current, out)
    }

    /// [`Self::extend_from`] on a borrowed binding: the recursive step.
    ///
    /// A completed binding is cloned into `out`. Every branch that does not
    /// complete (an edge whose far node or pushed conjunct fails) costs no
    /// clone of the binding.
    fn extend_into(
        &self,
        elements: &[CypherPatternElement],
        idx: usize,
        binding: &mut PartialBinding,
        current: NodeId,
        out: &mut Matches,
    ) -> Result<(), CypherError> {
        self.tick()?;
        if idx >= elements.len() {
            return self.push_binding(out, binding.clone());
        }
        self.extend_edges(elements, idx, binding, current, out)
    }

    /// Try each edge of the relationship at `elements[idx]` from `current`.
    ///
    /// The branches share `binding`: each edge pushes the variables it binds
    /// and its edge id, recurses, then takes them off again, so `binding` is
    /// unchanged when this returns `Ok`. Before this, each edge cloned the
    /// whole binding (every bound node with its properties) and its
    /// `used_edges` set, also the edges that the pushed `WHERE` then dropped.
    /// The branches and their order are the same, so the rows are the same.
    fn extend_edges(
        &self,
        elements: &[CypherPatternElement],
        idx: usize,
        binding: &mut PartialBinding,
        current: NodeId,
        out: &mut Matches,
    ) -> Result<(), CypherError> {
        let CypherPatternElement::Relationship(rel) = &elements[idx] else {
            return Err(CypherError::SemanticError(
                "expected a relationship element in the pattern".to_string(),
            ));
        };
        let Some(CypherPatternElement::Node(next_patt)) = elements.get(idx + 1) else {
            return Err(CypherError::SemanticError(
                "a relationship must be followed by a node in the pattern".to_string(),
            ));
        };

        for (edge, far_id) in self.adjacent(current, rel)? {
            if out.is_full() {
                break;
            }
            // Relationship-uniqueness (FIX #1): an edge may be traversed at most
            // once per MATCH clause. Skip an edge this branch has already used
            // (named or anonymous relationship element alike).
            if binding.used_edges.contains(&edge.id) {
                continue;
            }
            // The variables this step binds, for the pushed WHERE check.
            let mut new_vars: [&str; 2] = [""; 2];
            let mut new_count = 0;
            let edge_id = edge.id;
            // Where this step's variables start: truncating to it undoes them.
            let mark = binding.vars.len();
            // A repeated far-node variable must resolve to the same node id.
            // Check the pattern on the bound copy, so that both checks see the
            // same node version.
            let bound_far = next_patt
                .variable
                .as_deref()
                .and_then(|nv| lookup(&binding.vars, nv));
            match bound_far {
                Some(existing) => {
                    let EntityResult::Node(bound) = existing else {
                        continue;
                    };
                    if bound.id != far_id || !self.node_element_matches(bound, next_patt)? {
                        continue;
                    }
                }
                None => {
                    let Ok(far_node) = self.db.current.get_node(far_id) else {
                        // Orphaned edge whose endpoint is missing from current state.
                        continue;
                    };
                    if !self.node_element_matches(&far_node, next_patt)? {
                        continue;
                    }
                    if let Some(nv) = &next_patt.variable {
                        binding
                            .vars
                            .push((nv.clone(), EntityResult::Node(far_node)));
                        new_vars[new_count] = nv;
                        new_count += 1;
                    }
                }
            }
            // Bind (and unify) the relationship variable.
            if let Some(rv) = &rel.variable {
                match lookup(&binding.vars, rv) {
                    Some(existing) => {
                        if entity_edge_id(existing) != Some(edge_id) {
                            binding.vars.truncate(mark);
                            continue;
                        }
                    }
                    None => {
                        binding.vars.push((rv.clone(), EntityResult::Edge(edge)));
                        new_vars[new_count] = rv;
                        new_count += 1;
                    }
                }
            }
            let step = match self.passes(&binding.vars, &new_vars[..new_count], None) {
                Ok(false) => Ok(()),
                Ok(true) if idx + 2 >= elements.len() => {
                    // The last step: the row is complete. Move this step's
                    // own variables into it and clone only the prefix that
                    // the other branches still share.
                    self.tick().and_then(|()| {
                        let mut vars = Vec::with_capacity(binding.vars.len());
                        vars.extend_from_slice(&binding.vars[..mark]);
                        vars.extend(binding.vars.drain(mark..));
                        let mut used_edges = binding.used_edges.clone();
                        used_edges.insert(edge_id);
                        self.push_binding(out, PartialBinding { vars, used_edges })
                    })
                }
                Ok(true) => {
                    // The edge is new on this branch (checked above), so
                    // removing it afterwards restores the set exactly.
                    binding.used_edges.insert(edge_id);
                    let step = self.extend_into(elements, idx + 2, binding, far_id, out);
                    binding.used_edges.remove(&edge_id);
                    step
                }
                Err(e) => Err(e),
            };
            binding.vars.truncate(mark);
            step?;
        }
        Ok(())
    }

    /// The candidates for `patt`, the first node of `pattern`: every node that
    /// can start a match and satisfies the node element's labels and inline
    /// properties and each pushed conjunct that reads only the node.
    ///
    /// When an equality or a list of values on the node has an index (see
    /// [`Self::index_anchors`] and [`Self::value_list_candidates`]), the
    /// candidates come from the index buckets of the smallest anchor, then the
    /// same checks as the scan. Every
    /// node the scan keeps has the anchor's label and value, so it is in the
    /// bucket: the result holds the same nodes. Its order differs; the caller
    /// sorts by id. Without an anchor, this is [`Self::scan_node_candidates`].
    ///
    /// When the index of a later node leads to far fewer nodes, the candidates
    /// come from there ([`Self::start_from_a_later_node`]). The nodes that this
    /// leaves out start no match.
    fn first_node_candidates(
        &self,
        pattern: &CypherPattern,
        patt: &CypherNodePattern,
    ) -> Result<Vec<Node>, CypherError> {
        let anchored = self.indexed_first_nodes(patt);
        let first_rows = anchored
            .as_ref()
            .map_or_else(|| self.scanned_rows(patt), Vec::len);
        let from_later = self.start_from_a_later_node(pattern, first_rows)?;
        let Some(ids) = from_later.or(anchored) else {
            return self.scan_node_candidates(patt);
        };
        let own = self.own_conjuncts(patt);
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            // A node deleted since the probe is gone from the scan too.
            let Ok(node) = self.db.current.get_node(id) else {
                continue;
            };
            if self.first_node_matches(&node, patt, &own)? {
                out.push(node);
            }
        }
        Ok(out)
    }

    /// The ids in the smallest index anchor of a pattern's first node, in no
    /// order, or `None` if no index answers a condition on the node.
    fn indexed_first_nodes(&self, patt: &CypherNodePattern) -> Option<Vec<NodeId>> {
        let bucket = self
            .index_anchors(patt)
            .iter()
            .map(|a| {
                self.db
                    .current
                    .find_nodes_by_property(a.label, a.key, &a.value)
            })
            .chain(self.value_list_candidates(patt))
            .min_by_key(Vec::len);
        match self.range_anchor(patt, bucket.as_ref().map(Vec::len)) {
            Some((index, range)) => Some(index.ids_in(&range)),
            None => bucket,
        }
    }

    /// The ordered index and value range that give the fewest candidates for a
    /// pattern's first node, if they give fewer than `below`.
    ///
    /// The range comes from the pushed `WHERE` conjuncts on the node alone
    /// (`<`, `<=`, `>`, `>=`, `STARTS WITH`), and from equality with a number,
    /// which [`Self::index_anchors`] does not answer: the ordered index
    /// compares numbers by value, as `=` does.
    fn range_anchor(
        &self,
        patt: &CypherNodePattern,
        below: Option<usize>,
    ) -> Option<(Arc<OrderedPropertyIndex>, ValueRange)> {
        let current = &self.db.current;
        if !current.has_ordered_property_indexes() {
            return None;
        }
        let mut ranges: Vec<(&str, ValueRange)> = Vec::new();
        let mut add = |key, range: Option<ValueRange>| {
            let Some(range) = range else { return };
            match ranges.iter_mut().find(|(k, _)| *k == key) {
                Some((_, merged)) => *merged = merged.clone().intersect(range),
                None => ranges.push((key, range)),
            }
        };
        for (key, value) in &patt.properties {
            if let Ok(value) = self.cypher_value_to_property(value) {
                add(key.as_str(), comparison_range(CypherCompOp::Eq, value));
            }
        }
        if let (WhereFilter::Push(push), Some(var)) = (&self.filter, patt.variable.as_deref()) {
            for (conjunct, reads) in &push.bound {
                if reads.as_slice() != [var] {
                    continue;
                }
                if let Some((key, op, value)) = self.comparison_on(conjunct, var) {
                    add(key, comparison_range(op, value));
                } else if let CypherExpr::StartsWith { expr, prefix } = ungroup(conjunct)
                    && let CypherExpr::Property { variable, property } = ungroup(expr)
                    && variable == var
                {
                    add(property.as_str(), Some(ValueRange::prefix(prefix)));
                }
            }
        }

        let mut best: Option<(usize, Arc<OrderedPropertyIndex>, ValueRange)> = None;
        for (key, range) in ranges {
            for label in &patt.labels {
                let Some(index) = current.ordered_property_index(label, key) else {
                    continue;
                };
                let limit = best.as_ref().map(|(rows, ..)| *rows).or(below);
                let rows = index.count_in(&range, limit.unwrap_or(usize::MAX));
                if limit.is_none_or(|limit| rows < limit) {
                    best = Some((rows, index, range.clone()));
                }
            }
        }
        best.map(|(_, index, range)| (index, range))
    }

    /// The equalities on a pattern's first node that an equality index can
    /// answer exactly: `(label, key) = value` where the node element has
    /// `label`, `(label, key)` has an index, and `value` is a string or a
    /// bool. The equality comes from an inline property (`{key: value}`) or
    /// from a pushed `WHERE` conjunct `var.key = value` (either side) that
    /// reads only the node's variable.
    ///
    /// Not an anchor:
    ///
    /// - a number: `=` coerces `Int` and `Float`, but
    ///   `find_nodes_by_property` is type-strict, so it can miss a node the
    ///   scan keeps;
    /// - `null` and other types, which the index does not hold;
    /// - a conjunct when pushdown is off ([`WhereFilter::Post`]): the full
    ///   predicate then runs after the match on every candidate, and a
    ///   smaller candidate set could hide its error.
    fn index_anchors<'s>(&'s self, patt: &'s CypherNodePattern) -> Vec<IndexAnchor<'s>> {
        let mut equalities: Vec<(&str, PropertyValue)> = Vec::new();
        for (key, value) in &patt.properties {
            if let Ok(value) = self.cypher_value_to_property(value) {
                equalities.push((key.as_str(), value));
            }
        }
        if let (WhereFilter::Push(push), Some(var)) = (&self.filter, patt.variable.as_deref()) {
            for (conjunct, reads) in &push.bound {
                if reads.as_slice() != [var] {
                    continue;
                }
                if let Some((key, value)) = self.equality_on(conjunct, var) {
                    equalities.push((key, value));
                }
            }
        }
        let mut anchors = Vec::new();
        for (key, value) in equalities {
            if !matches!(value, PropertyValue::String(_) | PropertyValue::Bool(_)) {
                continue;
            }
            for label in &patt.labels {
                if self.db.current.has_property_index(label, key) {
                    anchors.push(IndexAnchor {
                        label: label.as_str(),
                        key,
                        value: value.clone(),
                    });
                }
            }
        }
        anchors
    }

    /// The nodes that each pushed `WHERE` conjunct with a list of values
    /// (`var.key IN [..]`, or an `OR` of equalities on one property) can keep,
    /// for the conjuncts that read only the pattern's first node and that a
    /// property index answers.
    fn value_list_candidates(&self, patt: &CypherNodePattern) -> Vec<Vec<NodeId>> {
        let current = &self.db.current;
        self.indexed_value_lists(patt)
            .into_iter()
            .filter_map(|(label, key, values)| current.find_nodes_by_query_in(label, key, &values))
            .collect()
    }

    /// The `(label, key, values)` reads behind [`Self::value_list_candidates`].
    fn indexed_value_lists<'s>(
        &'s self,
        patt: &'s CypherNodePattern,
    ) -> Vec<(&'s str, &'s str, Vec<PropertyValue>)> {
        let (WhereFilter::Push(push), Some(var)) = (&self.filter, patt.variable.as_deref()) else {
            return Vec::new();
        };
        let mut lists = Vec::new();
        for (conjunct, reads) in &push.bound {
            if reads.as_slice() != [var] {
                continue;
            }
            let (mut key, mut values) = (None, Vec::new());
            if !matches!(
                ungroup(conjunct),
                CypherExpr::In { .. } | CypherExpr::Or(..)
            ) || self
                .collect_value_list(conjunct, var, &mut key, &mut values)
                .is_none()
            {
                continue;
            }
            let Some(key) = key else { continue };
            for label in &patt.labels {
                if self.db.current.has_property_index(label, key) {
                    lists.push((label.as_str(), key, values.clone()));
                }
            }
        }
        lists
    }

    /// Add the values for which `expr` can be true to `values`, if `expr` is an
    /// `IN`, an equality, or an `OR` of these, all on the property `key` of
    /// `var`. `None` for any other expression.
    fn collect_value_list<'q>(
        &self,
        expr: &'q CypherExpr,
        var: &str,
        key: &mut Option<&'q str>,
        values: &mut Vec<PropertyValue>,
    ) -> Option<()> {
        let this = match ungroup(expr) {
            CypherExpr::Or(left, right) => {
                self.collect_value_list(left, var, key, values)?;
                return self.collect_value_list(right, var, key, values);
            }
            CypherExpr::In { expr, values: list } => {
                let CypherExpr::Property { variable, property } = ungroup(expr) else {
                    return None;
                };
                if variable != var {
                    return None;
                }
                for item in list {
                    let CypherExpr::Value(value) = ungroup(item) else {
                        return None;
                    };
                    match self.cypher_value_to_property(value).ok()? {
                        // A null makes the row null at most, never true.
                        PropertyValue::Null => {}
                        value => values.push(value),
                    }
                }
                property.as_str()
            }
            other => {
                let (property, value) = self.equality_on(other, var)?;
                values.push(value);
                property
            }
        };
        (*key.get_or_insert(this) == this).then_some(())
    }

    /// `(key, value)` if `conjunct` is `var.key = value` or `value = var.key`
    /// with a literal or bound-parameter `value`.
    fn equality_on<'q>(
        &self,
        conjunct: &'q CypherExpr,
        var: &str,
    ) -> Option<(&'q str, PropertyValue)> {
        match self.comparison_on(conjunct, var)? {
            (key, CypherCompOp::Eq, value) => Some((key, value)),
            _ => None,
        }
    }

    /// `(key, op, value)` if `conjunct` is `var.key op value`, with a literal
    /// or bound-parameter `value`. `value op var.key` is turned around.
    fn comparison_on<'q>(
        &self,
        conjunct: &'q CypherExpr,
        var: &str,
    ) -> Option<(&'q str, CypherCompOp, PropertyValue)> {
        let CypherExpr::Comparison { left, op, right } = ungroup(conjunct) else {
            return None;
        };
        let (variable, key, op, value) = match (ungroup(left), ungroup(right)) {
            (CypherExpr::Property { variable, property }, CypherExpr::Value(v)) => {
                (variable, property, *op, v)
            }
            (CypherExpr::Value(v), CypherExpr::Property { variable, property }) => {
                let op = match op {
                    CypherCompOp::Lt => CypherCompOp::Gt,
                    CypherCompOp::Le => CypherCompOp::Ge,
                    CypherCompOp::Gt => CypherCompOp::Lt,
                    CypherCompOp::Ge => CypherCompOp::Le,
                    CypherCompOp::Eq | CypherCompOp::Ne => *op,
                };
                (variable, property, op, v)
            }
            _ => return None,
        };
        if variable != var {
            return None;
        }
        let value = self.cypher_value_to_property(value).ok()?;
        Some((key.as_str(), op, value))
    }

    /// Every node satisfying a node element's labels and inline properties and
    /// the pushed conjuncts that read only that node.
    ///
    /// Base-independent (it does not consult any binding), so a pattern's first
    /// node scan is computed once and reused across all outer bindings (FIX #6).
    ///
    /// Reads current state by reference and clones only the matches (Issue
    /// #3831). The result is in storage order, not id order: the caller sorts
    /// it by id. Ids are unique, so an unstable sort gives the same order as a
    /// stable sort. Pushed conjuncts are infallible (`plan_where`), so the scan
    /// order cannot change which error is returned.
    /// Do not call into the database in this loop: the loop holds shard locks.
    fn scan_node_candidates(&self, patt: &CypherNodePattern) -> Result<Vec<Node>, CypherError> {
        let own = self.own_conjuncts(patt);
        let mut out = Vec::new();
        for node in self.db.current.iter_nodes() {
            if self.first_node_matches(&node, patt, &own)? {
                out.push(Node::clone(&node));
            }
        }
        Ok(out)
    }

    /// Whether a node satisfies a node element's labels and inline properties.
    fn node_element_matches(
        &self,
        node: &Node,
        patt: &CypherNodePattern,
    ) -> Result<bool, CypherError> {
        for label in &patt.labels {
            if !node.has_label_str(label) {
                return Ok(false);
            }
        }
        self.props_match(&patt.properties, |k| node.get_property(k))
    }

    /// Enumerate edges incident to `node_id` honoring the relationship's
    /// direction, types, and inline properties, paired with the far endpoint.
    /// For `Both`, a self-loop is emitted once (deduped by edge id).
    fn adjacent(
        &self,
        node_id: NodeId,
        rel: &CypherRelPattern,
    ) -> Result<Vec<(Edge, NodeId)>, CypherError> {
        let want_out = matches!(
            rel.direction,
            CypherDirection::Outgoing | CypherDirection::Both
        );
        let want_in = matches!(
            rel.direction,
            CypherDirection::Incoming | CypherDirection::Both
        );
        let mut result = Vec::new();
        // Only `Both` can see an edge two times (a self-loop).
        let dedup = want_out && want_in;
        let mut seen: HashSet<u64, IdHashBuilder> = HashSet::default();

        if want_out {
            for edge_id in self.db.get_outgoing_edges(node_id) {
                let Ok(edge) = self.db.get_edge(edge_id) else {
                    continue;
                };
                if !self.edge_matches(&edge, rel)? || (dedup && !seen.insert(edge.id.as_u64())) {
                    continue;
                }
                let far = edge.target;
                result.push((edge, far));
            }
        }
        if want_in {
            for edge_id in self.db.get_incoming_edges(node_id) {
                let Ok(edge) = self.db.get_edge(edge_id) else {
                    continue;
                };
                if !self.edge_matches(&edge, rel)? || (dedup && !seen.insert(edge.id.as_u64())) {
                    continue;
                }
                let far = edge.source;
                result.push((edge, far));
            }
        }
        Ok(result)
    }

    /// Whether an edge satisfies a relationship element's types and properties.
    fn edge_matches(&self, edge: &Edge, rel: &CypherRelPattern) -> Result<bool, CypherError> {
        if !rel.rel_types.is_empty() && !rel.rel_types.iter().any(|t| edge.has_label_str(t)) {
            return Ok(false);
        }
        self.props_match(&rel.properties, |k| edge.get_property(k))
    }

    /// Whether every inline `(key, value)` constraint holds against `get`.
    fn props_match<'p>(
        &self,
        props: &[(String, CypherValue)],
        get: impl Fn(&str) -> Option<&'p PropertyValue>,
    ) -> Result<bool, CypherError> {
        for (key, want) in props {
            match get(key) {
                Some(actual) if self.value_equals(actual, want)? => {}
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Compare a stored [`PropertyValue`] against a pattern [`CypherValue`]
    /// (resolving parameters), with numeric int/float coercion.
    fn value_equals(
        &self,
        actual: &PropertyValue,
        want: &CypherValue,
    ) -> Result<bool, CypherError> {
        Ok(loosely_equal(actual, &*self.literal(want)?))
    }

    /// `value` as a [`PropertyValue`]: borrowed from the statement's resolved
    /// literals, or converted now if it is not one of them.
    fn literal(&self, value: &CypherValue) -> Result<Cow<'_, PropertyValue>, CypherError> {
        match self.literals.get(value) {
            Some(resolved) => Ok(Cow::Borrowed(resolved)),
            None => self.cypher_value_to_property(value).map(Cow::Owned),
        }
    }

    /// Convert a Cypher literal (resolving a `$param`) into a [`PropertyValue`].
    fn cypher_value_to_property(&self, value: &CypherValue) -> Result<PropertyValue, CypherError> {
        cypher_value_to_property(value, self.params)
    }

    // -- Predicate / scalar evaluation ------------------------------------

    /// Evaluate a `WHERE` predicate against a binding using Kleene three-valued
    /// logic (FIX #2): a comparison with a null/absent operand yields
    /// [`Tri::Null`], `NOT Null` is `Null`, and the caller keeps a row only when
    /// the result is [`Tri::True`].
    fn eval_predicate<S: Scope>(&self, expr: &CypherExpr, binding: &S) -> Result<Tri, CypherError> {
        match expr {
            CypherExpr::Comparison { left, op, right } => {
                // An edge-property operand (Issue #3622) resolves reserved
                // structural fields against the edge struct first. Edge and
                // node leaves share the three-valued rules below.
                let l = self.eval_operand(left, binding)?;
                let r = self.eval_operand(right, binding)?;
                match (l, r) {
                    (Some(a), Some(b)) => Ok(compare(&a, &b, *op)),
                    // A comparison with a null/absent operand is Null, not False.
                    _ => Ok(Tri::Null),
                }
            }
            // Both sides are evaluated (no short-circuit) so Kleene logic is
            // exact: `False AND Null = False`, `True OR Null = True`.
            CypherExpr::And(a, b) => Ok(self
                .eval_predicate(a, binding)?
                .and(self.eval_predicate(b, binding)?)),
            CypherExpr::Or(a, b) => Ok(self
                .eval_predicate(a, binding)?
                .or(self.eval_predicate(b, binding)?)),
            CypherExpr::Not(inner) => Ok(self.eval_predicate(inner, binding)?.not()),
            // IS NULL / IS NOT NULL are always definite (never Null).
            CypherExpr::IsNull(inner) => {
                Ok(Tri::from_bool(self.eval_operand(inner, binding)?.is_none()))
            }
            CypherExpr::IsNotNull(inner) => {
                Ok(Tri::from_bool(self.eval_operand(inner, binding)?.is_some()))
            }
            CypherExpr::In { expr, values } => {
                // A null subject makes IN Null.
                let Some(needle) = self.eval_operand(expr, binding)? else {
                    return Ok(Tri::Null);
                };
                // Three-valued IN (openCypher): a match short-circuits to True;
                // otherwise a null list element makes the result Null (not
                // False), so `5 IN [1, null]` is Null and drops under NOT.
                let mut saw_null = false;
                for candidate in values {
                    match self.eval_operand(candidate, binding)? {
                        Some(v) if loosely_equal(&needle, &v) => return Ok(Tri::True),
                        Some(_) => {}
                        None => saw_null = true,
                    }
                }
                Ok(if saw_null { Tri::Null } else { Tri::False })
            }
            // String predicates with a null/non-string subject are Null, for
            // node and edge (Issue #3622) properties alike.
            CypherExpr::Contains { expr, substring } => {
                if let Some((edge, prop)) = edge_property_operand(expr, binding) {
                    return Ok(edge_leaf_string_op(edge, prop, |s| {
                        s.contains(substring.as_str())
                    }));
                }
                Ok(match self.eval_string(expr, binding)? {
                    Some(s) => Tri::from_bool(s.contains(substring)),
                    None => Tri::Null,
                })
            }
            CypherExpr::StartsWith { expr, prefix } => {
                if let Some((edge, prop)) = edge_property_operand(expr, binding) {
                    return Ok(edge_leaf_string_op(edge, prop, |s| {
                        s.starts_with(prefix.as_str())
                    }));
                }
                Ok(match self.eval_string(expr, binding)? {
                    Some(s) => Tri::from_bool(s.starts_with(prefix)),
                    None => Tri::Null,
                })
            }
            CypherExpr::EndsWith { expr, suffix } => {
                if let Some((edge, prop)) = edge_property_operand(expr, binding) {
                    return Ok(edge_leaf_string_op(edge, prop, |s| {
                        s.ends_with(suffix.as_str())
                    }));
                }
                Ok(match self.eval_string(expr, binding)? {
                    Some(s) => Tri::from_bool(s.ends_with(suffix)),
                    None => Tri::Null,
                })
            }
            CypherExpr::Grouped(inner) => self.eval_predicate(inner, binding),
            CypherExpr::Value(CypherValue::Bool(b)) => Ok(Tri::from_bool(*b)),
            other => match self.eval_operand(other, binding)?.as_deref() {
                Some(PropertyValue::Bool(b)) => Ok(Tri::from_bool(*b)),
                None => Ok(Tri::Null),
                Some(_) => Err(CypherError::UnsupportedFeature(format!(
                    "WHERE expression is not a boolean predicate: {other:?}"
                ))),
            },
        }
    }

    /// Evaluate an expression to an optional scalar value (`None` == null),
    /// borrowing a stored property from the binding instead of cloning it.
    ///
    /// The predicate path runs this once per operand per candidate binding,
    /// so a borrowed operand saves a `PropertyValue` clone and drop on every
    /// comparison. The statement's literals are borrowed too (see
    /// [`ResolvedLiterals`]). Only a synthesized edge field (`type`,
    /// `source`, ... -- Issue #3622, resolved by [`entity_property_ref`]) or a
    /// literal past that table's bound is owned. A stored null is `None`.
    fn eval_operand<'b, S: Scope>(
        &'b self,
        expr: &CypherExpr,
        binding: &'b S,
    ) -> Result<Option<Cow<'b, PropertyValue>>, CypherError> {
        match expr {
            CypherExpr::Value(value) => {
                let pv = self.literal(value)?;
                Ok((!matches!(*pv, PropertyValue::Null)).then_some(pv))
            }
            CypherExpr::Property { variable, property } => {
                let entity = binding.entity(variable).ok_or_else(|| {
                    CypherError::SemanticError(format!(
                        "property access references unbound variable '{variable}'"
                    ))
                })?;
                // A stored null is null, like an absent property.
                Ok(entity_property_ref(entity, property, &self.keys)
                    .filter(|v| !matches!(**v, PropertyValue::Null)))
            }
            CypherExpr::Grouped(inner) => self.eval_operand(inner, binding),
            CypherExpr::Variable(name) if binding.entity(name).is_none() => {
                Err(order_by::undefined_name(name))
            }
            CypherExpr::Variable(name) => Err(CypherError::UnsupportedFeature(format!(
                "a bare entity variable ('{name}') cannot be used as a scalar \
                 value; use a property access like {name}.<key>"
            ))),
            other => Err(CypherError::UnsupportedFeature(format!(
                "expression not supported in a scalar position by the \
                 multi-variable evaluator: {other:?}"
            ))),
        }
    }

    /// [`eval_operand`](Self::eval_operand), owned: for projection and sort
    /// keys, which outlive the binding.
    fn eval_value(
        &self,
        expr: &CypherExpr,
        binding: &Binding,
    ) -> Result<Option<PropertyValue>, CypherError> {
        Ok(self.eval_operand(expr, binding)?.map(Cow::into_owned))
    }

    /// Evaluate an expression expecting a string value (else `None`).
    fn eval_string<S: Scope>(
        &self,
        expr: &CypherExpr,
        binding: &S,
    ) -> Result<Option<String>, CypherError> {
        // `PropertyValue` implements `Drop`, so its `String` payload cannot be
        // moved out of the owned value by pattern; borrow and clone instead.
        Ok(match self.eval_operand(expr, binding)?.as_deref() {
            Some(PropertyValue::String(s)) => Some(s.to_string()),
            _ => None,
        })
    }

    // -- Projection --------------------------------------------------------

    /// Project one binding into a [`QueryRow`] according to `RETURN`.
    fn project(
        &self,
        binding: &Binding,
        ret: &CypherReturn,
        entity_order: &[String],
    ) -> Result<QueryRow, CypherError> {
        let mut bindings_out: Binding = Vec::new();
        let mut columns_out: Vec<(String, PropertyValue)> = Vec::new();

        for item in &ret.items {
            match item {
                CypherReturnItem::Star => {
                    for var in entity_order {
                        if let Some(entity) = lookup(binding, var) {
                            bindings_out.push((var.clone(), entity.clone()));
                        }
                    }
                }
                CypherReturnItem::Variable(v) => {
                    self.project_variable(binding, v, None, &mut bindings_out)?;
                }
                CypherReturnItem::Expression { expr, alias } => match expr {
                    CypherExpr::Variable(v) => {
                        self.project_variable(binding, v, alias.clone(), &mut bindings_out)?;
                    }
                    _ => {
                        let value = self
                            .eval_value(expr, binding)?
                            .unwrap_or(PropertyValue::Null);
                        let name = alias.clone().unwrap_or_else(|| default_column_name(expr));
                        columns_out.push((name, value));
                    }
                },
            }
        }

        let columns = if columns_out.is_empty() {
            None
        } else {
            Some(columns_out)
        };
        if bindings_out.is_empty() {
            // Pure scalar projection row (no entity variables returned).
            Ok(QueryRow::from_columns(columns.unwrap_or_default()))
        } else {
            Ok(QueryRow::from_bindings(bindings_out, columns))
        }
    }

    /// Project a returned variable: an entity variable becomes a binding entry
    /// (renamed by `alias` when present); anything else is a scope error.
    fn project_variable(
        &self,
        binding: &Binding,
        var: &str,
        alias: Option<String>,
        bindings_out: &mut Binding,
    ) -> Result<(), CypherError> {
        match lookup(binding, var) {
            Some(entity) => {
                let name = alias.unwrap_or_else(|| var.to_string());
                bindings_out.push((name, entity.clone()));
                Ok(())
            }
            None => Err(CypherError::SemanticError(format!(
                "RETURN references variable '{var}', which is not bound by the \
                 pattern"
            ))),
        }
    }

    // -- ORDER BY ----------------------------------------------------------

    /// Sort rows by the `ORDER BY` keys (openCypher null placement: nulls
    /// last for ascending, first for descending) and keep the first `keep`.
    /// `binding_of` gives the binding that the keys are evaluated against.
    ///
    /// The kept rows are the first `keep` rows of a stable sort: rows that tie
    /// on every key stay in input order. Pass `usize::MAX` to keep every row.
    /// When `keep` is smaller than `rows`, only `keep` rows are held at once
    /// (see [`TopRows`]), so `ORDER BY ... LIMIT k` costs about one
    /// comparison per row instead of a full sort.
    fn order_rows<T>(
        &self,
        rows: &mut Vec<T>,
        binding_of: impl Fn(&T) -> &Binding,
        ret: &CypherReturn,
        keep: usize,
    ) -> Result<(), CypherError> {
        // Compute every row's keys before comparing any. This keeps the
        // comparator infallible (evaluation errors surface here, in input
        // order, before any row is dropped) and avoids any panicking in-place
        // permutation (FIX #9).
        let mut top = TopRows::new(keep, rows.len(), |a: &SortKey, b: &SortKey| {
            compare_order_keys(a, b, ret)
        });
        for row in rows.drain(..) {
            let binding = binding_of(&row);
            let mut key = Vec::with_capacity(ret.order_by.len());
            for item in &ret.order_by {
                key.push(self.eval_value(&item.expr, binding)?);
            }
            top.offer(key, row);
        }
        rows.extend(top.into_sorted());
        Ok(())
    }
}

/// The first `keep` rows of a stable sort by `cmp`, collected one row at a
/// time (the `ORDER BY ... LIMIT` of the multi-variable evaluator).
///
/// Until more than `keep` rows arrive, `TopRows` only collects them, and
/// [`into_sorted`](Self::into_sorted) runs the same stable sort that a plain
/// `ORDER BY` runs. When one more row arrives, the held rows become a
/// max-heap ordered by `(key, input position)`: its root is the row that a
/// stable sort puts last among the held rows. A new row replaces the root
/// only if it sorts before it. A row that ties with the root on the keys
/// never does, because its input position is larger, so tied rows keep
/// input order as a stable sort keeps them.
struct TopRows<K, T, C> {
    keep: usize,
    cmp: C,
    /// Held rows with their input positions. A max-heap once `heap` is set.
    held: Vec<(K, usize, T)>,
    heap: bool,
    /// The input position of the next offered row.
    seq: usize,
}

impl<K, T, C: Fn(&K, &K) -> Ordering> TopRows<K, T, C> {
    /// Keep the first `keep` rows; `expected` is how many rows will be offered
    /// (a capacity hint).
    fn new(keep: usize, expected: usize, cmp: C) -> Self {
        Self {
            keep,
            cmp,
            held: Vec::with_capacity(keep.min(expected)),
            heap: false,
            seq: 0,
        }
    }

    /// Order two held rows by key, then by input position.
    fn cmp_held(&self, a: &(K, usize, T), b: &(K, usize, T)) -> Ordering {
        (self.cmp)(&a.0, &b.0).then(a.1.cmp(&b.1))
    }

    /// Offer the next row in input order.
    fn offer(&mut self, key: K, row: T) {
        let entry = (key, self.seq, row);
        self.seq += 1;
        if !self.heap {
            if self.held.len() < self.keep {
                self.held.push(entry);
                return;
            }
            if self.keep == 0 {
                return;
            }
            // One row past `keep`: from here on, only the top rows matter.
            self.heap = true;
            for i in (0..self.held.len() / 2).rev() {
                self.sift_down(self.held.len(), i);
            }
        }
        if self.cmp_held(&entry, &self.held[0]).is_lt() {
            self.held[0] = entry;
            self.sift_down(self.held.len(), 0);
        }
    }

    /// Restore the max-heap order of `held[..len]` below `i`.
    fn sift_down(&mut self, len: usize, mut i: usize) {
        loop {
            let left = 2 * i + 1;
            if left >= len {
                return;
            }
            let right = left + 1;
            let mut largest = left;
            if right < len && self.cmp_held(&self.held[right], &self.held[left]).is_gt() {
                largest = right;
            }
            if self.cmp_held(&self.held[largest], &self.held[i]).is_le() {
                return;
            }
            self.held.swap(i, largest);
            i = largest;
        }
    }

    /// The held rows in sort order.
    fn into_sorted(mut self) -> impl Iterator<Item = T> {
        if self.heap {
            // Heap sort: move the largest row to the end until the heap is empty.
            for end in (1..self.held.len()).rev() {
                self.held.swap(0, end);
                self.sift_down(end, 0);
            }
        } else {
            // Every row fit: the stable sort of a plain `ORDER BY`. Rows are
            // held in input order, so ties keep it.
            let cmp = &self.cmp;
            self.held.sort_by(|a, b| cmp(&a.0, &b.0));
        }
        self.held.into_iter().map(|(_, _, row)| row)
    }
}

// ---------------------------------------------------------------------------
// WHERE pushdown (Issue #3831)
// ---------------------------------------------------------------------------

/// How the matcher applies the `WHERE` clause.
enum WhereFilter<'q> {
    /// No `WHERE` clause.
    None,
    /// Check the full predicate after the match.
    Post(&'q CypherExpr),
    /// Check each conjunct while the matcher binds.
    Push(Pushdown<'q>),
}

/// An equality on a pattern's first node that a property index answers:
/// the node has `label` and `key = value` (see [`MultiEval::index_anchors`]).
#[derive(Debug)]
struct IndexAnchor<'p> {
    label: &'p str,
    key: &'p str,
    value: PropertyValue,
}

/// The values `x` for which `x op value` can be true, or `None` if they are
/// not one range.
fn comparison_range(op: CypherCompOp, value: PropertyValue) -> Option<ValueRange> {
    match op {
        CypherCompOp::Lt => ValueRange::below(value, false),
        CypherCompOp::Le => ValueRange::below(value, true),
        CypherCompOp::Gt => ValueRange::above(value, false),
        CypherCompOp::Ge => ValueRange::above(value, true),
        CypherCompOp::Eq => {
            Some(ValueRange::above(value.clone(), true)?.intersect(ValueRange::below(value, true)?))
        }
        CypherCompOp::Ne => None,
    }
}

/// `expr` without its enclosing parentheses.
fn ungroup(mut expr: &CypherExpr) -> &CypherExpr {
    while let CypherExpr::Grouped(inner) = expr {
        expr = inner;
    }
    expr
}

/// The top-level `AND` conjuncts of a `WHERE` clause, ready for pushdown.
///
/// The matcher checks each conjunct one time, when it binds the last variable
/// of that conjunct. A row stays only if all conjuncts are [`Tri::True`]. This
/// gives the same result as the full predicate, because Kleene `AND` is `True`
/// only if each operand is `True`.
#[derive(Default)]
struct Pushdown<'q> {
    /// Conjuncts that read no variable. The matcher checks them one time,
    /// before the match.
    constant: Vec<&'q CypherExpr>,
    /// Conjuncts that read variables, each with the variables that it reads.
    bound: Vec<(&'q CypherExpr, Vec<&'q str>)>,
}

/// Plan how to apply `predicate`.
///
/// The plan uses pushdown only if no conjunct can return an error (see
/// [`predicate_is_infallible`]). Then an early check cannot cause a new error,
/// and a removed row cannot hide an error. If a conjunct can return an error,
/// the matcher applies the full predicate after the match.
fn plan_where<'q>(
    predicate: Option<&'q CypherExpr>,
    pattern: &'q [CypherPattern],
    params: &HashMap<String, CypherParameterValue>,
) -> WhereFilter<'q> {
    let Some(predicate) = predicate else {
        return WhereFilter::None;
    };
    let declared = declared_vars(pattern);
    let mut conjuncts = Vec::new();
    split_conjuncts(predicate, &mut conjuncts);
    let mut push = Pushdown::default();
    for conjunct in conjuncts {
        if !predicate_is_infallible(conjunct, &declared, params) {
            return WhereFilter::Post(predicate);
        }
        let mut reads = Vec::new();
        collect_read_vars(conjunct, &mut reads);
        reads.sort_unstable();
        reads.dedup();
        if reads.is_empty() {
            push.constant.push(conjunct);
        } else {
            push.bound.push((conjunct, reads));
        }
    }
    WhereFilter::Push(push)
}

/// Return an error if a pattern or `where_clause` refers to an unbound `$param`.
fn check_params(
    pattern: &[CypherPattern],
    where_clause: Option<&CypherExpr>,
    params: &HashMap<String, CypherParameterValue>,
) -> Result<(), CypherError> {
    let mut values: Vec<&CypherValue> = pattern_properties(pattern)
        .map(|(_, value)| value)
        .collect();
    if let Some(expr) = where_clause {
        collect_literals(expr, &mut values);
    }
    let mut names = values.into_iter().filter_map(|value| match value {
        CypherValue::Parameter(name) => Some(name),
        _ => None,
    });
    match names.find(|name| !params.contains_key(*name)) {
        Some(name) => Err(CypherError::ParameterError(format!(
            "unbound parameter: ${name}"
        ))),
        None => Ok(()),
    }
}

/// The inline properties of every node and relationship element.
fn pattern_properties(pattern: &[CypherPattern]) -> impl Iterator<Item = &(String, CypherValue)> {
    pattern
        .iter()
        .flat_map(|p| &p.elements)
        .flat_map(|element| match element {
            CypherPatternElement::Node(n) => &n.properties,
            CypherPatternElement::Relationship(r) => &r.properties,
        })
}

/// Collect the literals and `$param`s that `expr` refers to.
fn collect_literals<'q>(expr: &'q CypherExpr, out: &mut Vec<&'q CypherValue>) {
    match expr {
        CypherExpr::Value(value) => out.push(value),
        CypherExpr::FunctionCall { args, .. } | CypherExpr::List(args) => {
            for arg in args {
                collect_literals(arg, out);
            }
        }
        CypherExpr::Comparison { left, right, .. }
        | CypherExpr::And(left, right)
        | CypherExpr::Or(left, right) => {
            collect_literals(left, out);
            collect_literals(right, out);
        }
        CypherExpr::Not(inner)
        | CypherExpr::IsNull(inner)
        | CypherExpr::IsNotNull(inner)
        | CypherExpr::Grouped(inner) => collect_literals(inner, out),
        CypherExpr::In { expr, values } => {
            collect_literals(expr, out);
            for v in values {
                collect_literals(v, out);
            }
        }
        CypherExpr::Contains { expr, .. }
        | CypherExpr::StartsWith { expr, .. }
        | CypherExpr::EndsWith { expr, .. } => collect_literals(expr, out),
        CypherExpr::Variable(_) | CypherExpr::Property { .. } | CypherExpr::Star => {}
    }
}

/// Split `expr` into its top-level `AND` operands.
///
/// The split also goes into parentheses that hold an `AND`.
fn split_conjuncts<'q>(expr: &'q CypherExpr, out: &mut Vec<&'q CypherExpr>) {
    match expr {
        CypherExpr::And(a, b) => {
            split_conjuncts(a, out);
            split_conjuncts(b, out);
        }
        CypherExpr::Grouped(inner) if matches!(**inner, CypherExpr::And(..)) => {
            split_conjuncts(inner, out);
        }
        other => out.push(other),
    }
}

/// The node and relationship variables that the patterns declare.
fn declared_vars(pattern: &[CypherPattern]) -> HashSet<&str> {
    let mut vars = HashSet::new();
    for p in pattern {
        for element in &p.elements {
            let var = match element {
                CypherPatternElement::Node(n) => n.variable.as_deref(),
                CypherPatternElement::Relationship(r) => r.variable.as_deref(),
            };
            vars.extend(var);
        }
    }
    vars
}

/// Whether [`MultiEval::eval_predicate`] can never return an error for `expr`.
///
/// This check does not use the data. It accepts only shapes whose operands are
/// literals, bound parameters, or properties of declared variables.
fn predicate_is_infallible(
    expr: &CypherExpr,
    declared: &HashSet<&str>,
    params: &HashMap<String, CypherParameterValue>,
) -> bool {
    let pred = |e: &CypherExpr| predicate_is_infallible(e, declared, params);
    let value = |e: &CypherExpr| value_is_infallible(e, declared, params);
    match expr {
        CypherExpr::Comparison { left, right, .. } => value(left) && value(right),
        CypherExpr::And(a, b) | CypherExpr::Or(a, b) => pred(a) && pred(b),
        CypherExpr::Not(inner) | CypherExpr::Grouped(inner) => pred(inner),
        CypherExpr::IsNull(inner) | CypherExpr::IsNotNull(inner) => value(inner),
        CypherExpr::In { expr, values } => value(expr) && values.iter().all(value),
        CypherExpr::Contains { expr, .. }
        | CypherExpr::StartsWith { expr, .. }
        | CypherExpr::EndsWith { expr, .. } => value(expr),
        CypherExpr::Value(CypherValue::Bool(_)) => true,
        _ => false,
    }
}

/// Whether [`MultiEval::eval_value`] can never return an error for `expr`.
fn value_is_infallible(
    expr: &CypherExpr,
    declared: &HashSet<&str>,
    params: &HashMap<String, CypherParameterValue>,
) -> bool {
    match expr {
        CypherExpr::Value(CypherValue::Parameter(name)) => params.contains_key(name),
        CypherExpr::Value(_) => true,
        CypherExpr::Property { variable, .. } => declared.contains(variable.as_str()),
        CypherExpr::Grouped(inner) => value_is_infallible(inner, declared, params),
        _ => false,
    }
}

/// Whether [`MultiEval::project`] can never return an error for `ret`.
///
/// Like [`value_is_infallible`], this check does not use the data. A returned
/// entity variable must be declared by the pattern, and a returned expression
/// must be an infallible value.
fn return_is_infallible(
    ret: &CypherReturn,
    pattern: &[CypherPattern],
    params: &HashMap<String, CypherParameterValue>,
) -> bool {
    let declared = declared_vars(pattern);
    ret.items.iter().all(|item| match item {
        CypherReturnItem::Star => true,
        CypherReturnItem::Variable(v)
        | CypherReturnItem::Expression {
            expr: CypherExpr::Variable(v),
            ..
        } => declared.contains(v.as_str()),
        CypherReturnItem::Expression { expr, .. } => value_is_infallible(expr, &declared, params),
    })
}

/// Collect the variables that an infallible predicate reads.
fn collect_read_vars<'q>(expr: &'q CypherExpr, out: &mut Vec<&'q str>) {
    match expr {
        CypherExpr::Property { variable, .. } => out.push(variable.as_str()),
        CypherExpr::Comparison { left, right, .. } => {
            collect_read_vars(left, out);
            collect_read_vars(right, out);
        }
        CypherExpr::And(a, b) | CypherExpr::Or(a, b) => {
            collect_read_vars(a, out);
            collect_read_vars(b, out);
        }
        CypherExpr::Not(inner)
        | CypherExpr::Grouped(inner)
        | CypherExpr::IsNull(inner)
        | CypherExpr::IsNotNull(inner) => collect_read_vars(inner, out),
        CypherExpr::In { expr, values } => {
            collect_read_vars(expr, out);
            for v in values {
                collect_read_vars(v, out);
            }
        }
        CypherExpr::Contains { expr, .. }
        | CypherExpr::StartsWith { expr, .. }
        | CypherExpr::EndsWith { expr, .. } => collect_read_vars(expr, out),
        _ => {}
    }
}

/// Add every `variable.property` key that `expr` reads to `keys`.
fn collect_property_keys(expr: &CypherExpr, keys: &mut ResolvedKeys) {
    match expr {
        CypherExpr::Property { property, .. } => keys.insert(property),
        CypherExpr::Comparison { left, right, .. }
        | CypherExpr::And(left, right)
        | CypherExpr::Or(left, right) => {
            collect_property_keys(left, keys);
            collect_property_keys(right, keys);
        }
        CypherExpr::Not(inner)
        | CypherExpr::Grouped(inner)
        | CypherExpr::IsNull(inner)
        | CypherExpr::IsNotNull(inner)
        | CypherExpr::Contains { expr: inner, .. }
        | CypherExpr::StartsWith { expr: inner, .. }
        | CypherExpr::EndsWith { expr: inner, .. } => collect_property_keys(inner, keys),
        CypherExpr::In { expr, values } => {
            collect_property_keys(expr, keys);
            for v in values {
                collect_property_keys(v, keys);
            }
        }
        CypherExpr::FunctionCall { args: items, .. } | CypherExpr::List(items) => {
            for a in items {
                collect_property_keys(a, keys);
            }
        }
        CypherExpr::Value(_) | CypherExpr::Variable(_) | CypherExpr::Star => {}
    }
}

// ---------------------------------------------------------------------------
// Free helpers
// ---------------------------------------------------------------------------

/// Look up the entity bound to `var` in a binding.
fn lookup<'b>(binding: &'b Binding, var: &str) -> Option<&'b EntityResult> {
    binding.iter().find(|(name, _)| name == var).map(|(_, e)| e)
}

/// The edge id of an entity, if it is an edge.
fn entity_edge_id(entity: &EntityResult) -> Option<EdgeId> {
    match entity {
        EntityResult::Edge(e) => Some(e.id),
        EntityResult::EdgeId(id) => Some(*id),
        _ => None,
    }
}

/// A property value of a bound entity (node or edge), borrowed from the
/// entity unless it is a synthesized edge field.
///
/// For an EDGE, reserved structural fields (`type`/`label`/`source`/`target`/
/// `id`) resolve against the edge struct and **shadow** any user property of the
/// same name (Issue #3622), matching the SQL/AQL edge lane -- so
/// `ORDER BY r.type` / `WHERE r.target = ...` see the label / endpoint rather
/// than a (usually absent) user property. A genuine user key falls through to
/// the edge's properties.
///
/// `keys` holds the statement's resolved property keys; a key it does not hold
/// falls back to the interner lookup in [`PropertyMap::get`].
///
/// [`PropertyMap::get`]: crate::core::property::PropertyMap::get
fn entity_property_ref<'b>(
    entity: EntityRef<'b>,
    property: &str,
    keys: &ResolvedKeys,
) -> Option<Cow<'b, PropertyValue>> {
    match entity {
        EntityRef::Node(n) => keys.get(&n.properties, property).map(Cow::Borrowed),
        EntityRef::Edge(e) => crate::query::executor::iterators::edge_structural_value(e, property)
            .map(Cow::Owned)
            .or_else(|| keys.get(&e.properties, property).map(Cow::Borrowed)),
        EntityRef::Bare => None,
    }
}

/// Convert a runtime parameter value into a [`PropertyValue`].
fn param_to_property(param: &CypherParameterValue) -> PropertyValue {
    match param {
        CypherParameterValue::Null => PropertyValue::Null,
        CypherParameterValue::Bool(b) => PropertyValue::Bool(*b),
        CypherParameterValue::Int(n) => PropertyValue::Int(*n),
        CypherParameterValue::Float(f) => PropertyValue::Float(*f),
        CypherParameterValue::String(s) => PropertyValue::String(std::sync::Arc::from(s.as_str())),
        CypherParameterValue::Embedding(e) => PropertyValue::Vector(std::sync::Arc::clone(e)),
        CypherParameterValue::List(items) => PropertyValue::Array(std::sync::Arc::new(
            items.iter().map(param_to_property).collect(),
        )),
    }
}

/// Entity variable names for `RETURN *`, sorted **alphabetically** (FIX #7).
///
/// openCypher / Neo4j return `*` variables in alphabetical order for a
/// deterministic, declaration-order-independent projection. The names are the
/// node and relationship variables declared across every pattern (deduped).
fn return_star_var_order(patterns: &[CypherPattern]) -> Vec<String> {
    let mut seen = HashSet::new();
    for pattern in patterns {
        for element in &pattern.elements {
            let var = match element {
                CypherPatternElement::Node(n) => n.variable.as_ref(),
                CypherPatternElement::Relationship(r) => r.variable.as_ref(),
            };
            if let Some(v) = var {
                seen.insert(v.clone());
            }
        }
    }
    let mut order: Vec<String> = seen.into_iter().collect();
    order.sort();
    order
}

/// Default output column name for a non-aliased scalar expression.
fn default_column_name(expr: &CypherExpr) -> String {
    match expr {
        CypherExpr::Property { variable, property } => format!("{variable}.{property}"),
        CypherExpr::Variable(name) => name.clone(),
        other => format!("{other:?}"),
    }
}

/// Whether an expression contains an aggregate function call.
fn expr_has_aggregate(expr: &CypherExpr) -> bool {
    match expr {
        CypherExpr::FunctionCall { name, args, .. } => {
            is_aggregate_name(name) || args.iter().any(expr_has_aggregate)
        }
        CypherExpr::Comparison { left, right, .. } => {
            expr_has_aggregate(left) || expr_has_aggregate(right)
        }
        CypherExpr::And(a, b) | CypherExpr::Or(a, b) => {
            expr_has_aggregate(a) || expr_has_aggregate(b)
        }
        CypherExpr::Not(inner)
        | CypherExpr::IsNull(inner)
        | CypherExpr::IsNotNull(inner)
        | CypherExpr::Grouped(inner) => expr_has_aggregate(inner),
        CypherExpr::In { expr, values } => {
            expr_has_aggregate(expr) || values.iter().any(expr_has_aggregate)
        }
        CypherExpr::Contains { expr, .. }
        | CypherExpr::StartsWith { expr, .. }
        | CypherExpr::EndsWith { expr, .. } => expr_has_aggregate(expr),
        CypherExpr::List(items) => items.iter().any(expr_has_aggregate),
        CypherExpr::Value(_)
        | CypherExpr::Variable(_)
        | CypherExpr::Property { .. }
        | CypherExpr::Star => false,
    }
}

/// Whether `name` is a case-insensitive aggregate function name.
fn is_aggregate_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "COUNT" | "SUM" | "AVG" | "MIN" | "MAX" | "COLLECT"
    )
}

/// Equality with int/float numeric coercion; other types use `PropertyValue`'s
/// own equality.
pub(crate) fn loosely_equal(a: &PropertyValue, b: &PropertyValue) -> bool {
    query_eq(a, b)
}

/// Partial ordering over comparable scalar values (numeric, string, bool).
fn partial_cmp(a: &PropertyValue, b: &PropertyValue) -> Option<Ordering> {
    match (a, b) {
        (PropertyValue::Int(x), PropertyValue::Int(y)) => Some(x.cmp(y)),
        (PropertyValue::Int(x), PropertyValue::Float(y)) => cmp_int_float(*x, *y),
        (PropertyValue::Float(x), PropertyValue::Int(y)) => {
            cmp_int_float(*y, *x).map(Ordering::reverse)
        }
        (PropertyValue::Float(x), PropertyValue::Float(y)) => x.partial_cmp(y),
        (PropertyValue::String(x), PropertyValue::String(y)) => Some(x.as_ref().cmp(y.as_ref())),
        (PropertyValue::Bool(x), PropertyValue::Bool(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

/// Evaluate a comparison operator over two scalar values.
/// If `expr` is a property access on a variable bound to an EDGE, return the
/// edge and property name (Issue #3622); otherwise `None`.
fn edge_property_operand<'b, S: Scope>(
    expr: &'b CypherExpr,
    binding: &'b S,
) -> Option<(&'b Edge, &'b str)> {
    let CypherExpr::Property { variable, property } = expr else {
        return None;
    };
    match binding.entity(variable) {
        Some(EntityRef::Edge(e)) => Some((e, property.as_str())),
        _ => None,
    }
}

/// Resolve an edge leaf's value (Issue #3622): reserved structural fields
/// (`type`/`label`/`source`/`target`/`id`) shadow user props, otherwise the
/// edge's own properties. Shared by every edge-leaf evaluator so the
/// reserved-vs-user precedence is single-sourced. Returns a [`Cow`] so a user
/// property is borrowed (no clone); only a synthesized structural value is
/// owned.
fn edge_leaf_value<'a>(edge: &'a Edge, prop: &str) -> Option<std::borrow::Cow<'a, PropertyValue>> {
    use std::borrow::Cow;
    if let Some(v) = crate::query::executor::iterators::edge_structural_value(edge, prop) {
        return Some(Cow::Owned(v));
    }
    edge.get_property(prop).map(Cow::Borrowed)
}

/// Evaluate a string edge-leaf op (`CONTAINS`/`STARTS WITH`/`ENDS WITH`)
/// (Issue #3622): a missing, null or non-string edge value is Null.
fn edge_leaf_string_op(edge: &Edge, prop: &str, f: impl FnOnce(&str) -> bool) -> Tri {
    match edge_leaf_value(edge, prop).as_deref() {
        Some(PropertyValue::String(s)) => Tri::from_bool(f(s.as_ref())),
        _ => Tri::Null,
    }
}

/// Compare two present, non-null values. Equality is definite; a range
/// comparison between values with no order (a string and a number) is Null.
fn compare(a: &PropertyValue, b: &PropertyValue, op: CypherCompOp) -> Tri {
    let ordered = |accept: fn(Ordering) -> bool| match partial_cmp(a, b) {
        Some(o) => Tri::from_bool(accept(o)),
        None => Tri::Null,
    };
    match op {
        CypherCompOp::Eq => Tri::from_bool(loosely_equal(a, b)),
        CypherCompOp::Ne => Tri::from_bool(!loosely_equal(a, b)),
        CypherCompOp::Lt => ordered(|o| o == Ordering::Less),
        CypherCompOp::Le => ordered(|o| o != Ordering::Greater),
        CypherCompOp::Gt => ordered(|o| o == Ordering::Greater),
        CypherCompOp::Ge => ordered(|o| o != Ordering::Less),
    }
}

/// Compare two rows' ordered sort keys per the `ORDER BY` directions.
fn compare_order_keys(
    a: &[Option<PropertyValue>],
    b: &[Option<PropertyValue>],
    ret: &CypherReturn,
) -> Ordering {
    ret.order_by
        .iter()
        .zip(a.iter().zip(b))
        .map(|(item, (a, b))| {
            PropertyValue::sort_key_order(a.as_ref(), b.as_ref(), item.descending)
        })
        .find(|ord| ord.is_ne())
        .unwrap_or(Ordering::Equal)
}

/// The identity of a projected row for `DISTINCT`: its bound entities, then
/// its column values. Every row of one statement has the same bindings and
/// columns in the same order, so their names add nothing.
type RowKey = (Vec<(u8, u64)>, Vec<ValueKey>);

fn row_dedup_key(row: &QueryRow) -> RowKey {
    let entities = row.bindings.iter().flatten();
    let columns = row.columns.iter().flatten();
    (
        entities.map(|(_, e)| entity_kind_id(e)).collect(),
        columns.map(|(_, v)| ValueKey::new(v)).collect(),
    )
}

/// A `(kind_tag, id)` identity for an entity result.
fn entity_kind_id(entity: &EntityResult) -> (u8, u64) {
    match entity {
        EntityResult::Node(n) => (0, n.id.as_u64()),
        EntityResult::NodeId(id) => (0, id.as_u64()),
        EntityResult::Edge(e) => (1, e.id.as_u64()),
        EntityResult::EdgeId(id) => (1, id.as_u64()),
        EntityResult::Null => (2, 0),
    }
}

/// Deduplicate projected rows by their stable key (first occurrence wins),
/// using a [`HashSet`] for O(n) total work (FIX #8).
fn distinct_rows(rows: Vec<(Binding, QueryRow)>) -> Vec<(Binding, QueryRow)> {
    let mut seen: HashSet<RowKey> = HashSet::with_capacity(rows.len());
    let mut out = Vec::with_capacity(rows.len());
    for (binding, row) in rows {
        if seen.insert(row_dedup_key(&row)) {
            out.push((binding, row));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Result iterator
// ---------------------------------------------------------------------------

/// A vector-backed [`ResultIterator`] wrapping pre-computed rows.
struct VecResultIterator {
    rows: std::vec::IntoIter<QueryRow>,
}

impl VecResultIterator {
    fn new(rows: Vec<QueryRow>) -> Self {
        Self {
            rows: rows.into_iter(),
        }
    }
}

impl ResultIterator for VecResultIterator {
    fn next(&mut self) -> Option<CoreResult<QueryRow>> {
        self.rows.next().map(Ok)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.rows.len();
        (n, Some(n))
    }
}

#[cfg(test)]
mod tests;
