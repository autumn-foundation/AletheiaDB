//! AST to IR Converter
//!
//! This module converts parsed AQL (Aletheia Query Language) queries from their
//! Abstract Syntax Tree (AST) representation into the internal `Query` type that
//! can be executed by the query planner and executor.
//!
//! # Architecture
//!
//! The query processing pipeline in AletheiaDB follows this flow:
//!
//! ```text
//! AQL String → [Parser] → AST → [Converter] → Query → [Planner] → PhysicalPlan → [Executor] → Results
//! ```
//!
//! This module handles the **Converter** step, bridging the gap between the
//! human-readable AST and the internal query representation.
//!
//! # Quick Start
//!
//! The simplest way to execute an AQL query is using the [`parse_query`] function:
//!
//! ```rust
//! use aletheiadb::query::{parse_query, QueryPlanner};
//! use aletheiadb::query::planner::Statistics;
//! use aletheiadb::storage::CurrentStorage;
//! use std::sync::Arc;
//!
//! // Parse and convert an AQL query
//! let query = parse_query("MATCH (n:Person) WHERE n.age > 21 RETURN n LIMIT 10")
//!     .expect("Failed to parse query");
//!
//! // Create planner and execute
//! let storage = Arc::new(CurrentStorage::new());
//! let stats = Arc::new(Statistics::default());
//! let planner = QueryPlanner::new(stats, storage);
//! let plan = planner.plan(query).expect("Failed to plan query");
//! ```
//!
//! # Using Parameters
//!
//! For queries with dynamic values, use parameterized queries to prevent injection
//! and improve performance through query caching:
//!
//! ```rust
//! use aletheiadb::query::{parse_query_with_params, ParameterValue};
//! use aletheiadb::query::ir::PredicateValue;
//! use std::collections::HashMap;
//! use std::sync::Arc;
//!
//! // Create parameter bindings
//! let mut params = HashMap::new();
//! params.insert(
//!     "min_age".to_string(),
//!     ParameterValue::Value(PredicateValue::Int(21)),
//! );
//!
//! // Parse with parameters (not yet fully supported in WHERE clause)
//! // For vector search with embedding parameters:
//! let mut vector_params = HashMap::new();
//! vector_params.insert(
//!     "embedding".to_string(),
//!     ParameterValue::Embedding(Arc::from([0.1f32, 0.2, 0.3].as_slice())),
//! );
//!
//! let query = parse_query_with_params(
//!     "SIMILAR TO $embedding LIMIT 10",
//!     vector_params,
//! ).expect("Failed to parse query");
//! ```
//!
//! # Supported Query Features
//!
//! ## Graph Pattern Matching (MATCH)
//!
//! ```text
//! MATCH (n:Person)                           -- Node with label
//! MATCH (n:Person)-[:KNOWS]->(m)             -- Outgoing relationship
//! MATCH (n)<-[:FOLLOWS]-(m)                  -- Incoming relationship
//! MATCH (n)-[:FRIENDS]-(m)                   -- Bidirectional
//! MATCH (n)-[:KNOWS*1..3]->(m)               -- Variable-length path
//! ```
//!
//! ## Vector Search
//!
//! ```text
//! SIMILAR TO [0.1, 0.2, 0.3] LIMIT 10        -- k-NN search with literal
//! SIMILAR TO $embedding LIMIT 10             -- k-NN with parameter
//! FIND SIMILAR TO ($node_id) LIMIT 5         -- Find similar to existing node
//! MATCH (n) RANK BY SIMILARITY TO [...] TOP 5 -- Rank existing results
//! ```
//!
//! ## Temporal Queries
//!
//! ```text
//! AS OF 1704067200000000 MATCH (n) ...       -- Point-in-time (microseconds)
//! AS OF 1704067200000000, 1704153600000000 MATCH ... -- Valid time, tx time
//! BETWEEN 1704067200000000 AND 1704153600000000 MATCH ... -- Time range
//! ```
//!
//! ## Predicates (WHERE clause)
//!
//! ```text
//! WHERE n.age > 21                           -- Comparison
//! WHERE n.name = 'Alice'                     -- Equality
//! WHERE n.status IN ['active', 'pending']   -- IN list
//! WHERE n.bio CONTAINS 'engineer'            -- String contains
//! WHERE n.name STARTS WITH 'A'               -- String prefix
//! WHERE n.email ENDS WITH '.com'             -- String suffix
//! WHERE EXISTS(n.email)                      -- Property exists
//! WHERE n.deleted IS NULL                    -- NULL check
//! WHERE n.age > 21 AND n.active = true       -- Logical AND
//! WHERE n.role = 'admin' OR n.role = 'mod'   -- Logical OR
//! WHERE NOT n.banned = true                  -- Logical NOT
//! ```
//!
//! ## Result Modifiers
//!
//! ```text
//! RETURN n                                   -- Return nodes
//! RETURN DISTINCT n                          -- Deduplicate
//! RETURN n.name, n.age                       -- Project properties
//! SKIP 10 LIMIT 20                           -- Pagination
//! ```
//!
//! # Manual Conversion
//!
//! For more control, use [`AstConverter`] directly:
//!
//! ```rust
//! use aletheiadb::query::{Parser, AstConverter, ParameterValue};
//! use aletheiadb::core::NodeId;
//!
//! // Parse the query
//! let ast = Parser::parse("FIND SIMILAR TO ($node) LIMIT 5")
//!     .expect("Parse failed");
//!
//! // Create converter with parameters
//! let mut converter = AstConverter::new();
//! converter.bind("node", ParameterValue::NodeId(NodeId::new(42).unwrap()));
//!
//! // Convert to Query
//! let query = converter.convert(&ast).expect("Conversion failed");
//! ```
//!
//! # Error Handling
//!
//! The converter returns detailed errors for:
//!
//! - **Missing parameters**: When a `$param` reference has no binding
//! - **Type mismatches**: When a parameter has the wrong type (e.g., NodeId vs Embedding)
//! - **Invalid timestamps**: When timestamp strings can't be parsed
//! - **Syntax errors**: Propagated from the parser
//!
//! ```rust
//! use aletheiadb::query::parse_query;
//!
//! // Missing parameter error
//! let result = parse_query("SIMILAR TO $missing LIMIT 10");
//! assert!(result.is_err());
//! ```
//!
//! # Performance Considerations
//!
//! - **Reuse converters**: Create one [`AstConverter`] and reuse it for multiple
//!   queries with the same parameters
//! - **Avoid large IN lists**: Large `IN [...]` clauses are converted to sequential
//!   value checks; consider using joins for very large lists

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use crate::core::NodeId;
use crate::core::error::{Error, QueryError, Result};
use crate::core::temporal::{TimeRange, Timestamp, time};

use super::ast::{
    AlignClause, AlignMode as AstAlignMode, ComparisonOp, DepthSpec, EmbeddingRef, Expression,
    NodePattern, NodeRef, OrderClause, Pattern, PatternElement, PredicateExpr, PropertyValue,
    QueryAst, RelationshipDirection, RelationshipPattern, ReturnClause, SourceClause,
    TemporalClause, TimestampLiteral, WindowClause, WindowReturnItem,
};
use super::builder::Query;
use super::ir::{
    AggregateArg, AggregateFunc, AggregateSpec, AlignNodeSource, AlignOutputItem, AlignParticipant,
    Predicate, PredicateValue, ProvenanceCmp, ProvenanceField, ProvenanceOperand,
    ProvenancePredicate, ProvenanceProjection, ProvenanceProjectionItem, QueryOp, SortKey,
    TemporalAlignSpec, TemporalWindowSpec, TraversalDepth, WindowAggFunc, WindowAggregateSpec,
};
use super::plan::{QueryHints, TemporalContext};
use super::temporal_join::AlignMode as JoinAlignMode;
use super::temporal_window::{self, WindowError, WindowGranularity, WindowUnit};

/// Map a provenance accessor function name to its [`ProvenanceField`]
/// (case-insensitive), or `None` if the name is not a provenance accessor
/// (Issue #3354a).
///
/// Shared by the AQL converter and the Cypher converter
/// (`src/cypher/converter.rs`, Issue #3354b) so both surfaces recognize exactly
/// the same accessor names.
pub(crate) fn provenance_field_name(name: &str) -> Option<ProvenanceField> {
    match name.to_ascii_lowercase().as_str() {
        "source" => Some(ProvenanceField::Source),
        "confidence" => Some(ProvenanceField::Confidence),
        "reason" => Some(ProvenanceField::Reason),
        _ => None,
    }
}

/// Map an AST [`ComparisonOp`] to the IR [`ProvenanceCmp`] (Issue #3354a).
fn provenance_cmp_from_ast(op: ComparisonOp) -> ProvenanceCmp {
    match op {
        ComparisonOp::Eq => ProvenanceCmp::Eq,
        ComparisonOp::Ne => ProvenanceCmp::Ne,
        ComparisonOp::Lt => ProvenanceCmp::Lt,
        ComparisonOp::Le => ProvenanceCmp::Le,
        ComparisonOp::Gt => ProvenanceCmp::Gt,
        ComparisonOp::Ge => ProvenanceCmp::Ge,
    }
}

/// Flip a comparison operator when its operands are swapped, so an accessor on
/// the right-hand side (`0.9 <= confidence(x)`) lowers identically to the
/// accessor-on-left form (`confidence(x) >= 0.9`). Equality/inequality are
/// symmetric (Issue #3354a).
fn flip_comparison_op(op: ComparisonOp) -> ComparisonOp {
    match op {
        ComparisonOp::Eq => ComparisonOp::Eq,
        ComparisonOp::Ne => ComparisonOp::Ne,
        ComparisonOp::Lt => ComparisonOp::Gt,
        ComparisonOp::Le => ComparisonOp::Ge,
        ComparisonOp::Gt => ComparisonOp::Lt,
        ComparisonOp::Ge => ComparisonOp::Le,
    }
}

/// AST-agnostic reason a provenance accessor comparison could not be lowered
/// (Issue #3354a / #3354b).
///
/// Both the AQL converter ([`AstConverter::build_provenance_comparison`]) and
/// the Cypher converter (`src/cypher/converter.rs`) convert their own
/// operand/operator into the surface-neutral IR triple
/// `(ProvenanceField, ProvenanceCmp, ProvenanceOperand)`, call
/// [`lower_provenance_comparison`], and then map this neutral error into their
/// own error vocabulary. Sharing the lowering keeps the folding, type-check,
/// ordering-op rejection, and `[0,1]`/NaN validation semantics identical across
/// both surfaces (no copy-pasted semantics to drift).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProvenanceLoweringError {
    /// An ordering operator (`<`, `<=`, `>`, `>=`) was applied to a string
    /// accessor (`source`/`reason`), which supports only `=`/`<>`. Rejected
    /// fail-closed rather than silently accepted as a lexicographic comparison.
    OrderingOpOnStringField {
        /// The offending string accessor.
        field: ProvenanceField,
    },
    /// `confidence(x)` was compared to a non-numeric operand.
    ConfidenceNotNumeric,
    /// `source(x)`/`reason(x)` was compared to a non-string operand.
    StringFieldNotString {
        /// The offending string accessor.
        field: ProvenanceField,
    },
    /// A `confidence(x)` numeric operand was NaN or outside `[0.0, 1.0]`.
    ConfidenceOutOfRange {
        /// The reusable-filter field name that rejected the value (for the
        /// structured-error `parameter`/`details` payload).
        field: &'static str,
        /// The rejected value (may be NaN).
        value: f64,
    },
    /// Defensive: the reusable [`ProvenanceFilter::validated`] rejected the
    /// folded positive shape. Unreachable through either surface today (the
    /// source `=` fold passes a single non-empty scalar), retained so the
    /// production path never `unwrap`s.
    FilterValidation {
        /// The reusable-filter field name that rejected the input.
        field: &'static str,
        /// The rejection message.
        message: String,
    },
}

