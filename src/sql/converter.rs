//! SQL to QueryOp Converter.
//!
//! This module converts parsed SQL AST from sqlparser-rs into AletheiaDB's
//! internal Query representation (QueryOp operations).

use std::collections::HashMap;
use std::sync::Arc;

use sqlparser::ast::{
    BinaryOperator, Expr, LimitClause, ObjectName, OrderByExpr, OrderByKind, OrderBySort,
    Query as SqlQuery, Select, SelectItem, SetExpr, Statement, TableFactor, TableWithJoins, Value,
    ValueWithSpan,
};

use crate::query::builder::Query;
use crate::query::ir::{
    Predicate, PredicateValue, QueryOp, ScoreComparison, ScoreThreshold, SortKey,
};
use crate::query::plan::QueryHints;

use super::error::SqlError;
use super::match_parser;
use super::match_query::{rank_metric, split_conjuncts};
use super::parser::SqlParser;
use super::temporal_parser;
use super::vector_parser::{self, EmbeddingRef, VectorOp};

/// Parameter values that can be bound to SQL queries.
#[derive(Debug, Clone)]
pub enum SqlParameterValue {
    /// Scalar value (string, int, float, bool)
    Scalar(PredicateValue),
    /// Vector embedding for k-NN search
    Embedding(Arc<[f32]>),
}

/// Converter from SQL AST to AletheiaDB Query.
///
/// # Example
///
/// ```rust
/// use aletheiadb::sql::SqlConverter;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let converter = SqlConverter::new();
/// let query = converter.convert_sql("SELECT * FROM nodes WHERE label = 'Person'")?;
/// # Ok(())
/// # }
/// ```
pub struct SqlConverter {
    /// Parameter bindings
    parameters: HashMap<String, SqlParameterValue>,
}

impl SqlConverter {
    /// Create a new SQL converter.
    pub fn new() -> Self {
        SqlConverter {
            parameters: HashMap::new(),
        }
    }

    /// Create a converter with pre-bound parameters.
    pub fn with_parameters(parameters: HashMap<String, SqlParameterValue>) -> Self {
        SqlConverter { parameters }
    }

    /// Bind a parameter value.
    pub fn bind(&mut self, name: impl Into<String>, value: SqlParameterValue) -> &mut Self {
        self.parameters.insert(name.into(), value);
        self
    }

    /// Convert a SQL string to a Query.
    pub fn convert_sql(&self, sql: &str) -> Result<Query, SqlError> {
        // Pipeline: SQL → temporal → match → vector → sqlparser → convert → wire up ops
        let extracted_temporal = temporal_parser::extract_temporal_clauses(sql)?;
        let extracted_match = match_parser::extract_match_clauses(&extracted_temporal.cleaned_sql)?;
        let extracted_vector = vector_parser::extract_vector_clauses(&extracted_match.cleaned_sql)?;

        // Parse the cleaned SQL (without temporal, MATCH, or vector clauses)
        let stmt = SqlParser::parse(&extracted_vector.cleaned_sql)?;

        // A MATCH query places each clause at the node it names (Issue #4146).
        if !extracted_match.patterns.is_empty() {
            let sql_query = Self::select_query(&stmt)?;
            let mut query = self.convert_match_query(
                sql_query,
                Self::simple_select(sql_query)?,
                &extracted_match.patterns,
                &extracted_vector.vector_ops,
            )?;
            query.temporal_context = extracted_temporal.to_temporal_context()?;
            return Ok(query);
        }

        // Convert to Query and add temporal context
        let mut query = self.convert(&stmt)?;
        query.temporal_context = extracted_temporal.to_temporal_context()?;

        // Resolve and insert vector ops
        for vector_op in &extracted_vector.vector_ops {
            self.apply_vector_op(&mut query, vector_op)?;
        }

        Ok(query)
    }

    /// Convert a SQL statement to a Query.
    pub fn convert(&self, stmt: &Statement) -> Result<Query, SqlError> {
        self.convert_query(Self::select_query(stmt)?)
    }