/// Lower a provenance accessor comparison `field(x) <cmp> operand` (with the
/// accessor already normalized to the left) into a [`Predicate::Provenance`]
/// (Issue #3354a / #3354b).
///
/// This is the single, surface-agnostic home of the provenance-comparison
/// semantics:
///
/// - `confidence(x)` accepts only a numeric operand, validated to `[0,1]`/non-NaN
///   via [`ProvenanceFilter::validated`](crate::core::provenance::ProvenanceFilter::validated);
///   the foldable positive shape `confidence(x) >= t` reuses the core filter's
///   inclusive min-confidence semantics via `matches`, other operators use the
///   general accessor form.
/// - `source(x)`/`reason(x)` accept only a string operand and only `=`/`<>`
///   (ordering operators are rejected fail-closed). The foldable positive shape
///   `source(x) = 'S'` reuses the core filter's any-of exact-match semantics.
///
/// Absent-provenance handling is delegated to
/// [`ProvenancePredicate::evaluate`], which mirrors `ProvenanceFilter::matches`
/// (unattributed rows excluded).
pub(crate) fn lower_provenance_comparison(
    field: ProvenanceField,
    cmp: ProvenanceCmp,
    operand: ProvenanceOperand,
) -> std::result::Result<Predicate, ProvenanceLoweringError> {
    match (field, operand) {
        (ProvenanceField::Confidence, ProvenanceOperand::Num(n)) => {
            // Validate the confidence literal (range + NaN) once for every
            // operator, reusing the core rules; the filter is only folded for
            // the `>=` shape below.
            let filter =
                crate::core::provenance::ProvenanceFilter::validated(None, None, Some(n), false)
                    .map_err(|e| ProvenanceLoweringError::ConfidenceOutOfRange {
                        field: e.field(),
                        value: n,
                    })?;
            // Foldable positive shape: `confidence(x) >= t`. If the validated
            // filter is inactive (defensive: a set min_confidence always yields
            // an active filter), fall back to the general accessor form rather
            // than panicking (coding standard: no expect/unwrap on the
            // production path).
            match (matches!(cmp, ProvenanceCmp::Ge), filter) {
                (true, Some(filter)) => {
                    Ok(Predicate::Provenance(ProvenancePredicate::Filter(filter)))
                }
                _ => Ok(Predicate::Provenance(ProvenancePredicate::Accessor {
                    field,
                    op: cmp,
                    operand: ProvenanceOperand::Num(n),
                })),
            }
        }
        (ProvenanceField::Confidence, ProvenanceOperand::Str(_)) => {
            Err(ProvenanceLoweringError::ConfidenceNotNumeric)
        }
        (ProvenanceField::Source | ProvenanceField::Reason, ProvenanceOperand::Str(s)) => {
            // `source`/`reason` are string accessors: only equality and
            // inequality are supported. Ordering operators are rejected here
            // (fail-closed) rather than silently accepted as lexicographic
            // comparisons.
            if matches!(
                cmp,
                ProvenanceCmp::Lt | ProvenanceCmp::Le | ProvenanceCmp::Gt | ProvenanceCmp::Ge
            ) {
                return Err(ProvenanceLoweringError::OrderingOpOnStringField { field });
            }
            // Foldable positive shape: `source(x) = 'S'` reuses the core
            // filter's any-of exact-match semantics via `matches`. `reason` and
            // the `<>` operator use the general accessor form.
            if field == ProvenanceField::Source && matches!(cmp, ProvenanceCmp::Eq) {
                let filter = crate::core::provenance::ProvenanceFilter::validated(
                    Some(s.clone()),
                    None,
                    None,
                    false,
                )
                .map_err(|e| ProvenanceLoweringError::FilterValidation {
                    field: e.field(),
                    message: e.to_string(),
                })?;
                if let Some(filter) = filter {
                    Ok(Predicate::Provenance(ProvenancePredicate::Filter(filter)))
                } else {
                    Ok(Predicate::Provenance(ProvenancePredicate::Accessor {
                        field,
                        op: cmp,
                        operand: ProvenanceOperand::Str(s),
                    }))
                }
            } else {
                Ok(Predicate::Provenance(ProvenancePredicate::Accessor {
                    field,
                    op: cmp,
                    operand: ProvenanceOperand::Str(s),
                }))
            }
        }
        (ProvenanceField::Source | ProvenanceField::Reason, ProvenanceOperand::Num(_)) => {
            Err(ProvenanceLoweringError::StringFieldNotString { field })
        }
    }
}

/// Converts a parsed [`QueryAst`] into a [`Query`] that can be executed.
///
/// The `AstConverter` is the bridge between the parser output (AST) and the
/// query execution engine. It transforms the tree-structured AST into a
/// sequence of [`QueryOp`] operations that the planner can optimize.
///
/// # Conversion Process
///
/// The converter processes the AST in this order:
///
/// 1. **Temporal context**: `AS OF` or `BETWEEN` clauses → [`TemporalContext`]
/// 2. **Source clause**: `MATCH` patterns or vector search → source [`QueryOp`]s
/// 3. **WHERE clause**: Predicates → [`QueryOp::Filter`]
/// 4. **RANK clause**: Similarity ranking → [`QueryOp::RankBySimilarity`]
/// 5. **RETURN DISTINCT**: [`QueryOp::Distinct`]
/// 6. **ORDER BY clause**: Sort keys → [`QueryOp::Sort`]
/// 7. **Modifiers**: `SKIP`, `LIMIT` → [`QueryOp::Skip`], [`QueryOp::Limit`]
/// 8. **RETURN clause**: Projections → [`QueryOp::Project`], last, so that
///    `ORDER BY` can read a property that `RETURN` does not name
///
/// # Example
///
/// ```rust
/// use aletheiadb::query::{Parser, AstConverter};
///
/// let ast = Parser::parse("MATCH (n:Person) WHERE n.age > 21 RETURN n").unwrap();
/// let converter = AstConverter::new();
/// let query = converter.convert(&ast).unwrap();
///
/// // The query now contains: ScanNodes, Filter, Project operations
/// ```
///
/// # Parameter Binding
///
/// Use [`bind`](Self::bind) to set parameter values before conversion:
///
/// ```rust
/// use aletheiadb::query::{Parser, AstConverter, ParameterValue};
/// use std::sync::Arc;
///
/// let ast = Parser::parse("SIMILAR TO $embedding LIMIT 10").unwrap();
///
/// let mut converter = AstConverter::new();
/// converter.bind(
///     "embedding",
///     ParameterValue::Embedding(Arc::from([0.1f32, 0.2, 0.3].as_slice())),
/// );
///
/// let query = converter.convert(&ast).unwrap();
/// ```
pub struct AstConverter {
    /// Parameter bindings for the query.
    ///
    /// Parameters are referenced in AQL using `$name` syntax and must be
    /// bound before conversion.
    parameters: HashMap<String, ParameterValue>,
}

/// Parameter values that can be bound to a query.
///
/// AQL queries can reference parameters using the `$name` syntax. These
/// parameters must be bound to actual values before the query can be
/// converted and executed.
///
/// # Parameter Types
///
/// | Type | AQL Usage | Example |
/// |------|-----------|---------|
/// | `NodeId` | `FIND SIMILAR TO ($node)` | Reference to a specific node |
/// | `Embedding` | `SIMILAR TO $embedding` | Vector for k-NN search |
/// | `Value` | `WHERE n.age > $min_age` | Scalar comparison value |
///
/// # Example
///
/// ```rust
/// use aletheiadb::query::ParameterValue;
/// use aletheiadb::query::ir::PredicateValue;
/// use aletheiadb::core::NodeId;
/// use std::sync::Arc;
///
/// // Node ID parameter
/// let node_param = ParameterValue::NodeId(NodeId::new(42).unwrap());
///
/// // Embedding parameter (384-dimensional vector)
/// let embedding_param = ParameterValue::Embedding(
///     Arc::from(vec![0.0f32; 384].as_slice())
/// );
///
/// // Scalar value parameter
/// let age_param = ParameterValue::Value(PredicateValue::Int(21));
/// let name_param = ParameterValue::Value(PredicateValue::String("Alice".to_string()));
/// ```
#[derive(Debug, Clone)]
pub enum ParameterValue {
    /// A node ID parameter for `FIND SIMILAR TO ($node)` queries.
    ///
    /// Used when searching for nodes similar to an existing node.
    NodeId(NodeId),

    /// An embedding vector parameter for `SIMILAR TO $embedding` queries.
    ///
    /// The vector dimensions must match the configured index dimensions.
    Embedding(Arc<[f32]>),

    /// A scalar value parameter for use in predicates.
    ///
    /// Supports all predicate value types: null, bool, int, float, string.
    Value(PredicateValue),
}

/// The inline property key that names the node id in an AQL node pattern.
const INLINE_ID_KEY: &str = "id";

/// Whether a relationship's depth spec denotes a single, fixed-length hop
/// (exactly one edge), the only shape whose relationship variable can bind a
/// single traversed edge for edge-property WHERE / ORDER BY (Issue #3622).
fn is_simple_hop_depth(depth: &Option<DepthSpec>) -> bool {
    matches!(depth, None | Some(DepthSpec::Exact(1)))
}

/// Per-query classification of a MATCH pattern's variables, used to scope AQL
/// `WHERE` / `ORDER BY` leaves that reference the **relationship** variable to
/// the row's traversed edge side channel (Issue #3622). A node-variable `WHERE`
/// leaf stays unwrapped and is evaluated at the hop that binds its node
/// ([`EdgeScope::position`], Issue #3977); a relationship-variable leaf in a
/// shape that cannot bind a single edge (multi-hop or variable-length) is
/// rejected with a structured error rather than silently applied to the wrong
/// entity.
///
/// Lane scope / AQL-vs-Cypher differences (Issue #3622):
/// - AQL rejects a cross-entity property-to-property comparison such as
///   `r.since = b.age` (see [`AstConverter::convert_comparison`]); Cypher's
///   multi-variable evaluator supports it.
/// - `RETURN r` returns the edge of a pattern with one fixed-length hop, and is
///   refused in any other shape (Issue #4001, see `converter/variables.rs`).
#[derive(Default)]
struct EdgeScope {
    /// All relationship variable names declared across the MATCH patterns.
    rel_vars: HashSet<String>,
    /// All node variable names declared across the MATCH patterns.
    node_vars: HashSet<String>,
    /// Hop index of each node variable of the last MATCH pattern: `0` for its
    /// first node, `k` for the node its `k`-th relationship reaches. A
    /// repeated variable keeps its last index.
    node_positions: HashMap<String, usize>,
    /// Node and relationship variables of the earlier comma-separated
    /// patterns. The pipeline keeps the rows of the last pattern only.
    earlier_vars: HashSet<String>,
    /// Number of relationships in the last MATCH pattern.
    hops: usize,
    /// The single relationship variable, iff the MATCH has exactly one
    /// relationship and it is a simple single hop; `None` otherwise.
    single_hop_rel: Option<String>,
    /// True iff the MATCH declares more than one relationship (multi-hop).
    multi_hop: bool,
    /// True iff any relationship is variable-length / non-unit depth.
    variable_depth: bool,
    /// Whether variable classification is authoritative. `true` for a `MATCH`
    /// source (every legitimate WHERE/ORDER BY variable is a declared node or
    /// relationship variable, so an unrecognized one is a typo/unbound
    /// reference and is rejected -- Issue #3622 F15). `false` for non-`MATCH`
    /// sources (vector search), where the leaf-scoping machinery does not run.
    match_source: bool,
}

impl EdgeScope {
    /// Build the scope from a query's source clause. Non-`MATCH` sources (vector
    /// search) carry no relationship variables (empty scope).
    fn from_source(source: &SourceClause) -> Self {
        let SourceClause::Match(patterns) = source else {
            return Self::default();
        };
        let mut rel_vars = HashSet::new();
        let mut node_vars = HashSet::new();
        let mut node_positions: HashMap<String, usize> = HashMap::new();
        let mut earlier_vars = HashSet::new();
        let mut hops = 0;
        let mut rels: Vec<&RelationshipPattern> = Vec::new();
        for pattern in patterns {
            earlier_vars.extend(rel_vars.iter().chain(&node_vars).cloned());
            node_positions.clear();
            hops = 0;
            for el in &pattern.elements {
                match el {
                    PatternElement::Relationship(rel) => {
                        rels.push(rel);
                        hops += 1;
                        if let Some(v) = &rel.variable {
                            rel_vars.insert(v.clone());
                        }
                    }
                    PatternElement::Node(node) => {
                        if let Some(v) = &node.variable {
                            node_vars.insert(v.clone());
                            node_positions.insert(v.clone(), hops);
                        }
                    }
                }
            }
        }
        let multi_hop = rels.len() > 1;
        let variable_depth = rels.iter().any(|r| !is_simple_hop_depth(&r.depth));
        let single_hop_rel = if rels.len() == 1 && is_simple_hop_depth(&rels[0].depth) {
            rels[0].variable.clone()
        } else {
            None
        };
        EdgeScope {
            rel_vars,
            node_vars,
            node_positions,
            earlier_vars,
            hops,
            single_hop_rel,
            multi_hop,
            variable_depth,
            match_source: true,
        }
    }

    /// The index in `ops` of each traversal of the last pattern. The filters
    /// on the node at position `p` run just before traversal `p`, and those on
    /// the last node at the end of `ops`.
    fn hop_indexes(&self, ops: &[QueryOp]) -> Vec<usize> {
        let mut indexes: Vec<usize> = ops
            .iter()
            .enumerate()
            .filter(|(_, op)| {
                matches!(
                    op,
                    QueryOp::TraverseOut { .. }
                        | QueryOp::TraverseIn { .. }
                        | QueryOp::TraverseBoth { .. }
                        | QueryOp::TraverseAnyOf { .. }
                )
            })
            .map(|(index, _)| index)
            .collect();
        // An earlier pattern's traversals come first.
        indexes.split_off(indexes.len().saturating_sub(self.hops))
    }

    /// The hop index at which the `WHERE` condition `expr` can be evaluated:
    /// the position of the one node it names (Issue #3977).
    ///
    /// A relationship variable is bound on the row of its target node, so it
    /// takes the last position. A provenance accessor over a relationship
    /// reads that target node too.
    ///
    /// A row carries one node, so a condition that names nodes at two
    /// positions, or a variable of an earlier comma-separated pattern, is
    /// refused.
    fn position(&self, expr: &PredicateExpr) -> Result<usize> {
        let mut vars = Vec::new();
        collect_predicate_vars(expr, &mut vars);
        let mut found: Option<(&str, usize)> = None;
        for var in vars {
            let position = match self.node_positions.get(var) {
                Some(position) => *position,
                None if self.earlier_vars.contains(var) => {
                    return Err(Error::Query(QueryError::UnsupportedFeature {
                        feature: format!(
                            "WHERE condition on '{var}', which only an earlier comma-separated \
                             MATCH pattern binds; name a variable of the last pattern"
                        ),
                    }));
                }
                None => self.hops,
            };
            match found {
                Some((first, at)) if at != position => {
                    return Err(Error::Query(QueryError::UnsupportedFeature {
                        feature: format!(
                            "one WHERE condition on both '{first}' and '{var}': AQL evaluates \
                             each condition on one node of the pattern. Join conditions on \
                             different nodes with AND, not OR or NOT"
                        ),
                    }));
                }
                _ => found = Some((var, position)),
            }
        }
        Ok(found.map_or(self.hops, |(_, position)| position))
    }

    /// Scope a WHERE leaf `leaf` (built for `var`.`prop`): wrap it in
    /// [`Predicate::EdgeScoped`] when `var` is the single-hop relationship
    /// variable, reject when `var` is a relationship variable in an unsupported
    /// (multi-hop / variable-length) position, leave it unchanged (node-scoped,
    /// prior behavior) for a declared node variable, and reject a genuinely
    /// unknown variable (typo / unbound reference, Issue #3622 F15).
    fn scope_leaf(&self, var: &str, leaf: Predicate) -> Result<Predicate> {
        if self.is_edge_var(var)? {
            Ok(Predicate::EdgeScoped(Box::new(leaf)))
        } else {
            Ok(leaf)
        }
    }

    /// Whether `var` is a relationship variable that must be edge-scoped (a
    /// single, fixed-length hop). Returns `Ok(true)` for the single-hop rel var,
    /// `Ok(false)` for a declared node variable, and `Err` for a relationship
    /// variable in an unsupported position or a genuinely unknown variable
    /// (`ORDER BY` counterpart of [`scope_leaf`]).
    fn is_edge_var(&self, var: &str) -> Result<bool> {
        if self.rel_vars.contains(var) {
            return match self.single_hop_rel.as_deref() {
                Some(v) if v == var => Ok(true),
                _ => Err(self.reject(var)),
            };
        }
        self.check_known_node_var(var)?;
        Ok(false)
    }

    /// Reject a WHERE/ORDER BY reference to a variable that is neither a declared
    /// node nor relationship variable of the pattern (Issue #3622 F15). Known
    /// node variables (including the non-terminal anchor) are left untouched to
    /// preserve prior behavior.
    fn check_known_node_var(&self, var: &str) -> Result<()> {
        if !self.match_source || self.node_vars.contains(var) {
            return Ok(());
        }
        Err(Error::Query(QueryError::SyntaxError {
            message: format!(
                "WHERE/ORDER BY references unknown variable '{var}' that is not bound by the \
                 MATCH pattern"
            ),
        }))
    }

    fn reject(&self, var: &str) -> Error {
        let reason = if self.variable_depth {
            "a variable-length relationship"
        } else if self.multi_hop {
            "a multi-hop pattern"
        } else {
            "this relationship pattern"
        };
        Error::Query(QueryError::UnsupportedFeature {
            feature: format!(
                "predicate/ORDER BY on relationship variable '{var}' within {reason}: \
                 edge-property WHERE/ORDER BY requires a single, fixed-length hop"
            ),
        })
    }
}

/// Split `expr` on `AND` into the conditions that must all be true, in source
/// order.
fn split_conjuncts<'a>(expr: &'a PredicateExpr, out: &mut Vec<&'a PredicateExpr>) {
    match expr {
        PredicateExpr::And(left, right) => {
            split_conjuncts(left, out);
            split_conjuncts(right, out);
        }
        PredicateExpr::Grouped(inner) => split_conjuncts(inner, out),
        _ => out.push(expr),
    }
}

/// Collect the pattern variables that `expr` reads, in source order.
fn collect_predicate_vars<'a>(expr: &'a PredicateExpr, out: &mut Vec<&'a str>) {
    match expr {
        PredicateExpr::Comparison { left, right, .. } => {
            collect_expression_vars(left, out);
            collect_expression_vars(right, out);
        }
        PredicateExpr::Exists(property)
        | PredicateExpr::IsNull(property)
        | PredicateExpr::IsNotNull(property)
        | PredicateExpr::Contains { property, .. }
        | PredicateExpr::StartsWith { property, .. }
        | PredicateExpr::EndsWith { property, .. }
        | PredicateExpr::In { property, .. } => out.push(&property.variable),
        PredicateExpr::ProvenanceIsNull { variable, .. } => out.push(variable),
        PredicateExpr::And(left, right) | PredicateExpr::Or(left, right) => {
            collect_predicate_vars(left, out);
            collect_predicate_vars(right, out);
        }
        PredicateExpr::Not(inner) | PredicateExpr::Grouped(inner) => {
            collect_predicate_vars(inner, out);
        }
    }
}

/// Collect the pattern variables that a comparison operand reads.
fn collect_expression_vars<'a>(expr: &'a Expression, out: &mut Vec<&'a str>) {
    match expr {
        Expression::Property(property) => out.push(&property.variable),
        Expression::Identifier(name) => out.push(name),
        Expression::FunctionCall { args, .. } => {
            for arg in args {
                collect_expression_vars(arg, out);
            }
        }
        Expression::Literal(_) | Expression::Parameter(_) => {}
    }
}

impl AstConverter {
    /// Create a new converter with no parameter bindings.
    ///
    /// Use this when the query has no parameters, or when you'll bind
    /// parameters later using [`bind`](Self::bind).
    ///
    /// # Example
    ///
    /// ```rust
    /// use aletheiadb::query::AstConverter;
    ///
    /// let converter = AstConverter::new();
    /// ```
    pub fn new() -> Self {
        AstConverter {
            parameters: HashMap::new(),
        }
    }

    /// Create a converter with pre-populated parameter bindings.
    ///
    /// This is useful when parameters are collected from an external source
    /// (e.g., HTTP request, configuration file).
    ///
    /// # Example
    ///
    /// ```rust
    /// use aletheiadb::query::{AstConverter, ParameterValue};
    /// use aletheiadb::query::ir::PredicateValue;
    /// use std::collections::HashMap;
    ///
    /// let mut params = HashMap::new();
    /// params.insert("limit".to_string(), ParameterValue::Value(PredicateValue::Int(100)));
    ///
    /// let converter = AstConverter::with_parameters(params);
    /// ```
    pub fn with_parameters(parameters: HashMap<String, ParameterValue>) -> Self {
        AstConverter { parameters }
    }

    /// Bind a parameter value by name.
    ///
    /// Parameters in AQL are referenced with the `$name` syntax. This method
    /// associates a name with a concrete value.
    ///
    /// Returns `&mut Self` for method chaining.
    ///
    /// # Example
    ///
    /// ```rust
    /// use aletheiadb::query::{AstConverter, ParameterValue};
    /// use aletheiadb::core::NodeId;
    /// use std::sync::Arc;
    ///
    /// let mut converter = AstConverter::new();
    /// converter
    ///     .bind("node_id", ParameterValue::NodeId(NodeId::new(1).unwrap()))
    ///     .bind("embedding", ParameterValue::Embedding(Arc::from([0.1f32; 384].as_slice())));
    /// ```
    pub fn bind(&mut self, name: impl Into<String>, value: ParameterValue) -> &mut Self {
        self.parameters.insert(name.into(), value);
        self
    }

    /// Convert an AST to a Query.
    ///
    /// This is the main conversion method. It processes all parts of the AST
    /// and produces a [`Query`] containing a sequence of [`QueryOp`] operations.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - A referenced parameter (`$name`) is not bound
    /// - A parameter has the wrong type for its usage
    /// - A timestamp string cannot be parsed
    /// - The time range in `BETWEEN` is invalid (start > end)
    ///
    /// # Example
    ///
    /// ```rust
    /// use aletheiadb::query::{Parser, AstConverter};
    ///
    /// let ast = Parser::parse("MATCH (n:Person) RETURN n LIMIT 10").unwrap();
    /// let converter = AstConverter::new();
    ///
    /// match converter.convert(&ast) {
    ///     Ok(query) => println!("Query converted successfully"),
    ///     Err(e) => eprintln!("Conversion failed: {}", e),
    /// }
    /// ```
    pub fn convert(&self, ast: &QueryAst) -> Result<Query> {
        // Most queries produce a few operations (Scan, Filter, Return, etc.)
        const INITIAL_OPS_CAPACITY: usize = 8;
        let mut ops = Vec::with_capacity(INITIAL_OPS_CAPACITY);
        let hints = QueryHints::default();

        // 1. Convert temporal clause to context
        let temporal_context = self.convert_temporal(&ast.temporal)?;

        // 1b. Convert the namespace scope clause (Issue #3349, PR2b). `None`
        //     (no clause) stays `None` — namespace-agnostic, exactly as before;
        //     a present clause lowers to a `NamespaceScope` the executor applies.
        let scope = self.convert_namespace_clause(&ast.namespace)?;

        // 2. Convert source clause (MATCH or vector search)
        self.convert_source(&ast.source, &mut ops)?;

        // 2b. Temporal aggregation window (Issue #3363). A self-contained
        //     terminal op: it consumes the matched-entity stream produced above
        //     (scan + inline property filters) and emits per-window aggregate
        //     rows. No further read clauses apply (the parser already rejects
        //     trailing WHERE/ORDER/etc. after a WINDOW ... RETURN).
        if let Some(ref window) = ast.window {
            let spec = self.convert_window_clause(window, &ast.source)?;
            ops.push(QueryOp::TemporalWindowAggregate(spec));
            return Ok(Query {
                ops,
                temporal_context,
                hints,
                // Namespace scope (Issue #3349, PR2b): a self-contained
                // terminal op still honors a `USE / IN NAMESPACE` prefix.
                scope,
                // AQL/Cypher-parsed queries carry no per-call resource-limit
                // override (Issue #3368 is a Rust `QueryBuilder`-only API in
                // v1); the database's configured defaults apply.
                limits: None,
                time_range_error: None,
            });
        }

        // 2c. Temporal join / align (Issue #3379). Also a self-contained
        //     terminal op: it consumes the matched-participant stream and emits
        //     per-alignment-coordinate rows. The parser rejects trailing
        //     read clauses after ALIGN ... RETURN.
        if let Some(ref align) = ast.align {
            let spec = self.convert_align_clause(align, &ast.source)?;
            ops.push(QueryOp::TemporalAlign(spec));
            return Ok(Query {
                ops,
                temporal_context,
                hints,
                // Namespace scope (Issue #3349, PR2b): a self-contained
                // terminal op still honors a `USE / IN NAMESPACE` prefix.
                scope,
                limits: None,
                time_range_error: None,
            });
        }

        // Classify the MATCH pattern's variables so WHERE / ORDER BY leaves on
        // the single-hop relationship variable scope to the traversed edge
        // (Issue #3622). Empty for non-MATCH sources.
        let edge_scope = EdgeScope::from_source(&ast.source);

        // 3. Convert WHERE clause to filter operations
        if let Some(ref where_clause) = ast.where_clause {
            self.convert_where_clause(where_clause, &mut ops, &edge_scope)?;
        }

        // 3b. RANK BY, RETURN and ORDER BY that read a variable other than the
        //     pattern's last node (Issue #4001). Otherwise steps 4 to 6 apply.
        let mut projection = None;
        if !self.convert_named_variables(ast, &mut ops, &edge_scope)? {
            // 4. Convert RANK BY SIMILARITY clause
            if let Some(ref rank) = ast.rank {
                self.convert_rank_clause(rank, &mut ops)?;
            }

            // 5. Convert RETURN clause. Its projection waits for step 8.
            if let Some(ref return_clause) = ast.return_clause {
                projection =
                    self.convert_return_clause_ops(return_clause, &mut ops, &edge_scope)?;
            }

            // 6. Convert ORDER BY clause
            if let Some(ref order_clause) = ast.order {
                self.convert_order_clause(
                    order_clause,
                    ast.return_clause.as_ref(),
                    &mut ops,
                    &edge_scope,
                )?;
            }
        }

        // 7. Convert SKIP and LIMIT
        self.convert_pagination(ast.skip, ast.limit, &mut ops);

        // 8. Project the returned properties. `Project` drops every other
        //    property, so it comes after the sorts that may read them, and
        //    builds only the rows that SKIP and LIMIT keep (Issue #4084).
        ops.extend(projection);

        // 9. Provenance accessor projection (Issue #3354). Emitted LAST so it
        //    never perturbs entity-based ordering or pagination; it attaches the
        //    projected provenance columns (and preserves a bare entity via the
        //    bindings channel) as the final 1:1 step.
        if let Some(ref return_clause) = ast.return_clause
            && let Some(op) = self.build_provenance_projection(return_clause, &ast.source)?
        {
            ops.push(op);
        }

        Ok(Query {
            ops,
            temporal_context,
            hints,
            // Namespace scope (Issue #3349, PR2b): lowered from the optional
            // `USE / IN NAMESPACE` prefix clause; `None` when omitted.
            scope,
            limits: None,
            time_range_error: None,
        })
    }