    fn select_query(stmt: &Statement) -> Result<&SqlQuery, SqlError> {
        match stmt {
            Statement::Query(query) => Ok(query),
            _ => Err(SqlError::UnsupportedFeature(format!(
                "Only SELECT queries are supported, got: {stmt:?}"
            ))),
        }
    }

    fn simple_select(query: &SqlQuery) -> Result<&Select, SqlError> {
        match query.body.as_ref() {
            SetExpr::Select(select) => Ok(select),
            _ => Err(SqlError::UnsupportedFeature(
                "Only simple SELECT queries are supported".to_string(),
            )),
        }
    }

    /// Convert a SQL SELECT query to a Query.
    fn convert_query(&self, query: &SqlQuery) -> Result<Query, SqlError> {
        let select = Self::simple_select(query)?;

        let mut ops = Vec::new();

        // Convert FROM clause
        self.convert_from(&select.from, &mut ops)?;

        // Convert WHERE clause. Edge-property `WHERE` over a `FROM edges` scan is
        // evaluated for real (Issue #3622): the executor detects an
        // `EdgeScan`-rooted stream and runs the shared `FilterIterator` in
        // edge-property mode, matching each property leaf against the edge's own
        // properties. (SQL only ever sources edges via a bare `FROM edges`, a
        // pure edge stream, so every bare property leaf unambiguously refers to
        // the edge.)
        if let Some(ref selection) = select.selection {
            let mut conditions = Vec::new();
            split_conjuncts(selection, &mut conditions);
            let predicate = conditions
                .into_iter()
                .map(|condition| self.convert_expr_to_predicate(condition))
                .reduce(|l, r| Ok(l?.and(r?)))
                .transpose()?;
            ops.extend(predicate.map(QueryOp::Filter));
        }

        // Convert ORDER BY. A property-key `ORDER BY` over `FROM edges` is
        // likewise evaluated for real (Issue #3622): the `SortIterator` reads the
        // edge's own properties when its input is `EdgeScan`-rooted.
        for order_by in Self::order_by_exprs(query)? {
            self.convert_order_by(order_by, &mut ops)?;
            if let Expr::Identifier(name) = &order_by.expr
                && let Some(QueryOp::Sort { key, .. }) = ops.last_mut()
                && matches!(key, SortKey::Property(_))
                && let Some(column) = self.aliased_column(&select.projection, &name.value)
            {
                *key = SortKey::Property(column);
            }
        }

        // Convert SELECT projection. It drops the properties that SELECT does
        // not name, so it runs after ORDER BY, which can read any of them.
        self.convert_projection(&select.projection, &mut ops)?;

        // Convert OFFSET then LIMIT (OFFSET must come first for correct SQL
        // semantics: skip N rows first, then take M rows from the result).
        let (offset, limit) = self.convert_limit(query.limit_clause.as_ref())?;
        ops.extend(offset.map(QueryOp::Skip));
        ops.extend(limit.map(QueryOp::Limit));

        Ok(Self::query_from_ops(ops))
    }

    /// The `ORDER BY` expressions, most significant first.
    pub(super) fn order_by_exprs(query: &SqlQuery) -> Result<&[OrderByExpr], SqlError> {
        match query.order_by.as_ref().map(|order_by| &order_by.kind) {
            None => Ok(&[]),
            Some(OrderByKind::Expressions(exprs)) => Ok(exprs),
            Some(OrderByKind::All(_)) => Err(SqlError::UnsupportedFeature(
                "ORDER BY ALL is not supported. Use simple column names (e.g., ORDER BY name DESC)"
                    .to_string(),
            )),
        }
    }