    /// Detect provenance accessors (`source(x)`/`confidence(x)`/`reason(x)`) in
    /// a `RETURN` clause and build a [`QueryOp::ProjectProvenance`] op
    /// (Issue #3354), or `None` when the clause projects none. A
    /// provenance-named accessor with a malformed argument is a structured error
    /// (never silently dropped), mirroring the `WHERE`-clause accessor
    /// recognition.
    ///
    /// v1 supports only the clean single-entity forms
    /// (`RETURN <entity>, <accessor(s)>` and `RETURN <accessor(s)>` over a single
    /// bound node). Building general property-projection-into-columns is out of
    /// scope, so a `RETURN` that mixes an accessor with a property projection
    /// (`RETURN n.name, source(n)`), or references a variable other than the
    /// single bound MATCH entity (`RETURN a, source(b)`, or an accessor over an
    /// edge/traversal variable), is **rejected** with a structured error rather
    /// than silently dropping the property or resolving the wrong entity.
    fn build_provenance_projection(
        &self,
        return_clause: &ReturnClause,
        source: &SourceClause,
    ) -> Result<Option<QueryOp>> {
        let mut items = Vec::new();
        let mut entity_binding: Option<String> = None;
        // Distinct entity variables referenced across the bare entity and every
        // accessor argument; the supported form references exactly one.
        let mut referenced_vars: BTreeSet<String> = BTreeSet::new();
        let mut has_property_projection = false;
        for item in &return_clause.items {
            match &item.expression {
                // A bare variable returned alongside the accessors is preserved
                // through the bindings channel so it stays observable.
                Expression::Identifier(name) => {
                    if entity_binding.is_none() {
                        entity_binding = Some(name.clone());
                    }
                    referenced_vars.insert(name.clone());
                }
                // A property projection (`n.name`) alongside an accessor is the
                // unsupported mix (rejected below once we know an accessor is
                // present).
                Expression::Property(_) => {
                    has_property_projection = true;
                }
                Expression::FunctionCall { name, args } => {
                    if let Some(field) = provenance_field_name(name) {
                        let var = match args.as_slice() {
                            [Expression::Identifier(v)] => v.clone(),
                            _ => {
                                return Err(Error::Query(QueryError::SyntaxError {
                                    message: format!(
                                        "{}(x) provenance accessor requires exactly one bound \
                                         variable argument",
                                        field.accessor_name()
                                    ),
                                }));
                            }
                        };
                        referenced_vars.insert(var.clone());
                        let output_name = item
                            .alias
                            .clone()
                            .unwrap_or_else(|| format!("{}({})", field.accessor_name(), var));
                        items.push(ProvenanceProjectionItem { output_name, field });
                    }
                }
                _ => {}
            }
        }
        if items.is_empty() {
            return Ok(None);
        }

        // An accessor is projected: enforce the v1 single-entity contract.
        if has_property_projection {
            return Err(Error::Query(QueryError::SyntaxError {
                message: "combining a property projection with a provenance accessor in RETURN \
                          is not supported (v1); return the entity itself \
                          (RETURN n, source(n)) or the accessors alone (RETURN source(n))"
                    .to_string(),
            }));
        }
        // The supported form binds exactly one entity: a single MATCH node with a
        // variable. Every referenced variable (bare entity + accessor args) must
        // be that node. This rejects the multi-variable mismatch
        // (`RETURN a, source(b)`) and edge/traversal-variable accessors, which the
        // single-entity positional pipeline would otherwise resolve against the
        // wrong (or a nonexistent) entity.
        let sole_entity = Self::sole_match_node_var(source);
        let matches_sole = match &sole_entity {
            Some(v) => referenced_vars.len() == 1 && referenced_vars.contains(v),
            None => false,
        };
        if !matches_sole {
            return Err(Error::Query(QueryError::SyntaxError {
                message: "provenance projection in RETURN is supported only for a single bound \
                          entity whose accessor variable matches the returned node \
                          (RETURN n, source(n)); projecting an accessor over a different \
                          variable, an edge/traversal variable, or a multi-entity match is not \
                          supported (v1)"
                    .to_string(),
            }));
        }

        Ok(Some(QueryOp::ProjectProvenance(ProvenanceProjection {
            entity_binding,
            items,
        })))
    }

    /// The variable of the single bound node when `source` is a `MATCH` of
    /// exactly one node pattern with a variable and no relationships; `None`
    /// otherwise (a traversal, multiple patterns, an unnamed node, or a
    /// vector/similarity source). This is the one entity the single-entity
    /// positional pipeline can correctly attribute a provenance accessor to.
    fn sole_match_node_var(source: &SourceClause) -> Option<String> {
        let SourceClause::Match(patterns) = source else {
            return None;
        };
        let [pattern] = patterns.as_slice() else {
            return None;
        };
        let [PatternElement::Node(node)] = pattern.elements.as_slice() else {
            return None;
        };
        node.variable.clone()
    }

    /// Validate and lower a raw AST [`AlignClause`] into a resolved
    /// [`TemporalAlignSpec`] (Issue #3379).
    ///
    /// v1 supports a single MATCH pattern that is either one bound node, or a
    /// single-hop `(a)-[:R]->(b)` traversal (both directions). All caller-fault
    /// failures are structured [`QueryError`]s (unsupported pattern, unknown
    /// return/driver variable, unparseable/empty range).
    fn convert_align_clause(
        &self,
        align: &AlignClause,
        source: &SourceClause,
    ) -> Result<TemporalAlignSpec> {
        // Build the participant plan from the (supported) pattern shape.
        let mut participants = Self::align_participants(source)?;
        let index_of =
            |var: &str| -> Option<usize> { participants.iter().position(|p| p.var == var) };

        // Resolve range boundaries (reusing the RFC 3339 / micros boundary
        // parser) and validate the range is non-empty.
        let range_start_micros = self.window_timestamp_micros(&align.range_start)?;
        let range_end_micros = self.window_timestamp_micros(&align.range_end)?;
        if range_end_micros <= range_start_micros {
            return Err(Error::Query(QueryError::InvalidParameter {
                parameter: "temporal join range".to_string(),
                reason: "the valid-time range end must be strictly after the start".to_string(),
            }));
        }

        let as_of_system_time = match &align.as_of_system_time {
            Some(ts) => Timestamp::from(self.window_timestamp_micros(ts)?),
            None => time::now(),
        };

        // Resolve mode + driver.
        let (mode, driver_index) = match align.mode {
            AstAlignMode::Events => {
                let driver = align.driver.as_deref().ok_or_else(|| {
                    Error::Query(QueryError::InvalidParameter {
                        parameter: "align driver".to_string(),
                        reason: "event-aligned ALIGN requires DRIVER <var>".to_string(),
                    })
                })?;
                let idx = index_of(driver).ok_or_else(|| {
                    Error::Query(QueryError::InvalidParameter {
                        parameter: "align driver".to_string(),
                        reason: format!(
                            "driver variable '{driver}' is not a bound participant in the pattern"
                        ),
                    })
                })?;
                (JoinAlignMode::Events, idx)
            }
            AstAlignMode::Overlap => (JoinAlignMode::Overlap, 0),
        };

        // Resolve the RETURN items against the participants.
        if align.items.is_empty() {
            return Err(Error::Query(QueryError::InvalidParameter {
                parameter: "align return".to_string(),
                reason: "ALIGN requires at least one RETURN item".to_string(),
            }));
        }
        let output_items = align
            .items
            .iter()
            .map(|item| {
                let participant_index = index_of(&item.var).ok_or_else(|| {
                    Error::Query(QueryError::InvalidParameter {
                        parameter: "align return".to_string(),
                        reason: format!(
                            "RETURN references variable '{}' but it is not a bound participant \
                             in the pattern",
                            item.var
                        ),
                    })
                })?;
                let output_name = item.alias.clone().unwrap_or_else(|| match &item.key {
                    Some(key) => format!("{}.{}", item.var, key),
                    None => item.var.clone(),
                });
                Ok(AlignOutputItem {
                    participant_index,
                    key: item.key.clone(),
                    output_name,
                })
            })
            .collect::<Result<Vec<_>>>()?;

        // The event-aligned driver must be **present at its own event** by
        // definition, so it is ungated by construction: if the user names the
        // FAR node of a traversal as DRIVER, the connecting edge would
        // otherwise gate the driver and null the driver's OWN column at a
        // change-point where the edge is not valid — contradicting the
        // invariant (Issue #3379 review finding). Removing the driver's gate
        // makes its events fire with the driver present regardless of the
        // connecting edge's validity. (Done after `index_of` is no longer
        // borrowed.)
        if mode == JoinAlignMode::Events {
            participants[driver_index].edge_gate_path_index = None;
        }

        Ok(TemporalAlignSpec {
            mode,
            driver_index,
            range_start_micros,
            range_end_micros,
            as_of_system_time,
            participants,
            output_items,
        })
    }

    /// Build the participant extraction plan from a MATCH source, enforcing the
    /// v1 supported pattern shapes (one bound node, or a single-hop traversal).
    fn align_participants(source: &SourceClause) -> Result<Vec<AlignParticipant>> {
        let unsupported = || {
            Error::Query(QueryError::UnsupportedFeature {
                feature: "temporal joins require a single MATCH pattern that is either one bound \
                          node (e.g. MATCH (v:Label)) or a single-hop traversal (e.g. \
                          MATCH (a)-[:R]->(b)); multi-hop, variable-length, and comma-separated \
                          patterns are not supported (v1)"
                    .to_string(),
            })
        };

        let SourceClause::Match(patterns) = source else {
            return Err(unsupported());
        };
        let [pattern] = patterns.as_slice() else {
            return Err(unsupported());
        };

        // Collect nodes (in order) and reject variable-length relationships.
        let mut nodes: Vec<&NodePattern> = Vec::new();
        let mut rel_count = 0usize;
        for element in &pattern.elements {
            match element {
                PatternElement::Node(node) => nodes.push(node),
                PatternElement::Relationship(rel) => {
                    if rel.depth.is_some() {
                        return Err(unsupported());
                    }
                    rel_count += 1;
                }
            }
        }

        // v1: exactly one node (no rel) or exactly two nodes (one rel).
        match (nodes.len(), rel_count) {
            (1, 0) => {}
            (2, 1) => {}
            _ => return Err(unsupported()),
        }

        let num_nodes = nodes.len();
        let mut participants = Vec::with_capacity(num_nodes);
        for (k, node) in nodes.iter().enumerate() {
            let var = node.variable.clone().ok_or_else(|| {
                Error::Query(QueryError::InvalidParameter {
                    parameter: "align pattern".to_string(),
                    reason: "every node in a temporal-join pattern must be named \
                             (e.g. (a)-[:R]->(b))"
                        .to_string(),
                })
            })?;
            // The last node of the traversal is the row's primary entity; earlier
            // nodes live at even path indices (node position k -> path[2k]).
            let node_source = if k + 1 == num_nodes {
                AlignNodeSource::Entity
            } else {
                AlignNodeSource::PathIndex(2 * k)
            };
            // A non-anchor node is reached via the relationship immediately
            // before it (path[2k-1]); its validity gates the participant.
            let edge_gate_path_index = if k == 0 { None } else { Some(2 * k - 1) };
            participants.push(AlignParticipant {
                var,
                node_source,
                edge_gate_path_index,
            });
        }
        Ok(participants)
    }

    /// Validate and lower a raw AST [`WindowClause`] into a resolved
    /// [`TemporalWindowSpec`] (Issue #3363).
    ///
    /// All caller-fault failures are structured [`QueryError`]s (the MCP `query`
    /// tool renders them as `invalid_params` / `unsupported_construct`), never a
    /// panic or silent success: an unknown unit or function, a non-positive
    /// window size, an empty/backwards range, an unparseable boundary, or an
    /// aggregate argument referencing a variable other than the single matched
    /// node.
    fn convert_window_clause(
        &self,
        window: &WindowClause,
        source: &SourceClause,
    ) -> Result<TemporalWindowSpec> {
        // The windowed entity must be the single bound MATCH node (v1: nodes
        // only; edge-history windows are a documented follow-up).
        let match_var = Self::sole_match_node_var(source).ok_or_else(|| {
            Error::Query(QueryError::UnsupportedFeature {
                feature: "temporal aggregation windows require a single bound node pattern \
                          (e.g. MATCH (v:Label) WINDOW ...); windowing edges, traversals, or \
                          multi-pattern matches is not supported (v1)"
                    .to_string(),
            })
        })?;

        // Window size must be a positive integer that fits a u32 multiplier.
        let count = u32::try_from(window.count)
            .ok()
            .filter(|c| *c > 0)
            .ok_or_else(|| {
                Error::Query(QueryError::InvalidParameter {
                    parameter: "window size".to_string(),
                    reason: format!(
                        "window size must be a positive integer, got {}",
                        window.count
                    ),
                })
            })?;

        let unit = WindowUnit::parse(&window.unit).ok_or_else(|| {
            Error::Query(QueryError::InvalidParameter {
                parameter: "window unit".to_string(),
                reason: format!(
                    "unknown window unit '{}' (expected minute/hour/day/week/month/quarter/year)",
                    window.unit
                ),
            })
        })?;
        let granularity = WindowGranularity { count, unit };

        let range_start_micros = self.window_timestamp_micros(&window.range_start)?;
        let range_end_micros = self.window_timestamp_micros(&window.range_end)?;

        // Validate the range/granularity now (empty range, too many windows)
        // so a malformed spec fails at convert time with a structured error.
        let windows =
            temporal_window::generate_windows(range_start_micros, range_end_micros, granularity)
                .map_err(Self::window_error_to_query_error)?;

        let as_of_system_time = match &window.as_of_system_time {
            Some(ts) => Timestamp::from(self.window_timestamp_micros(ts)?),
            None => time::now(),
        };

        let aggregates = window
            .aggregates
            .iter()
            .map(|item| self.convert_window_agg_item(item, &match_var))
            .collect::<Result<Vec<_>>>()?;

        // The executor allocates one accumulator per (window x aggregate)
        // before it reads any stored data, so the number of aggregates is as
        // much a resource dimension as the number of windows. `MAX_WINDOWS`
        // caps the windows alone; cap their product so a short query naming
        // many aggregates over a wide range cannot ask for unbounded memory
        // regardless of what is stored (the accumulator grid stays within the
        // same envelope as a single aggregate over the full window cap).
        let cells = windows.len().saturating_mul(aggregates.len());
        if cells > temporal_window::MAX_WINDOWS {
            return Err(Error::Query(QueryError::InvalidParameter {
                parameter: "temporal window".to_string(),
                reason: format!(
                    "the window granularity, range and {} aggregate(s) would allocate {cells} \
                     window accumulators, exceeding the limit of {}; narrow the range, coarsen \
                     the granularity, or return fewer aggregates",
                    aggregates.len(),
                    temporal_window::MAX_WINDOWS
                ),
            }));
        }

        Ok(TemporalWindowSpec {
            granularity,
            range_start_micros,
            range_end_micros,
            as_of_system_time,
            aggregates,
        })
    }

    /// Resolve a window boundary [`TimestampLiteral`] to microseconds since
    /// epoch, accepting RFC 3339 / ISO-8601 strings as well as the existing
    /// integer/microsecond forms.
    fn window_timestamp_micros(&self, ts: &TimestampLiteral) -> Result<i64> {
        match ts {
            TimestampLiteral::Integer(micros) => Ok(*micros),
            TimestampLiteral::String(s) => {
                temporal_window::parse_boundary_micros(s).map_err(Self::window_error_to_query_error)
            }
        }
    }

    /// Validate one window aggregate item, resolving its function and argument
    /// and rejecting incompatible combinations with structured errors.
    fn convert_window_agg_item(
        &self,
        item: &WindowReturnItem,
        match_var: &str,
    ) -> Result<WindowAggregateSpec> {
        use crate::query::ast::WindowAggArg as AstArg;
        use crate::query::ir::WindowAggArg as IrArg;

        let func = match item.func.to_ascii_uppercase().as_str() {
            "COUNT" => WindowAggFunc::Count,
            "SUM" => WindowAggFunc::Sum,
            "AVG" => WindowAggFunc::Avg,
            "MIN" => WindowAggFunc::Min,
            "MAX" => WindowAggFunc::Max,
            "CHANGES" => WindowAggFunc::Changes,
            other => {
                return Err(Error::Query(QueryError::UnsupportedFeature {
                    feature: format!(
                        "temporal window aggregate function '{other}' (supported: \
                         COUNT, SUM, AVG, MIN, MAX, CHANGES)"
                    ),
                }));
            }
        };

        // Any variable named in the argument must be the single matched node.
        let referenced_var = match &item.arg {
            AstArg::Star => None,
            AstArg::Entity { var } | AstArg::Property { var, .. } => Some(var.as_str()),
        };
        if let Some(var) = referenced_var
            && var != match_var
        {
            return Err(Error::Query(QueryError::InvalidParameter {
                parameter: "window aggregate argument".to_string(),
                reason: format!(
                    "aggregate references variable '{var}' but the matched entity is \
                     '{match_var}'"
                ),
            }));
        }

        // Resolve the IR argument, enforcing per-function argument shapes.
        let ir_arg = match (func, &item.arg) {
            // Value aggregates require a numeric property argument.
            (
                WindowAggFunc::Sum | WindowAggFunc::Avg | WindowAggFunc::Min | WindowAggFunc::Max,
                AstArg::Property { key, .. },
            ) => IrArg::Property(key.clone()),
            (
                WindowAggFunc::Sum | WindowAggFunc::Avg | WindowAggFunc::Min | WindowAggFunc::Max,
                _,
            ) => {
                return Err(Error::Query(QueryError::InvalidParameter {
                    parameter: "window aggregate argument".to_string(),
                    reason: format!(
                        "{} requires a property argument (e.g. {}({}.price))",
                        item.func.to_ascii_uppercase(),
                        item.func.to_ascii_uppercase(),
                        match_var
                    ),
                }));
            }
            // COUNT(*) / COUNT(v) count entities present; COUNT(v.prop) counts
            // defined samples.
            (WindowAggFunc::Count, AstArg::Property { key, .. }) => IrArg::Property(key.clone()),
            (WindowAggFunc::Count, _) => IrArg::Star,
            // CHANGES(*) / CHANGES(v) count entity versions; CHANGES(v.prop)
            // counts genuine property changes.
            (WindowAggFunc::Changes, AstArg::Property { key, .. }) => IrArg::Property(key.clone()),
            (WindowAggFunc::Changes, _) => IrArg::Star,
        };

        let output_name = item
            .alias
            .clone()
            .unwrap_or_else(|| Self::default_window_output_name(&item.func, &item.arg));

        Ok(WindowAggregateSpec {
            func,
            arg: ir_arg,
            output_name,
        })
    }

    /// Default output column name for an unaliased window aggregate, e.g.
    /// `avg(v.price)` or `count(*)`.
    fn default_window_output_name(func: &str, arg: &crate::query::ast::WindowAggArg) -> String {
        use crate::query::ast::WindowAggArg as AstArg;
        let f = func.to_ascii_lowercase();
        match arg {
            AstArg::Star => format!("{f}(*)"),
            AstArg::Entity { var } => format!("{f}({var})"),
            AstArg::Property { var, key } => format!("{f}({var}.{key})"),
        }
    }

    /// Map a [`WindowError`] to the structured [`QueryError`] the MCP surface
    /// renders (`invalid_params`).
    fn window_error_to_query_error(err: WindowError) -> Error {
        let reason = match err {
            WindowError::ZeroCount => "window size must be positive".to_string(),
            WindowError::EmptyRange => {
                "the valid-time range end must be strictly after the start".to_string()
            }
            WindowError::TooManyWindows(n) => format!(
                "the window granularity and range would generate {n} windows, exceeding the \
                 limit of {}",
                temporal_window::MAX_WINDOWS
            ),
            WindowError::BadTimestamp(s) => format!(
                "could not parse timestamp '{s}' (expected RFC 3339 / ISO-8601 or microseconds \
                 since epoch)"
            ),
            WindowError::CalendarOverflow => {
                "the window range overflowed the representable timestamp range".to_string()
            }
        };
        Error::Query(QueryError::InvalidParameter {
            parameter: "temporal window".to_string(),
            reason,
        })
    }

    /// Convert the `WHERE` clause, putting each condition where its node is
    /// the row's entity (Issue #3977).
    ///
    /// The clause is split on `AND`. The conditions on one node become one
    /// `Filter`, inserted after the hop that binds the node: after the scan
    /// for the first node, before any edge is followed.
    ///
    /// `ops` must end with the ops of the last pattern, as `convert_source`
    /// leaves it.
    fn convert_where_clause(
        &self,
        where_clause: &super::ast::WhereClause,
        ops: &mut Vec<QueryOp>,
        scope: &EdgeScope,
    ) -> Result<()> {
        if scope.hops == 0 && scope.earlier_vars.is_empty() {
            let predicate = self.convert_predicate(&where_clause.predicate, scope)?;
            ops.push(QueryOp::Filter(predicate));
            return Ok(());
        }

        let mut conjuncts = Vec::new();
        split_conjuncts(&where_clause.predicate, &mut conjuncts);
        let mut by_position: BTreeMap<usize, Predicate> = BTreeMap::new();
        for conjunct in conjuncts {
            let predicate = self.convert_predicate(conjunct, scope)?;
            let position = scope.position(conjunct)?;
            let merged = match by_position.remove(&position) {
                Some(earlier) => earlier.and(predicate),
                None => predicate,
            };
            by_position.insert(position, merged);
        }

        // Last position first, so an insert does not move a later target.
        let hop_indexes = scope.hop_indexes(ops);
        for (position, predicate) in by_position.into_iter().rev() {
            let index = hop_indexes.get(position).copied().unwrap_or(ops.len());
            ops.insert(index, QueryOp::Filter(predicate));
        }
        Ok(())
    }

    fn convert_rank_clause(
        &self,
        rank: &super::ast::RankClause,
        ops: &mut Vec<QueryOp>,
    ) -> Result<()> {
        let embedding = self.resolve_embedding(&rank.embedding)?;
        let metric = rank.metric.map(super::metric::rank_metric).transpose()?;
        ops.push(QueryOp::RankBySimilarity {
            embedding,
            top_k: rank.top_k,
            property_key: None,
            metric,
            threshold: None,
            score_alias: None,
        });
        Ok(())
    }