    /// The `OFFSET` and `LIMIT` of a query.
    pub(super) fn convert_limit(
        &self,
        clause: Option<&LimitClause>,
    ) -> Result<(Option<usize>, Option<usize>), SqlError> {
        // `LIMIT ALL` parses as an absent limit.
        let (offset, limit) = match clause {
            None => (None, None),
            Some(LimitClause::LimitOffset {
                limit,
                offset,
                limit_by,
            }) => {
                if !limit_by.is_empty() {
                    return Err(SqlError::UnsupportedFeature(
                        "LIMIT ... BY is not supported".to_string(),
                    ));
                }
                (offset.as_ref().map(|o| &o.value), limit.as_ref())
            }
            Some(LimitClause::OffsetCommaLimit { offset, limit }) => (Some(offset), Some(limit)),
        };
        let to_usize = |expr: Option<&Expr>| expr.map(|e| self.expr_to_usize(e)).transpose();
        Ok((to_usize(offset)?, to_usize(limit)?))
    }

    /// Wrap `ops` in a query with no temporal context, scope or limits.
    pub(super) fn query_from_ops(ops: Vec<QueryOp>) -> Query {
        Query {
            ops,
            // Temporal context is set by convert_sql() after extraction
            temporal_context: None,
            hints: QueryHints::default(),
            // SQL namespace scoping is a follow-up (PR2b); no scope today.
            scope: None,
            // SQL-parsed queries carry no per-call resource-limit override
            // (Issue #3368 is a Rust `QueryBuilder`-only API in v1).
            limits: None,
            time_range_error: None,
        }
    }

    /// Convert FROM clause to source operations.
    pub(super) fn convert_from(
        &self,
        from: &[TableWithJoins],
        ops: &mut Vec<QueryOp>,
    ) -> Result<(), SqlError> {
        if from.is_empty() {
            return Err(SqlError::MissingClause(
                "FROM clause is required".to_string(),
            ));
        }

        if from.len() > 1 {
            return Err(SqlError::UnsupportedFeature(
                "Multiple tables (joins) not yet supported".to_string(),
            ));
        }

        let table = &from[0];
        if !table.joins.is_empty() {
            return Err(SqlError::UnsupportedFeature(
                "JOIN clauses are not yet supported. Use MATCH for graph traversal: \
                 MATCH (source)-[:EDGE_TYPE]->(target)"
                    .to_string(),
            ));
        }

        match &table.relation {
            TableFactor::Table { name, .. } => {
                let table_name = table_name(name);
                ops.push(if table_name.eq_ignore_ascii_case("nodes") {
                    QueryOp::ScanNodes { label: None }
                } else if table_name.eq_ignore_ascii_case("edges") {
                    QueryOp::ScanEdges { edge_type: None }
                } else {
                    // Any other table is a node label. Labels are
                    // case-sensitive, so the name keeps its case.
                    QueryOp::ScanNodes {
                        label: Some(table_name),
                    }
                });
            }
            _ => {
                return Err(SqlError::UnsupportedFeature(
                    "Complex table expressions not supported".to_string(),
                ));
            }
        }

        Ok(())
    }

    /// The column that `SELECT column AS alias` renames to `alias`.
    fn aliased_column(&self, projection: &[SelectItem], alias: &str) -> Option<String> {
        projection.iter().find_map(|item| match item {
            SelectItem::ExprWithAlias { expr, alias: name } if name.value == alias => {
                self.expr_to_column_name(expr)
            }
            _ => None,
        })
    }

    /// Convert SELECT projection.
    ///
    /// The result rows are nodes that keep only the selected properties, under
    /// their stored names. An alias does not rename a property.
    fn convert_projection(
        &self,
        projection: &[SelectItem],
        ops: &mut Vec<QueryOp>,
    ) -> Result<(), SqlError> {
        let mut columns = Vec::new();
        let mut is_star = false;

        for item in projection {
            match item {
                SelectItem::Wildcard(_) => {
                    is_star = true;
                }
                SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                    if let Some(col) = self.expr_to_column_name(expr) {
                        columns.push(col);
                    }
                }
                SelectItem::QualifiedWildcard(_, _) => {
                    is_star = true;
                }
                SelectItem::ExprWithAliases { .. } => {
                    return Err(SqlError::UnsupportedFeature(
                        "Multi-alias projections (expr AS (a, b)) are not supported".to_string(),
                    ));
                }
            }
        }