    /// Lower `COUNT` and `DISTINCT` into `ops`, and return the property
    /// projection for the caller to emit after `ORDER BY`, `SKIP` and `LIMIT`.
    ///
    /// `Distinct` compares the returned entities, not the projected values, so
    /// each row it keeps still has one value for every sort key.
    fn convert_return_clause_ops(
        &self,
        return_clause: &ReturnClause,
        ops: &mut Vec<QueryOp>,
        scope: &EdgeScope,
    ) -> Result<Option<QueryOp>> {
        if let Some(count) = Self::convert_count(return_clause, scope)? {
            ops.push(count);
            if return_clause.distinct {
                ops.push(QueryOp::Distinct);
            }
            return Ok(None);
        }
        if return_clause.distinct {
            ops.push(QueryOp::Distinct);
        }
        let projection = self.convert_return(return_clause)?;
        Ok((!projection.is_empty()).then_some(QueryOp::Project(projection)))
    }

    /// Lower `RETURN COUNT(...)` to one `count` row, as
    /// `docs/query-language-design.md` specifies.
    ///
    /// - `COUNT(*)` and `COUNT(v)` count the matched rows: `QueryOp::Count`.
    ///   AQL has no optional match, so a bound variable is never null and
    ///   `COUNT(v)` is the row count.
    /// - `COUNT(v.key)` counts the rows whose node stores a non-null `key`:
    ///   a global `QueryOp::Aggregate`, also named `count`.
    ///
    /// The parser builds the call only as the sole `RETURN` item. Before this,
    /// `convert_return` dropped the call and the query returned every matched
    /// row. Any other argument, a variable the pattern does not declare, and
    /// a relationship property are refused rather than answered.
    fn convert_count(return_clause: &ReturnClause, scope: &EdgeScope) -> Result<Option<QueryOp>> {
        let [item] = return_clause.items.as_slice() else {
            return Ok(None);
        };
        let Expression::FunctionCall { name, args } = &item.expression else {
            return Ok(None);
        };
        if name != "COUNT" {
            return Ok(None);
        }
        match args.as_slice() {
            [Expression::Identifier(var)] => {
                if var != "*" {
                    scope.is_edge_var(var)?;
                }
                Ok(Some(QueryOp::Count))
            }
            [Expression::Property(prop)] => {
                if scope.is_edge_var(&prop.variable)? {
                    return Err(Error::Query(QueryError::UnsupportedFeature {
                        feature: format!(
                            "COUNT({}.{}) over a relationship property; count rows with \
                             COUNT(*) and filter the edge property in WHERE",
                            prop.variable, prop.property
                        ),
                    }));
                }
                Ok(Some(QueryOp::Aggregate {
                    group_keys: Vec::new(),
                    aggregates: vec![AggregateSpec {
                        func: AggregateFunc::Count,
                        arg: AggregateArg::Property(prop.property.clone()),
                        distinct: false,
                        alias: "count".to_string(),
                    }],
                }))
            }
            _ => Err(Error::Query(QueryError::SyntaxError {
                message: "COUNT takes *, a variable, or a property access (COUNT(n.key))"
                    .to_string(),
            })),
        }
    }

    fn convert_pagination(
        &self,
        skip: Option<usize>,
        limit: Option<usize>,
        ops: &mut Vec<QueryOp>,
    ) {
        if let Some(skip) = skip {
            ops.push(QueryOp::Skip(skip));
        }
        if let Some(limit) = limit {
            ops.push(QueryOp::Limit(limit));
        }
    }

    /// Convert temporal clause to TemporalContext.
    fn convert_temporal(
        &self,
        temporal: &Option<TemporalClause>,
    ) -> Result<Option<TemporalContext>> {
        match temporal {
            None => Ok(None),
            Some(TemporalClause::AsOf {
                valid_time,
                transaction_time,
            }) => {
                let vt = self.convert_timestamp(valid_time)?;
                let tt = match transaction_time {
                    Some(t) => self.convert_timestamp(t)?,
                    None => time::now(),
                };
                Ok(Some(TemporalContext::as_of(vt, tt)))
            }
            Some(TemporalClause::Between { start, end }) => {
                let start_ts = self.convert_timestamp(start)?;
                let end_ts = self.convert_timestamp(end)?;
                let range = TimeRange::new(start_ts, end_ts).map_err(|e| {
                    Error::Query(QueryError::InvalidParameter {
                        parameter: "time_range".to_string(),
                        reason: format!("Invalid time range: {e}"),
                    })
                })?;
                Ok(Some(TemporalContext::valid_time_between(range)))
            }
        }
    }

    /// Lower an optional AQL namespace scope clause (`USE / IN NAMESPACE ...`)
    /// to a [`NamespaceScope`] on the query IR (Issue #3349, PR2b).
    ///
    /// `None` (no clause) stays `None` — namespace-agnostic, byte-identical to
    /// prior behavior; `execute_query` treats it exactly as today. When the
    /// clause is present it maps to the same [`NamespaceScope`] the MCP tools /
    /// the Rust `QueryBuilder` produce, so it flows through the executor scope
    /// PR2/PR3d already built (source-leaf filter + traversal boundary + ranked
    /// filter).
    ///
    /// Namespace **name** validation (charset / length / reserved-prefix /
    /// the reserved `all` selector) is delegated to
    /// [`Namespace::new`](crate::core::namespace::Namespace::new), so a malformed
    /// name surfaces as a structured `INVALID_ARGUMENT` — identical to the MCP
    /// `namespace` param — never a silent unscoped result. A single bare `all`
    /// name is treated as the no-filter selector (mirroring the MCP `"all"`
    /// string), the same meaning as `USE ALL NAMESPACES`.
    ///
    /// # Errors
    ///
    /// - [`Error::Namespace`] with `InvalidName` for a malformed name (or an
    ///   empty union — already rejected by the parser, guarded here too).
    fn convert_namespace_clause(
        &self,
        clause: &Option<crate::query::ast::NamespaceClause>,
    ) -> Result<Option<crate::core::namespace::NamespaceScope>> {
        use crate::core::namespace::{Namespace, NamespaceScope};
        use crate::query::ast::NamespaceClause;

        let Some(clause) = clause else {
            return Ok(None);
        };
        let scope = match clause {
            NamespaceClause::All => NamespaceScope::All,
            // A lone `all` name is the no-filter selector, mirroring the MCP
            // `namespace: "all"` string (exact match, like `parse_opt_scope`).
            NamespaceClause::Names(names) if names.len() == 1 && names[0] == "all" => {
                NamespaceScope::All
            }
            NamespaceClause::Names(names) => {
                let mut namespaces = Vec::with_capacity(names.len());
                for name in names {
                    namespaces.push(Namespace::new(name.as_str()).map_err(Error::Namespace)?);
                }
                if namespaces.len() == 1 {
                    NamespaceScope::Single(namespaces.into_iter().next().expect("len == 1"))
                } else {
                    // Empty is unreachable (the parser requires >= 1 name), but
                    // `list` still guards it as `INVALID_ARGUMENT`.
                    NamespaceScope::list(namespaces).map_err(Error::Namespace)?
                }
            }
        };
        Ok(Some(scope))
    }

    /// Convert a timestamp literal to a Timestamp.
    ///
    /// Accepts microseconds since the Unix epoch (integer or digit string),
    /// RFC 3339 / ISO 8601 (`2024-01-15T10:00:00Z`), or a bare date (UTC).
    fn convert_timestamp(&self, ts: &TimestampLiteral) -> Result<Timestamp> {
        match ts {
            TimestampLiteral::Integer(micros) => Ok(Timestamp::from(*micros)),
            TimestampLiteral::String(s) => temporal_window::parse_boundary_micros(s)
                .map(Timestamp::from)
                .map_err(|_| {
                    Error::Query(QueryError::InvalidParameter {
                        parameter: "timestamp".to_string(),
                        reason: format!(
                            "Invalid timestamp '{s}'. Expected ISO 8601 (e.g. \
                             '2024-01-15T10:00:00Z') or microseconds since epoch."
                        ),
                    })
                }),
        }
    }

    /// Convert source clause to query operations.
    fn convert_source(&self, source: &SourceClause, ops: &mut Vec<QueryOp>) -> Result<()> {
        match source {
            SourceClause::Match(patterns) => {
                self.convert_patterns(patterns, ops)?;
            }
            SourceClause::VectorSearch {
                embedding,
                metric,
                limit,
            } => {
                let emb = self.resolve_embedding(embedding)?;
                ops.push(QueryOp::VectorSearch {
                    embedding: emb,
                    k: *limit,
                    metric: *metric,
                    property_key: None,
                });
            }
            SourceClause::FindSimilar { node_ref, limit } => {
                let node_id = self.resolve_node_ref(node_ref)?;
                ops.push(QueryOp::SimilarTo {
                    source_node: node_id,
                    k: *limit,
                    property_key: None,
                    label_filter: None,
                });
            }
        }
        Ok(())
    }

    /// Convert MATCH patterns to query operations.
    fn convert_patterns(&self, patterns: &[Pattern], ops: &mut Vec<QueryOp>) -> Result<()> {
        for pattern in patterns {
            self.convert_pattern(pattern, ops)?;
        }
        Ok(())
    }

    /// Convert a single pattern to query operations.
    ///
    /// The first node becomes the source, and each relationship one traversal.
    /// The label and inline properties of a node become filters right after
    /// the op that binds the node.
    fn convert_pattern(&self, pattern: &Pattern, ops: &mut Vec<QueryOp>) -> Result<()> {
        let mut is_first = true;

        for element in &pattern.elements {
            match element {
                PatternElement::Node(node) if is_first => {
                    self.convert_first_node(node, ops)?;
                    is_first = false;
                }
                PatternElement::Node(node) => {
                    if let Some(label) = &node.label {
                        ops.push(QueryOp::FilterLabel(label.clone()));
                    }
                    self.convert_inline_properties(node, ops)?;
                }
                PatternElement::Relationship(rel) => {
                    self.convert_relationship_pattern(rel, ops)?;
                }
            }
        }
        Ok(())
    }

    /// Convert the first node of a pattern to the source of the pipeline: a
    /// lookup when an inline `id` names the node, else a scan.
    fn convert_first_node(&self, node: &NodePattern, ops: &mut Vec<QueryOp>) -> Result<()> {
        let inline_id = node
            .properties
            .iter()
            .flatten()
            .find(|(key, _)| *key == INLINE_ID_KEY);

        if let Some((_, value)) = inline_id {
            ops.push(QueryOp::StartNode(self.inline_node_id(value)?));
            // The lookup ignores the label (e.g. MATCH (n:Secret {id: 1})).
            if let Some(label) = &node.label {
                ops.push(QueryOp::FilterLabel(label.clone()));
            }
        } else {
            ops.push(QueryOp::ScanNodes {
                label: node.label.clone(),
            });
        }

        for (key, value) in node.properties.iter().flatten() {
            if key != INLINE_ID_KEY {
                ops.push(self.inline_property_filter(key, value)?);
            }
        }
        Ok(())
    }

    /// Emit the filters for the inline properties of a node that a traversal
    /// reached. As on the first node, `id` is the node id.
    fn convert_inline_properties(&self, node: &NodePattern, ops: &mut Vec<QueryOp>) -> Result<()> {
        for (key, value) in node.properties.iter().flatten() {
            ops.push(if key == INLINE_ID_KEY {
                QueryOp::Filter(Predicate::HasNodeId(self.inline_node_id(value)?))
            } else {
                self.inline_property_filter(key, value)?
            });
        }
        Ok(())
    }

    /// The filter for one inline property, `{key: value}`.
    fn inline_property_filter(&self, key: &str, value: &PropertyValue) -> Result<QueryOp> {
        Ok(QueryOp::Filter(Predicate::Eq {
            key: key.to_string(),
            value: self.convert_property_value(value)?,
        }))
    }

    /// The node id that an inline `{id: value}` names: an integer, or a
    /// parameter bound to a node id or an integer. Anything else is refused,
    /// because ignoring it would match every node.
    fn inline_node_id(&self, value: &PropertyValue) -> Result<NodeId> {
        let value = match value {
            PropertyValue::Parameter(name) => {
                if let Some(ParameterValue::NodeId(id)) = self.parameters.get(name) {
                    return Ok(*id);
                }
                self.resolve_value_param(name)?
            }
            literal => self.convert_property_value(literal)?,
        };
        match value {
            PredicateValue::Int(id) => Ok(NodeId::new(id as u64)?),
            other => Err(Error::Query(QueryError::InvalidParameter {
                parameter: INLINE_ID_KEY.to_string(),
                reason: format!("an inline 'id' is a node id, an integer, but got {other:?}"),
            })),
        }
    }

    /// Convert a relationship pattern to traversal operations.
    fn convert_relationship_pattern(
        &self,
        rel: &RelationshipPattern,
        ops: &mut Vec<QueryOp>,
    ) -> Result<()> {
        let depth = self.convert_depth_spec(&rel.depth);
        let label = rel.rel_type.clone();

        match rel.direction {
            RelationshipDirection::Outgoing => {
                ops.push(QueryOp::TraverseOut { label, depth });
            }
            RelationshipDirection::Incoming => {
                ops.push(QueryOp::TraverseIn { label, depth });
            }
            RelationshipDirection::Both => {
                ops.push(QueryOp::TraverseBoth { label, depth });
            }
        }

        Ok(())
    }

    /// Convert depth specification from AST to IR.
    fn convert_depth_spec(&self, depth: &Option<DepthSpec>) -> TraversalDepth {
        match depth {
            None => TraversalDepth::Exact(1),
            Some(DepthSpec::Exact(n)) => TraversalDepth::Exact(*n),
            Some(DepthSpec::Max(n)) => TraversalDepth::Max(*n),
            Some(DepthSpec::Range { min, max }) => TraversalDepth::Range {
                min: *min,
                max: *max,
            },
            Some(DepthSpec::Variable) => TraversalDepth::Variable,
        }
    }

    /// Convert a predicate expression to IR Predicate.
    ///
    /// `scope` classifies the pattern's variables so a leaf on the single-hop
    /// relationship variable scopes to the traversed edge (Issue #3622); node /
    /// unknown variable leaves are unchanged.
    fn convert_predicate(&self, expr: &PredicateExpr, scope: &EdgeScope) -> Result<Predicate> {
        match expr {
            PredicateExpr::Comparison { left, op, right } => {
                self.convert_comparison(left, *op, right, scope)
            }
            PredicateExpr::Exists(prop) => {
                scope.scope_leaf(&prop.variable, Predicate::Exists(prop.property.clone()))
            }
            // A property is null when it is absent or stored as null.
            PredicateExpr::IsNull(prop) => scope.scope_leaf(
                &prop.variable,
                Predicate::Or(vec![
                    Predicate::NotExists(prop.property.clone()),
                    Predicate::Eq {
                        key: prop.property.clone(),
                        value: PredicateValue::Null,
                    },
                ]),
            ),
            PredicateExpr::IsNotNull(prop) => scope.scope_leaf(
                &prop.variable,
                Predicate::And(vec![
                    Predicate::Exists(prop.property.clone()),
                    Predicate::Ne {
                        key: prop.property.clone(),
                        value: PredicateValue::Null,
                    },
                ]),
            ),
            PredicateExpr::ProvenanceIsNull { negated, .. } => {
                Ok(Predicate::Provenance(ProvenancePredicate::IsNull {
                    negated: *negated,
                }))
            }
            PredicateExpr::Contains { .. }
            | PredicateExpr::StartsWith { .. }
            | PredicateExpr::EndsWith { .. } => self.convert_string_predicate(expr, scope),
            PredicateExpr::In { property, values } => {
                self.convert_in_predicate(property, values, scope)
            }
            PredicateExpr::And(_, _) | PredicateExpr::Or(_, _) | PredicateExpr::Not(_) => {
                self.convert_logic_predicate(expr, scope)
            }
            PredicateExpr::Grouped(inner) => self.convert_predicate(inner, scope),
        }
    }

    /// Convert logic predicates (AND, OR, NOT).
    fn convert_logic_predicate(
        &self,
        expr: &PredicateExpr,
        scope: &EdgeScope,
    ) -> Result<Predicate> {
        match expr {
            PredicateExpr::And(left, right) => {
                let l = self.convert_predicate(left, scope)?;
                let r = self.convert_predicate(right, scope)?;
                Ok(l.and(r))
            }
            PredicateExpr::Or(left, right) => {
                let l = self.convert_predicate(left, scope)?;
                let r = self.convert_predicate(right, scope)?;
                Ok(l.or(r))
            }
            PredicateExpr::Not(inner) => {
                let p = self.convert_predicate(inner, scope)?;
                Ok(!p)
            }
            _ => unreachable!("convert_logic_predicate called on non-logic expr"),
        }
    }

    /// Convert string predicates (CONTAINS, STARTS WITH, ENDS WITH).
    fn convert_string_predicate(
        &self,
        expr: &PredicateExpr,
        scope: &EdgeScope,
    ) -> Result<Predicate> {
        match expr {
            PredicateExpr::Contains {
                property,
                substring,
            } => scope.scope_leaf(
                &property.variable,
                Predicate::Contains {
                    key: property.property.clone(),
                    substring: substring.clone(),
                },
            ),
            PredicateExpr::StartsWith { property, prefix } => scope.scope_leaf(
                &property.variable,
                Predicate::StartsWith {
                    key: property.property.clone(),
                    prefix: prefix.clone(),
                },
            ),
            PredicateExpr::EndsWith { property, suffix } => scope.scope_leaf(
                &property.variable,
                Predicate::EndsWith {
                    key: property.property.clone(),
                    suffix: suffix.clone(),
                },
            ),
            _ => unreachable!("convert_string_predicate called on non-string expr"),
        }
    }

    /// Convert IN predicate.
    fn convert_in_predicate(
        &self,
        property: &super::ast::PropertyAccess,
        values: &[PropertyValue],
        scope: &EdgeScope,
    ) -> Result<Predicate> {
        let pred_values: Result<Vec<PredicateValue>> = values
            .iter()
            .map(|v| self.convert_property_value(v))
            .collect();
        scope.scope_leaf(
            &property.variable,
            Predicate::In {
                key: property.property.clone(),
                values: pred_values?,
            },
        )
    }

    /// Convert a comparison expression.
    fn convert_comparison(
        &self,
        left: &Expression,
        op: ComparisonOp,
        right: &Expression,
        scope: &EdgeScope,
    ) -> Result<Predicate> {
        // Provenance accessors (Issue #3354a): `source(x)`/`confidence(x)`/
        // `reason(x)` appear as function calls, never property accesses, so a
        // property named `source` (`n.source`) is unaffected. Recognize an
        // accessor on either side and lower to a provenance predicate before
        // the property-access handling below.
        let left_accessor = self.as_provenance_accessor(left)?;
        let right_accessor = self.as_provenance_accessor(right)?;
        match (left_accessor, right_accessor) {
            (Some(_), Some(_)) => {
                return Err(Error::Query(QueryError::SyntaxError {
                    message: "comparing two provenance accessors is not supported".to_string(),
                }));
            }
            (Some(field), None) => {
                return self.build_provenance_comparison(field, op, right);
            }
            (None, Some(field)) => {
                // Accessor on the right: flip the comparison so the accessor is
                // the logical left-hand side.
                return self.build_provenance_comparison(field, flip_comparison_op(op), left);
            }
            (None, None) => {}
        }

        // Cross-entity property-to-property comparison, e.g. `r.since = b.age`
        // (Issue #3622). AQL's single-entity + edge-channel model cannot join
        // two live operands in one leaf (Cypher's multi-variable evaluator can),
        // so reject it up front with a shape-naming structured error rather than
        // the generic "expected literal or parameter" from the value path.
        if matches!(left, Expression::Property(_)) && matches!(right, Expression::Property(_)) {
            return Err(Error::Query(QueryError::UnsupportedFeature {
                feature: "comparison between two property accesses (e.g. `r.since = b.age`) \
                          is not supported in AQL WHERE; compare a property to a literal or \
                          parameter (cross-entity comparison is a Cypher-only capability)"
                    .to_string(),
            }));
        }

        // Try left side as property
        if let Expression::Property(prop) = left {
            let key = prop.property.clone();
            let value = self.expression_to_predicate_value(right)?;

            let leaf = match op {
                ComparisonOp::Eq => Predicate::Eq { key, value },
                ComparisonOp::Ne => Predicate::Ne { key, value },
                ComparisonOp::Lt => Predicate::Lt { key, value },
                ComparisonOp::Le => Predicate::Lte { key, value },
                ComparisonOp::Gt => Predicate::Gt { key, value },
                ComparisonOp::Ge => Predicate::Gte { key, value },
            };
            return scope.scope_leaf(&prop.variable, leaf);
        }

        // Try right side as property (swap operands)
        if let Expression::Property(prop) = right {
            let key = prop.property.clone();
            let value = self.expression_to_predicate_value(left)?;

            // When swapping, we must flip inequalities
            let leaf = match op {
                ComparisonOp::Eq => Predicate::Eq { key, value }, // Symmetric
                ComparisonOp::Ne => Predicate::Ne { key, value }, // Symmetric
                ComparisonOp::Lt => Predicate::Gt { key, value }, // < becomes >
                ComparisonOp::Le => Predicate::Gte { key, value }, // <= becomes >=
                ComparisonOp::Gt => Predicate::Lt { key, value }, // > becomes <
                ComparisonOp::Ge => Predicate::Lte { key, value }, // >= becomes <=
            };
            return scope.scope_leaf(&prop.variable, leaf);
        }

        Err(Error::Query(QueryError::SyntaxError {
            message: "Comparison must involve a property access (e.g., n.age)".to_string(),
        }))
    }

    /// Recognize a provenance accessor expression `source(x)`/`confidence(x)`/
    /// `reason(x)` (Issue #3354a).
    ///
    /// Returns:
    /// - `Ok(Some(field))` for a well-formed accessor over a single bound
    ///   variable,
    /// - `Ok(None)` for any other expression (including unknown function calls,
    ///   which fall through to the ordinary comparison path),
    /// - `Err(..)` for a provenance-named accessor with a malformed argument
    ///   (e.g. `source(n.foo)`, `confidence('x')`, `confidence(r, s)`,
    ///   `source()`), so the mistake surfaces as a structured error rather than
    ///   silently degrading.
    fn as_provenance_accessor(&self, expr: &Expression) -> Result<Option<ProvenanceField>> {
        let Expression::FunctionCall { name, args } = expr else {
            return Ok(None);
        };
        let Some(field) = provenance_field_name(name) else {
            return Ok(None);
        };
        match args.as_slice() {
            [Expression::Identifier(_)] => Ok(Some(field)),
            _ => Err(Error::Query(QueryError::SyntaxError {
                message: format!(
                    "{}(x) provenance accessor requires exactly one bound variable argument",
                    field.accessor_name()
                ),
            })),
        }
    }

    /// Lower a provenance accessor comparison `field(x) <op> operand` (with the
    /// accessor already normalized to the left) into a [`Predicate::Provenance`]
    /// (Issue #3354a).
    ///
    /// Type-checks the operand (`confidence` compares only to a number;
    /// `source`/`reason` only to a string) and validates a `confidence`
    /// operand's range/NaN via the reusable
    /// [`ProvenanceFilter::validated`](crate::core::provenance::ProvenanceFilter::validated)
    /// rules. The two foldable positive shapes (`source(x) = 'S'`,
    /// `confidence(x) >= t`) are lowered to a `ProvenanceFilter` evaluated via
    /// its shared `matches`; other operators use the general accessor form.
    ///
    /// Ordering operators (`<`, `<=`, `>`, `>=`) are **rejected at convert
    /// time** for the string accessors (`source`/`reason`), which support only
    /// `=`/`<>` (fail-closed: they are never silently accepted as lexicographic
    /// comparisons). `confidence` accepts the full numeric ordering set.
    fn build_provenance_comparison(
        &self,
        field: ProvenanceField,
        op: ComparisonOp,
        operand_expr: &Expression,
    ) -> Result<Predicate> {
        let operand = self.expression_to_provenance_operand(operand_expr)?;
        let cmp = provenance_cmp_from_ast(op);

        // Delegate the surface-agnostic semantics (folding, type checks,
        // ordering-op rejection, [0,1]/NaN validation) to the shared lowering,
        // then map its neutral error into the AQL error vocabulary (unchanged
        // wording, so behavior is byte-identical to the pre-refactor path).
        lower_provenance_comparison(field, cmp, operand).map_err(|e| match e {
            ProvenanceLoweringError::ConfidenceOutOfRange {
                field: param,
                value,
            } => Error::Query(QueryError::InvalidParameter {
                parameter: param.to_string(),
                reason: format!("confidence(x) must be between 0.0 and 1.0, got {value}"),
            }),
            ProvenanceLoweringError::ConfidenceNotNumeric => {
                Error::Query(QueryError::TypeMismatch {
                    expected: "number".to_string(),
                    actual: "string (confidence(x) compares only to a numeric value)".to_string(),
                })
            }
            ProvenanceLoweringError::OrderingOpOnStringField { field } => {
                Error::Query(QueryError::SyntaxError {
                    message: format!(
                        "ordering operators (<, <=, >, >=) are not supported for \
                         {}(x); only = and <> are supported for source/reason",
                        field.accessor_name()
                    ),
                })
            }
            ProvenanceLoweringError::StringFieldNotString { field } => {
                Error::Query(QueryError::TypeMismatch {
                    expected: "string".to_string(),
                    actual: format!(
                        "number ({}(x) compares only to a string value)",
                        field.accessor_name()
                    ),
                })
            }
            ProvenanceLoweringError::FilterValidation {
                field: param,
                message,
            } => Error::Query(QueryError::InvalidParameter {
                parameter: param.to_string(),
                reason: message,
            }),
        })
    }