        // If not SELECT *, add projection
        if !is_star && !columns.is_empty() {
            ops.push(QueryOp::Project(columns));
        }

        Ok(())
    }

    /// Convert ORDER BY clause.
    ///
    /// A property-key `ORDER BY` over a `FROM edges` scan is honored: the
    /// executor runs the `SortIterator` in edge-property mode for an
    /// `EdgeScan`-rooted stream, so edge rows are sorted by their own properties
    /// (Issue #3622). `ORDER BY score`/`timestamp` are unaffected.
    pub(super) fn convert_order_by(
        &self,
        order_by: &OrderByExpr,
        ops: &mut Vec<QueryOp>,
    ) -> Result<(), SqlError> {
        let key = match &order_by.expr {
            Expr::Identifier(ident) => {
                let name = ident.value.to_lowercase();
                match name.as_str() {
                    "score" => SortKey::Score,
                    "timestamp" => SortKey::Timestamp,
                    _ => SortKey::Property(ident.value.clone()),
                }
            }
            Expr::CompoundIdentifier(parts) => {
                // Handle table.column syntax
                let col = parts.last().map(|p| p.value.clone()).ok_or_else(|| {
                    SqlError::InvalidColumn("Empty compound identifier in ORDER BY".to_string())
                })?;
                SortKey::Property(col)
            }
            _ => {
                return Err(SqlError::UnsupportedFeature(
                    "Complex ORDER BY expressions not yet supported. Use simple column names (e.g., ORDER BY name DESC)".to_string(),
                ));
            }
        };

        let descending = match &order_by.options.sort {
            None | Some(OrderBySort::Asc) => false,
            Some(OrderBySort::Desc) => true,
            Some(OrderBySort::Using(_)) => {
                return Err(SqlError::UnsupportedFeature(
                    "ORDER BY ... USING <operator> is not supported. Use ASC or DESC".to_string(),
                ));
            }
        };

        ops.push(QueryOp::Sort { key, descending });

        Ok(())
    }

    /// Convert a SQL expression to a predicate.
    pub(super) fn convert_expr_to_predicate(&self, expr: &Expr) -> Result<Predicate, SqlError> {
        match expr {
            Expr::BinaryOp { left, op, right } => self.convert_binary_op(left, op, right),
            Expr::Nested(inner) => self.convert_expr_to_predicate(inner),
            Expr::UnaryOp {
                op: sqlparser::ast::UnaryOperator::Not,
                expr: inner,
            } => Ok(Predicate::Not(Box::new(
                self.convert_expr_to_predicate(inner)?,
            ))),
            // A property is null when it is absent or stored as null, the same
            // lowering Cypher uses.
            Expr::IsNull(inner) => {
                let key = self.expr_to_property_key(inner)?;
                Ok(Predicate::Or(vec![
                    Predicate::NotExists(key.clone()),
                    Predicate::Eq {
                        key,
                        value: PredicateValue::Null,
                    },
                ]))
            }
            Expr::IsNotNull(inner) => {
                let key = self.expr_to_property_key(inner)?;
                Ok(Predicate::And(vec![
                    Predicate::Exists(key.clone()),
                    Predicate::Ne {
                        key,
                        value: PredicateValue::Null,
                    },
                ]))
            }
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let key = self.expr_to_property_key(expr)?;
                let values: Result<Vec<PredicateValue>, SqlError> =
                    list.iter().map(|e| self.expr_to_value(e)).collect();
                let pred = Predicate::In {
                    key,
                    values: values?,
                };
                if *negated { Ok(!pred) } else { Ok(pred) }
            }
            Expr::Like {
                expr,
                pattern,
                negated,
                ..
            } => {
                let key = self.expr_to_property_key(expr)?;
                let pattern_str = self.expr_to_string(pattern)?;

                // Convert LIKE pattern to appropriate predicate using slicing
                // to correctly handle patterns like 'a%b'
                let pred = if pattern_str.starts_with('%')
                    && pattern_str.ends_with('%')
                    && pattern_str.len() > 1
                {
                    // %substring% -> Contains
                    let substring = pattern_str[1..pattern_str.len() - 1].to_string();
                    Predicate::Contains { key, substring }
                } else if pattern_str.ends_with('%') && !pattern_str.starts_with('%') {
                    // prefix% -> StartsWith
                    let prefix = pattern_str[..pattern_str.len() - 1].to_string();
                    Predicate::StartsWith { key, prefix }
                } else if pattern_str.starts_with('%') && !pattern_str.ends_with('%') {
                    // %suffix -> EndsWith
                    let suffix = pattern_str[1..].to_string();
                    Predicate::EndsWith { key, suffix }
                } else {
                    // Exact match (no wildcards or complex pattern)
                    Predicate::Eq {
                        key,
                        value: PredicateValue::String(pattern_str),
                    }
                };

                if *negated { Ok(!pred) } else { Ok(pred) }
            }
            // `vector_parser` leaves TRUE where it takes SIMILAR_TO out.
            Expr::Value(ValueWithSpan {
                value: Value::Boolean(true),
                ..
            }) => Err(SqlError::UnsupportedFeature(
                "SIMILAR_TO or TRUE under OR or NOT in WHERE. Join it to the other conditions \
                 with AND"
                    .to_string(),
            )),
            _ => Err(SqlError::UnsupportedFeature(format!(
                "Expression type not supported in WHERE: {expr:?}"
            ))),
        }
    }

    /// Convert a binary operation to a predicate.
    fn convert_binary_op(
        &self,
        left: &Expr,
        op: &BinaryOperator,
        right: &Expr,
    ) -> Result<Predicate, SqlError> {
        // Handle logical operators
        match op {
            BinaryOperator::And => {
                let l = self.convert_expr_to_predicate(left)?;
                let r = self.convert_expr_to_predicate(right)?;
                return Ok(l.and(r));
            }
            BinaryOperator::Or => {
                let l = self.convert_expr_to_predicate(left)?;
                let r = self.convert_expr_to_predicate(right)?;
                return Ok(l.or(r));
            }
            _ => {}
        }

        // Handle comparison operators
        let key = self.expr_to_property_key(left)?;
        let value = self.expr_to_value(right)?;

        match op {
            BinaryOperator::Eq => Ok(Predicate::Eq { key, value }),
            BinaryOperator::NotEq => Ok(Predicate::Ne { key, value }),
            BinaryOperator::Lt => Ok(Predicate::Lt { key, value }),
            BinaryOperator::LtEq => Ok(Predicate::Lte { key, value }),
            BinaryOperator::Gt => Ok(Predicate::Gt { key, value }),
            BinaryOperator::GtEq => Ok(Predicate::Gte { key, value }),
            _ => Err(SqlError::UnsupportedFeature(format!(
                "Operator not supported: {op:?}"
            ))),
        }
    }

    /// Extract property key from expression.
    fn expr_to_property_key(&self, expr: &Expr) -> Result<String, SqlError> {
        match expr {
            Expr::Identifier(ident) => Ok(ident.value.clone()),
            Expr::CompoundIdentifier(parts) => {
                // Handle table.column syntax - return just the column name
                parts
                    .last()
                    .map(|p| p.value.clone())
                    .ok_or_else(|| SqlError::InvalidColumn("Empty compound identifier".to_string()))
            }
            _ => Err(SqlError::InvalidColumn(format!(
                "Cannot extract property key from: {expr:?}"
            ))),
        }
    }

    /// Convert expression to predicate value.
    fn expr_to_value(&self, expr: &Expr) -> Result<PredicateValue, SqlError> {
        match expr {
            Expr::Value(value) => self.value_to_predicate_value(value),
            Expr::Identifier(ident) => {
                // Check if it's a parameter reference
                if let Some(param) = self.parameters.get(&ident.value) {
                    match param {
                        SqlParameterValue::Scalar(v) => Ok(v.clone()),
                        _ => Err(SqlError::TypeError(
                            "Expected scalar parameter value".to_string(),
                        )),
                    }
                } else {
                    Err(SqlError::ParameterError(format!(
                        "Unknown parameter: {}",
                        ident.value
                    )))
                }
            }
            Expr::UnaryOp { op, expr } => {
                // Handle negative numbers
                match op {
                    sqlparser::ast::UnaryOperator::Minus => {
                        let inner = self.expr_to_value(expr)?;
                        match inner {
                            PredicateValue::Int(n) => Ok(PredicateValue::Int(-n)),
                            PredicateValue::Float(n) => Ok(PredicateValue::Float(-n)),
                            _ => Err(SqlError::TypeError(
                                "Cannot negate non-numeric value".to_string(),
                            )),
                        }
                    }
                    _ => Err(SqlError::UnsupportedFeature(format!(
                        "Unary operator not supported: {op:?}"
                    ))),
                }
            }
            _ => Err(SqlError::UnsupportedFeature(format!(
                "Expression type not supported as value: {expr:?}"
            ))),
        }
    }

    /// Convert SQL value to predicate value.
    fn value_to_predicate_value(&self, value: &Value) -> Result<PredicateValue, SqlError> {
        match value {
            Value::Null => Ok(PredicateValue::Null),
            Value::Boolean(b) => Ok(PredicateValue::Bool(*b)),
            Value::Number(n, _) => {
                // Try parsing as i64 first, then f64
                if let Ok(i) = n.parse::<i64>() {
                    Ok(PredicateValue::Int(i))
                } else if let Ok(f) = n.parse::<f64>() {
                    Ok(PredicateValue::Float(f))
                } else {
                    Err(SqlError::TypeError(format!("Invalid number: {n}")))
                }
            }
            Value::SingleQuotedString(s) | Value::DoubleQuotedString(s) => {
                Ok(PredicateValue::String(s.clone()))
            }
            _ => Err(SqlError::UnsupportedFeature(format!(
                "Value type not supported: {value:?}"
            ))),
        }
    }

    /// Extract column name from expression.
    fn expr_to_column_name(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Identifier(ident) => Some(ident.value.clone()),
            Expr::CompoundIdentifier(parts) => parts.last().map(|p| p.value.clone()),
            _ => None,
        }
    }

    /// Convert expression to usize.
    fn expr_to_usize(&self, expr: &Expr) -> Result<usize, SqlError> {
        match expr {
            Expr::Value(ValueWithSpan {
                value: Value::Number(n, _),
                ..
            }) => n
                .parse::<usize>()
                .map_err(|_| SqlError::TypeError(format!("Expected positive integer, got: {n}"))),
            _ => Err(SqlError::TypeError(format!(
                "Expected integer literal, got: {expr:?}"
            ))),
        }
    }

    /// Convert expression to string.
    fn expr_to_string(&self, expr: &Expr) -> Result<String, SqlError> {
        match expr {
            Expr::Value(ValueWithSpan {
                value: Value::SingleQuotedString(s) | Value::DoubleQuotedString(s),
                ..
            }) => Ok(s.clone()),
            _ => Err(SqlError::TypeError(format!(
                "Expected string literal, got: {expr:?}"
            ))),
        }
    }

    // =========================================================================
    // Vector operation wiring
    // =========================================================================

    /// Resolve an `EmbeddingRef` to a concrete `Arc<[f32]>` using bound parameters.
    pub(super) fn resolve_embedding(&self, r: &EmbeddingRef) -> Result<Arc<[f32]>, SqlError> {
        match r {
            EmbeddingRef::Literal(v) => Ok(v.clone().into()),
            EmbeddingRef::Parameter(name) => {
                // Strip leading $ if present
                let clean_name = name.strip_prefix('$').unwrap_or(name);
                match self.parameters.get(clean_name) {
                    Some(SqlParameterValue::Embedding(e)) => Ok(e.clone()),
                    Some(_) => Err(SqlError::TypeError(format!(
                        "Parameter '{clean_name}' is not an embedding"
                    ))),
                    None => Err(SqlError::ParameterError(format!(
                        "Unbound embedding parameter: {clean_name}"
                    ))),
                }
            }
        }
    }

    /// The operation that keeps the rows whose `property_key` has a similarity
    /// of at least `threshold`. `SIMILAR_TO` names no metric, so the metric of
    /// the property's vector index applies.
    pub(super) fn similar_to_op(
        &self,
        property_key: &str,
        embedding_ref: &EmbeddingRef,
        threshold: f64,
    ) -> Result<QueryOp, SqlError> {
        Ok(QueryOp::RankBySimilarity {
            embedding: self.resolve_embedding(embedding_ref)?,
            top_k: None,
            property_key: Some(property_key.to_string()),
            metric: None,
            threshold: Some(ScoreThreshold {
                op: ScoreComparison::Ge,
                value: threshold as f32,
            }),
            score_alias: None,
        })
    }

    /// Where the `WHERE` filters end: before sort, projection and pagination.
    fn end_of_filters(ops: &[QueryOp]) -> usize {
        ops.iter()
            .position(|op| {
                matches!(
                    op,
                    QueryOp::Sort { .. }
                        | QueryOp::Project(_)
                        | QueryOp::Skip(_)
                        | QueryOp::Limit(_)
                )
            })
            .unwrap_or(ops.len())
    }

    /// Apply a parsed vector operation to the query ops pipeline.
    pub(super) fn apply_vector_op(&self, query: &mut Query, op: &VectorOp) -> Result<(), SqlError> {
        match op {
            VectorOp::KnnOrderBy {
                property_key,
                embedding_ref,
                metric,
                ..
            } => {
                let embedding = self.resolve_embedding(embedding_ref)?;

                let k = query.ops.iter().find_map(|op| {
                    if let QueryOp::Limit(n) = op {
                        Some(*n)
                    } else {
                        None
                    }
                });

                // Standalone k-NN search.
                let limit = k.unwrap_or(10);

                // If OFFSET is present, VectorSearch must fetch enough rows so
                // that after Skip(offset) we still have `limit` results.
                let offset = query.ops.iter().find_map(|op| {
                    if let QueryOp::Skip(n) = op {
                        Some(*n)
                    } else {
                        None
                    }
                });
                let effective_k = limit.saturating_add(offset.unwrap_or(0));

                // VectorSearch starts a new pipeline from the k nearest nodes,
                // which need not pass SIMILAR_TO. Rank the rows that do.
                if query
                    .ops
                    .iter()
                    .any(|op| matches!(op, QueryOp::RankBySimilarity { .. }))
                {
                    let rank = QueryOp::RankBySimilarity {
                        embedding,
                        top_k: Some(effective_k),
                        property_key: Some(property_key.clone()),
                        metric: Some(rank_metric(*metric)?),
                        threshold: None,
                        score_alias: None,
                    };
                    query.ops.insert(Self::end_of_filters(&query.ops), rank);
                    return Ok(());
                }

                // Remove the Limit op since VectorSearch has its own k.
                // Keep Skip so offset semantics are preserved.
                query.ops.retain(|op| !matches!(op, QueryOp::Limit(_)));

                // Insert VectorSearch after source ops.
                let pos = query
                    .ops
                    .iter()
                    .position(|op| {
                        !matches!(op, QueryOp::ScanNodes { .. } | QueryOp::ScanEdges { .. })
                    })
                    .unwrap_or(query.ops.len());
                query.ops.insert(
                    pos,
                    QueryOp::VectorSearch {
                        embedding,
                        k: effective_k,
                        metric: Some(*metric),
                        property_key: Some(property_key.clone()),
                    },
                );

                // Re-add Limit after Skip so the final row count equals `limit`.
                if offset.is_some() {
                    query.ops.push(QueryOp::Limit(limit));
                }
            }
            VectorOp::KnnFunction {
                property_key,
                embedding_ref,
                k,
                ..
            } => {
                let embedding = self.resolve_embedding(embedding_ref)?;

                // Preserve label filter from the ScanNodes we are about to remove.
                // e.g. `FROM KNN('Documents', ...)` produces ScanNodes { label: Some("Documents") }.
                let label = query.ops.iter().find_map(|op| {
                    if let QueryOp::ScanNodes { label: Some(l) } = op {
                        Some(l.clone())
                    } else {
                        None
                    }
                });

                // Replace the scan with VectorSearch.
                query
                    .ops
                    .retain(|op| !matches!(op, QueryOp::ScanNodes { .. }));
                query.ops.insert(
                    0,
                    QueryOp::VectorSearch {
                        embedding,
                        k: *k,
                        metric: None,
                        property_key: Some(property_key.clone()),
                    },
                );

                // Re-apply label filter so results are scoped to the original label.
                if let Some(l) = label {
                    query.ops.insert(1, QueryOp::FilterLabel(l));
                }
            }
            VectorOp::SimilarToFilter {
                property_key,
                embedding_ref,
                threshold,
            } => {
                if query
                    .ops
                    .iter()
                    .any(|op| matches!(op, QueryOp::ScanEdges { .. }))
                {
                    return Err(SqlError::UnsupportedFeature(
                        "SIMILAR_TO over FROM edges. It compares node vectors: use FROM nodes"
                            .to_string(),
                    ));
                }
                let key = property_key
                    .rsplit_once('.')
                    .map_or(property_key.as_str(), |(_, key)| key.trim());
                let filter = self.similar_to_op(key, embedding_ref, *threshold)?;
                query.ops.insert(Self::end_of_filters(&query.ops), filter);
            }
        }

        Ok(())
    }
}