    /// Resolve the right-hand literal/parameter of a provenance comparison to a
    /// typed operand (Issue #3354a).
    fn expression_to_provenance_operand(&self, expr: &Expression) -> Result<ProvenanceOperand> {
        let value = match expr {
            Expression::Literal(pv) => self.convert_property_value(pv)?,
            Expression::Parameter(name) => self.resolve_value_param(name)?,
            _ => {
                return Err(Error::Query(QueryError::SyntaxError {
                    message: "a provenance accessor must be compared to a literal or parameter"
                        .to_string(),
                }));
            }
        };
        match value {
            PredicateValue::String(s) => Ok(ProvenanceOperand::Str(s)),
            PredicateValue::Int(i) => Ok(ProvenanceOperand::Num(i as f64)),
            PredicateValue::Float(f) => Ok(ProvenanceOperand::Num(f)),
            PredicateValue::Bool(_) | PredicateValue::Null => {
                Err(Error::Query(QueryError::TypeMismatch {
                    expected: "string or number".to_string(),
                    actual: "boolean or null (unsupported provenance operand)".to_string(),
                }))
            }
        }
    }

    /// Convert an expression to a predicate value.
    fn expression_to_predicate_value(&self, expr: &Expression) -> Result<PredicateValue> {
        match expr {
            Expression::Literal(pv) => self.convert_property_value(pv),
            Expression::Parameter(name) => self.resolve_value_param(name),
            _ => Err(Error::Query(QueryError::SyntaxError {
                message: "Expected literal or parameter in comparison".to_string(),
            })),
        }
    }

    /// Convert a property value to a predicate value.
    fn convert_property_value(&self, value: &PropertyValue) -> Result<PredicateValue> {
        match value {
            PropertyValue::Null => Ok(PredicateValue::Null),
            PropertyValue::Bool(b) => Ok(PredicateValue::Bool(*b)),
            PropertyValue::Int(i) => Ok(PredicateValue::Int(*i)),
            PropertyValue::Float(f) => Ok(PredicateValue::Float(*f)),
            PropertyValue::String(s) => Ok(PredicateValue::String(s.clone())),
            PropertyValue::Parameter(name) => self.resolve_value_param(name),
        }
    }

    /// Resolve a named parameter to its predicate value.
    fn resolve_value_param(&self, name: &str) -> Result<PredicateValue> {
        if let Some(ParameterValue::Value(v)) = self.parameters.get(name) {
            Ok(v.clone())
        } else {
            Err(Error::Query(QueryError::InvalidParameter {
                parameter: name.to_string(),
                reason: "not found or has wrong type".to_string(),
            }))
        }
    }

    /// Convert RETURN clause to projection list.
    fn convert_return(&self, return_clause: &ReturnClause) -> Result<Vec<String>> {
        // OPTIMIZATION: Pre-allocate vector with exact size to avoid reallocations.
        let mut projections = Vec::with_capacity(return_clause.items.len());
        for item in &return_clause.items {
            match &item.expression {
                Expression::Property(prop) => {
                    projections.push(prop.property.clone());
                }
                Expression::Identifier(_) => {
                    // Bare variable (e.g., RETURN n).
                    // We DO NOT add this to projections, because Project op
                    // assumes all strings are property keys.
                    // If we have a bare variable, it implies returning the whole entity
                    // (or at least not filtering it out).

                    // Note: If we have mixed RETURN n, n.prop, the behavior
                    // depends on whether Project applies intersection or union.
                    // Current ProjectIterator creates a NEW node with ONLY the listed properties.
                    // So if we have bare variable, we shouldn't use Project op at all?

                    // For now, ignoring identifiers means we don't treat them as property keys.
                    // If the projection list is empty, we don't generate QueryOp::Project.
                }
                _ => {
                    // Other expressions are computed at execution time
                }
            }
        }
        Ok(projections)
    }

    /// Convert ORDER BY clause to Sort operations. The alias of a returned
    /// property reads that property.
    fn convert_order_clause(
        &self,
        order_clause: &OrderClause,
        return_clause: Option<&ReturnClause>,
        ops: &mut Vec<QueryOp>,
        scope: &EdgeScope,
    ) -> Result<()> {
        for item in &order_clause.items {
            let expression = order_by::resolve_aliases(&item.expression, return_clause)?;
            ops.push(QueryOp::Sort {
                key: Self::convert_sort_key(&expression, scope)?,
                descending: item.descending,
            });
        }
        Ok(())
    }

    /// Convert one ORDER BY expression to a sort key. The caller has already
    /// replaced the `RETURN` aliases in it ([`order_by::resolve_aliases`]).
    fn convert_sort_key(expression: &Expression, scope: &EdgeScope) -> Result<SortKey> {
        Ok(match expression {
            // A property key on the single-hop relationship variable orders
            // by the traversed edge (Issue #3622); a rel var in an
            // unsupported position is rejected; node/unknown vars are
            // node-scoped as before.
            Expression::Property(prop) if scope.is_edge_var(&prop.variable)? => {
                SortKey::EdgeProperty(prop.property.clone())
            }
            Expression::Property(prop) => SortKey::Property(prop.property.clone()),
            Expression::Identifier(name) => scope.bare_sort_key(name)?,
            // ORDER BY a provenance accessor (Issue #3354): the value is
            // resolved per row from the row entity's write-time provenance.
            Expression::FunctionCall { name, args } if provenance_field_name(name).is_some() => {
                // The arm guard guarantees `Some`; bind it once.
                let Some(field) = provenance_field_name(name) else {
                    return Err(Error::Query(QueryError::SyntaxError {
                        message: "unrecognized provenance accessor in ORDER BY".to_string(),
                    }));
                };
                match args.as_slice() {
                    [Expression::Identifier(var)] => {
                        scope.check_known_var(var)?;
                        SortKey::Provenance(field)
                    }
                    _ => {
                        return Err(Error::Query(QueryError::SyntaxError {
                            message: format!(
                                "{}(x) provenance accessor requires exactly one bound \
                                 variable argument",
                                field.accessor_name()
                            ),
                        }));
                    }
                }
            }
            _ => {
                return Err(Error::Query(QueryError::SyntaxError {
                    message: "ORDER BY expression must be a property access or identifier"
                        .to_string(),
                }));
            }
        })
    }

    /// Resolve an embedding reference to an actual embedding vector.
    fn resolve_embedding(&self, emb_ref: &EmbeddingRef) -> Result<Arc<[f32]>> {
        match emb_ref {
            EmbeddingRef::Literal(arr) => Ok(arr.clone()),
            EmbeddingRef::Parameter(name) => {
                if let Some(ParameterValue::Embedding(emb)) = self.parameters.get(name) {
                    Ok(emb.clone())
                } else {
                    Err(Error::Query(QueryError::InvalidParameter {
                        parameter: name.clone(),
                        reason: "embedding parameter not found".to_string(),
                    }))
                }
            }
        }
    }

    /// Resolve a node reference to a NodeId.
    fn resolve_node_ref(&self, node_ref: &NodeRef) -> Result<NodeId> {
        match node_ref {
            NodeRef::Id(id) => Ok(NodeId::new(*id)?),
            NodeRef::Parameter(name) => {
                if let Some(ParameterValue::NodeId(id)) = self.parameters.get(name) {
                    Ok(*id)
                } else {
                    Err(Error::Query(QueryError::InvalidParameter {
                        parameter: name.clone(),
                        reason: "node ID parameter not found".to_string(),
                    }))
                }
            }
            NodeRef::Identifier(name) => Err(Error::Query(QueryError::InvalidParameter {
                parameter: name.clone(),
                reason: "variable node references require execution context".to_string(),
            })),
        }
    }
}

impl Default for AstConverter {
    fn default() -> Self {
        Self::new()
    }
}

/// Parse an AQL query string and convert it to a Query.
///
/// This is the simplest way to convert an AQL string into an executable query.
/// It combines parsing and conversion in a single step.
///
/// # Arguments
///
/// * `aql` - An AQL query string (e.g., `"MATCH (n:Person) RETURN n"`)
///
/// # Returns
///
/// * `Ok(Query)` - The converted query ready for planning/execution
/// * `Err(Error)` - Parse error or conversion error
///
/// # Example
///
/// ```rust
/// use aletheiadb::query::parse_query;
///
/// // Simple node scan
/// let query = parse_query("MATCH (n:Person) RETURN n").unwrap();
///
/// // Graph traversal with filter
/// let query = parse_query(
///     "MATCH (n:Person)-[:KNOWS]->(m:Person) WHERE m.age > 21 RETURN m"
/// ).unwrap();
///
/// // Vector search
/// let query = parse_query("SIMILAR TO [0.1, 0.2, 0.3] LIMIT 10").unwrap();
///
/// // Temporal query
/// let query = parse_query("AS OF 1704067200000000 MATCH (n:Person) RETURN n").unwrap();
/// ```
///
/// # Errors
///
/// Returns an error for:
/// - Syntax errors in the AQL string
/// - Unbound parameters (use [`parse_query_with_params`] for parameterized queries)
///
/// ```rust
/// use aletheiadb::query::parse_query;
///
/// // Syntax error
/// let result = parse_query("MATCH (n:Person RETURN n"); // Missing closing paren
/// assert!(result.is_err());
///
/// // Unbound parameter
/// let result = parse_query("SIMILAR TO $embedding LIMIT 10");
/// assert!(result.is_err());
/// ```
pub fn parse_query(aql: &str) -> Result<Query> {
    let ast = super::parser::Parser::parse(aql).map_err(|e| {
        Error::Query(QueryError::SyntaxError {
            message: e.to_string(),
        })
    })?;
    let converter = AstConverter::new();
    converter.convert(&ast)
}

/// Parse an AQL query string with parameters and convert it to a Query.
///
/// Use this function when your query contains parameter references (`$name`).
/// Parameters allow dynamic values without string concatenation, which:
///
/// - Prevents injection vulnerabilities
/// - Provides type safety
///
/// # Arguments
///
/// * `aql` - An AQL query string with parameter references
/// * `params` - A map of parameter names to values
///
/// # Returns
///
/// * `Ok(Query)` - The converted query with parameters resolved
/// * `Err(Error)` - Parse error, conversion error, or missing parameter
///
/// # Example
///
/// ```rust
/// use aletheiadb::query::{parse_query_with_params, ParameterValue};
/// use std::collections::HashMap;
/// use std::sync::Arc;
///
/// // Vector search with embedding parameter
/// let mut params = HashMap::new();
/// params.insert(
///     "embedding".to_string(),
///     ParameterValue::Embedding(Arc::from([0.1f32, 0.2, 0.3].as_slice())),
/// );
///
/// let query = parse_query_with_params(
///     "SIMILAR TO $embedding LIMIT 10",
///     params,
/// ).unwrap();
/// ```
///
/// # Parameter Types
///
/// Different query contexts require different parameter types:
///
/// | Context | Required Type | Example |
/// |---------|--------------|---------|
/// | `SIMILAR TO $param` | `Embedding` | `ParameterValue::Embedding(Arc::from(...))` |
/// | `FIND SIMILAR TO ($param)` | `NodeId` | `ParameterValue::NodeId(NodeId::new(42)?)` |
/// | `WHERE n.prop = $param` | `Value` | `ParameterValue::Value(PredicateValue::Int(21))` |
///
/// # Errors
///
/// Returns an error if:
/// - The AQL string has syntax errors
/// - A referenced parameter is not in the `params` map
/// - A parameter has the wrong type for its context
pub fn parse_query_with_params(
    aql: &str,
    params: HashMap<String, ParameterValue>,
) -> Result<Query> {
    let ast = super::parser::Parser::parse(aql).map_err(|e| {
        Error::Query(QueryError::SyntaxError {
            message: e.to_string(),
        })
    })?;
    let converter = AstConverter::with_parameters(params);
    converter.convert(&ast)
}

mod order_by;
mod variables;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod count_tests;
#[cfg(test)]
mod refusal_tests;
#[cfg(test)]
mod sentry_tests;