/// The name of a table as written, without the quotes of a quoted identifier.
pub(super) fn table_name(name: &ObjectName) -> String {
    let parts: Vec<String> = name
        .0
        .iter()
        .map(|part| match part.as_ident() {
            Some(ident) => ident.value.clone(),
            None => part.to_string(),
        })
        .collect();
    parts.join(".")
}

impl Default for SqlConverter {
    fn default() -> Self {
        Self::new()
    }
}

/// Parse a SQL query and convert it to a AletheiaDB Query.
///
/// This is the simplest way to execute a SQL query.
///
/// # Example
///
/// ```rust
/// use aletheiadb::sql::parse_sql;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let query = parse_sql("SELECT * FROM nodes WHERE label = 'Person' LIMIT 10")?;
/// # Ok(())
/// # }
/// ```
pub fn parse_sql(sql: &str) -> Result<Query, SqlError> {
    let converter = SqlConverter::new();
    converter.convert_sql(sql)
}

/// Parse a SQL query with parameters.
///
/// # Example
///
/// ```rust
/// use aletheiadb::sql::{parse_sql_with_params, SqlParameterValue};
/// use aletheiadb::query::ir::PredicateValue;
/// use std::collections::HashMap;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let mut params = HashMap::new();
/// params.insert("min_age".to_string(), SqlParameterValue::Scalar(PredicateValue::Int(21)));
///
/// let query = parse_sql_with_params(
///     "SELECT * FROM nodes WHERE age > min_age",
///     params
/// )?;
/// # Ok(())
/// # }
/// ```
pub fn parse_sql_with_params(
    sql: &str,
    params: HashMap<String, SqlParameterValue>,
) -> Result<Query, SqlError> {
    let converter = SqlConverter::with_parameters(params);
    converter.convert_sql(sql)
}
