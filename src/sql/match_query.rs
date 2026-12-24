//! Lowering of a `SELECT ... FROM ... MATCH ...` query (Issue #4146).
//!
//! A row's entity is the last node a traversal reached. So each clause has to
//! run where the row holds the node it names: a `WHERE` condition runs right
//! after the hop that binds its node, and a clause that reads an earlier node
//! uses a copy saved on the row ([`VariableOp`]). AQL lowers its named
//! variables the same way.

use std::collections::BTreeSet;

use sqlparser::ast::{
    BinaryOperator, Expr, Query as SqlQuery, Select, SelectItem, SelectItemQualifiedWildcardKind,
    TableFactor, UnaryOperator,
};

use super::converter::SqlConverter;
use super::error::SqlError;
use super::match_parser::GraphPattern;
use super::vector_parser::VectorOp;
use crate::core::vector::DistanceMetric as RankMetric;
use crate::index::vector::DistanceMetric as IndexMetric;
use crate::query::builder::Query;
use crate::query::ir::{
    QueryOp, ReturnedItem, ScoreComparison, ScoreThreshold, SortKey, VariableOp,
};

/// One hop of the walk. Hop `k` (from 1) binds node `k`; node 0 is the table.
struct Hop {
    /// The node the hop starts from.
    from: usize,
    op: QueryOp,
}

/// The nodes that the `FROM` and `MATCH` clauses bind.
struct MatchScope {
    /// The alias of each node. SQL compares aliases without case.
    aliases: Vec<String>,
    /// The table name, which also names node 0 when the table has no alias.
    table: Option<String>,
    hops: Vec<Hop>,
}

/// A property of one node, as a clause reads it.
struct Column {
    node: usize,
    key: String,
}

/// One item of the `SELECT` list.
struct Selected {
    node: usize,
    /// `None` returns the whole node.
    key: Option<String>,
    output_name: String,
}

/// One `ORDER BY` key.
struct ScopedSort {
    /// `None` for `score` and `timestamp`, which every row carries.
    node: Option<usize>,
    key: SortKey,
    descending: bool,
}

impl MatchScope {
    fn new(select: &Select, patterns: &[GraphPattern]) -> Result<Self, SqlError> {
        let first = patterns
            .first()
            .ok_or_else(|| SqlError::MissingClause("MATCH pattern".to_string()))?;
        let mut scope = MatchScope {
            aliases: vec![first.source_alias.clone()],
            table: None,
            hops: Vec::with_capacity(patterns.len()),
        };
        scope.bind_table(select, first)?;

        for pattern in patterns {
            for alias in [&pattern.source_alias, &pattern.target_alias] {
                if !is_identifier(alias) {
                    return Err(SqlError::UnsupportedFeature(format!(
                        "node pattern '({alias})' in MATCH: a node is a plain alias, such as (a). \
                         Put conditions on it in WHERE"
                    )));
                }
            }
            let from = scope.node(&pattern.source_alias)?;
            if scope.position(&pattern.target_alias).is_some() {
                return Err(SqlError::UnsupportedFeature(format!(
                    "MATCH pattern that ends at '{}', which is already bound. Each pattern \
                     starts at a bound node and binds a new one",
                    pattern.target_alias
                )));
            }
            scope.aliases.push(pattern.target_alias.clone());
            scope.hops.push(Hop {
                from,
                op: pattern.to_query_op(),
            });
        }
        Ok(scope)
    }

    /// Check that the table is the first node of the first pattern.
    fn bind_table(&mut self, select: &Select, first: &GraphPattern) -> Result<(), SqlError> {
        // `convert_from` refuses every other shape of `FROM`.
        let [table] = select.from.as_slice() else {
            return Ok(());
        };
        let TableFactor::Table { name, alias, .. } = &table.relation else {
            return Ok(());
        };
        let table_name = name.to_string();
        if table_name.eq_ignore_ascii_case("edges") {
            return Err(SqlError::UnsupportedFeature(
                "MATCH over FROM edges. A pattern starts at a node: use FROM nodes".to_string(),
            ));
        }
        let Some(alias) = alias else {
            self.table = Some(table_name);
            return Ok(());
        };
        let alias = &alias.name.value;
        if alias.eq_ignore_ascii_case(&first.source_alias) {
            return Ok(());
        }
        if !alias.eq_ignore_ascii_case(&first.target_alias) {
            return Err(SqlError::InvalidColumn(format!(
                "table alias '{alias}' is not in the MATCH pattern"
            )));
        }
        // Over all nodes, either end can start the walk. A label holds for
        // the aliased end only.
        if table_name.eq_ignore_ascii_case("nodes") {
            return Ok(());
        }
        Err(SqlError::UnsupportedFeature(format!(
            "MATCH pattern that ends at the table alias '{alias}'. Write the pattern from \
             ({alias}), with the arrow reversed"
        )))
    }

    fn last(&self) -> usize {
        self.hops.len()
    }

    fn position(&self, alias: &str) -> Option<usize> {
        self.aliases
            .iter()
            .position(|bound| bound.eq_ignore_ascii_case(alias))
            .or_else(|| {
                let table = self.table.as_ref()?;
                table.eq_ignore_ascii_case(alias).then_some(0)
            })
    }

    fn node(&self, alias: &str) -> Result<usize, SqlError> {
        self.position(alias).ok_or_else(|| {
            SqlError::InvalidColumn(format!(
                "unknown alias '{alias}': neither FROM nor MATCH binds it"
            ))
        })
    }

    /// The column that `expr` names, or `None` if it is not a column. A column
    /// without an alias belongs to the last node.
    fn column(&self, expr: &Expr) -> Result<Option<Column>, SqlError> {
        match expr {
            Expr::Identifier(ident) => Ok(Some(Column {
                node: self.last(),
                key: ident.value.clone(),
            })),
            Expr::CompoundIdentifier(parts) => match parts.as_slice() {
                [alias, key] => Ok(Some(Column {
                    node: self.node(&alias.value)?,
                    key: key.value.clone(),
                })),
                _ => Err(SqlError::InvalidColumn(format!(
                    "'{expr}': write a column as alias.column"
                ))),
            },
            _ => Ok(None),
        }
    }

    /// The one node that a `WHERE` condition reads. A row carries one node, so
    /// a condition on two of them is refused.
    fn condition_node(&self, condition: &Expr) -> Result<usize, SqlError> {
        let mut columns = Vec::new();
        collect_columns(condition, &mut columns);
        let mut found = None;
        for expr in columns {
            let Some(Column { node, .. }) = self.column(expr)? else {
                continue;
            };
            if *found.get_or_insert(node) != node {
                return Err(SqlError::UnsupportedFeature(format!(
                    "one WHERE condition on two nodes of the pattern: {condition}. Join \
                     conditions on different nodes with AND, not OR or NOT"
                )));
            }
        }
        Ok(found.unwrap_or_else(|| self.last()))
    }
}

impl SqlConverter {
    /// Lower a query that has `MATCH` patterns.
    pub(super) fn convert_match_query(
        &self,
        query: &SqlQuery,
        select: &Select,
        patterns: &[GraphPattern],
        vector_ops: &[VectorOp],
    ) -> Result<Query, SqlError> {
        let mut source = Vec::new();
        self.convert_from(&select.from, &mut source)?;
        let scope = MatchScope::new(select, patterns)?;

        let mut filters: Vec<Vec<QueryOp>> = scope.aliases.iter().map(|_| Vec::new()).collect();
        if let Some(selection) = &select.selection {
            let mut conditions = Vec::new();
            split_conjuncts(selection, &mut conditions);
            for condition in conditions {
                let predicate = self.convert_expr_to_predicate(condition)?;
                filters[scope.condition_node(condition)?].push(QueryOp::Filter(predicate));
            }
        }

        let selected = selected_items(&select.projection, &scope)?;
        let sorts = self.scoped_sorts(query, &selected, &scope)?;
        let (offset, limit) = self.convert_limit(query.limit_clause.as_ref())?;

        let mut rank = None;
        let mut searches = Vec::new();
        for op in vector_ops {
            match op {
                VectorOp::KnnOrderBy {
                    alias,
                    property_key,
                    embedding_ref,
                    metric,
                } => {
                    let node = match alias {
                        Some(alias) => scope.node(alias)?,
                        None => scope.last(),
                    };
                    let op = QueryOp::RankBySimilarity {
                        embedding: self.resolve_embedding(embedding_ref)?,
                        // The rows that OFFSET skips are ranked rows too.
                        top_k: limit.map(|n| n.saturating_add(offset.unwrap_or(0))),
                        property_key: Some(property_key.clone()),
                        metric: rank_metric(*metric)?,
                        threshold: None,
                        score_alias: None,
                    };
                    rank = Some((node, op));
                }
                VectorOp::SimilarToFilter {
                    property_key,
                    embedding_ref,
                    threshold,
                } => {
                    let (node, key) = match property_key.rsplit_once('.') {
                        Some((alias, key)) => (scope.node(alias.trim())?, key.trim()),
                        None => (scope.last(), property_key.as_str()),
                    };
                    filters[node].push(QueryOp::RankBySimilarity {
                        embedding: self.resolve_embedding(embedding_ref)?,
                        top_k: None,
                        property_key: Some(key.to_string()),
                        metric: RankMetric::Cosine,
                        threshold: Some(ScoreThreshold {
                            op: ScoreComparison::Ge,
                            value: *threshold as f32,
                        }),
                        score_alias: None,
                    });
                }
                op @ VectorOp::KnnFunction { .. } => searches.push(op.clone()),
            }
        }

        let tail = tail_ops(&scope, selected, sorts, rank);
        let mut ops = walk_ops(&scope, source, filters, &tail);
        ops.extend(tail);
        ops.extend(offset.map(QueryOp::Skip));
        ops.extend(limit.map(QueryOp::Limit));
        let mut query = Self::query_from_ops(ops);
        for search in &searches {
            self.apply_vector_op(&mut query, search)?;
        }
        Ok(query)
    }

    fn scoped_sorts(
        &self,
        query: &SqlQuery,
        selected: &[Selected],
        scope: &MatchScope,
    ) -> Result<Vec<ScopedSort>, SqlError> {
        let mut ops = Vec::new();
        let exprs = Self::order_by_exprs(query)?;
        for order_by in exprs {
            self.convert_order_by(order_by, &mut ops)?;
        }
        let mut sorts = Vec::with_capacity(ops.len());
        for (op, order_by) in ops.into_iter().zip(exprs) {
            let QueryOp::Sort { key, descending } = op else {
                continue;
            };
            let (node, key) = match key {
                SortKey::Property(name) => {
                    // The name of a selected column sorts by that column.
                    let output = selected.iter().find_map(|item| {
                        let key = item.key.as_ref()?;
                        let bare = matches!(order_by.expr, Expr::Identifier(_));
                        (bare && item.output_name == name).then(|| (item.node, key.clone()))
                    });
                    let (node, key) = match output {
                        Some(column) => column,
                        None => match scope.column(&order_by.expr)? {
                            Some(column) => (column.node, column.key),
                            None => (scope.last(), name),
                        },
                    };
                    (Some(node), SortKey::Property(key))
                }
                key => (None, key),
            };
            sorts.push(ScopedSort {
                node,
                key,
                descending,
            });
        }
        Ok(sorts)
    }
}

/// The name a node is saved under. No SQL alias starts with a digit, so this
/// cannot clash with one, and it does not depend on the alias's case.
fn slot(node: usize) -> String {
    node.to_string()
}

fn select_op(node: usize) -> QueryOp {
    QueryOp::Variables(VariableOp::Select(slot(node)))
}

/// The operations after the walk: rank, sort, then projection.
fn tail_ops(
    scope: &MatchScope,
    selected: Vec<Selected>,
    sorts: Vec<ScopedSort>,
    rank: Option<(usize, QueryOp)>,
) -> Vec<QueryOp> {
    let last = scope.last();
    let mut ops = Vec::new();
    // The node that the row holds as its entity.
    let mut current = last;
    let mut read = |ops: &mut Vec<QueryOp>, node: usize| {
        if node != current {
            ops.push(select_op(node));
            current = node;
        }
    };

    if let Some((node, op)) = rank {
        read(&mut ops, node);
        ops.push(op);
    }

    // Adjacent sorts fold into one multi-key sort, which reads one node. Keys
    // on different nodes become several stable sorts, least significant first.
    let mut runs: Vec<(usize, Vec<QueryOp>)> = Vec::new();
    for ScopedSort {
        node,
        key,
        descending,
    } in sorts
    {
        let node = node.unwrap_or_else(|| runs.last().map_or(last, |(node, _)| *node));
        let sort = QueryOp::Sort { key, descending };
        match runs.last_mut() {
            Some((current, sorts)) if *current == node => sorts.push(sort),
            _ => runs.push((node, vec![sort])),
        }
    }
    for (node, sorts) in runs.into_iter().rev() {
        read(&mut ops, node);
        ops.extend(sorts);
    }

    // The row already holds the answer, and no node was saved on it.
    let forks = scope.hops.iter().enumerate().any(|(k, hop)| hop.from != k);
    let whole_last_node =
        matches!(selected.as_slice(), [item] if item.key.is_none() && item.node == last);
    let selects = |op: &QueryOp| matches!(op, QueryOp::Variables(_));
    if whole_last_node && !forks && !ops.iter().any(selects) {
        return ops;
    }
    ops.push(QueryOp::Variables(VariableOp::Return(
        selected
            .into_iter()
            .map(|item| ReturnedItem {
                variable: slot(item.node),
                key: item.key,
                output_name: item.output_name,
            })
            .collect(),
    )));
    ops
}

/// The walk: the scan, then each hop, with each node's conditions and its
/// save, if a later operation reads it, right after the node is bound.
fn walk_ops(
    scope: &MatchScope,
    source: Vec<QueryOp>,
    filters: Vec<Vec<QueryOp>>,
    tail: &[QueryOp],
) -> Vec<QueryOp> {
    let mut saved: BTreeSet<String> = scope
        .hops
        .iter()
        .enumerate()
        .filter(|(held, hop)| hop.from != *held)
        .map(|(_, hop)| slot(hop.from))
        .collect();
    for op in tail {
        match op {
            QueryOp::Variables(VariableOp::Select(name)) => {
                saved.insert(name.clone());
            }
            QueryOp::Variables(VariableOp::Return(items)) => {
                saved.extend(items.iter().map(|item| item.variable.clone()));
            }
            _ => {}
        }
    }

    let mut ops = source;
    for (node, filters) in filters.into_iter().enumerate() {
        if let Some(hop) = node.checked_sub(1).and_then(|k| scope.hops.get(k)) {
            if hop.from + 1 != node {
                ops.push(select_op(hop.from));
            }
            ops.push(hop.op.clone());
        }
        ops.extend(filters);
        let name = slot(node);
        if saved.contains(&name) {
            ops.push(QueryOp::Variables(VariableOp::Save(name)));
        }
    }
    ops
}

/// The `SELECT` list. `*` is the last node, as in a query without aliases.
fn selected_items(
    projection: &[SelectItem],
    scope: &MatchScope,
) -> Result<Vec<Selected>, SqlError> {
    let last = scope.last();
    let whole = |node: usize| Selected {
        node,
        key: None,
        output_name: scope.aliases[node].clone(),
    };
    projection
        .iter()
        .map(|item| {
            let (expr, alias) = match item {
                SelectItem::Wildcard(_) => return Ok(whole(last)),
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(name),
                    _,
                ) => return Ok(whole(scope.node(&name.to_string())?)),
                SelectItem::UnnamedExpr(expr) => (expr, None),
                SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias.value.clone())),
                _ => return Err(unsupported_item(item)),
            };
            let column = scope.column(expr)?.ok_or_else(|| unsupported_item(item))?;
            Ok(Selected {
                node: column.node,
                key: Some(column.key),
                output_name: alias.unwrap_or_else(|| expr.to_string()),
            })
        })
        .collect()
}

fn unsupported_item(item: &SelectItem) -> SqlError {
    SqlError::UnsupportedFeature(format!(
        "'{item}' in the SELECT list of a MATCH query. Select *, alias.* or alias.column"
    ))
}

fn rank_metric(metric: IndexMetric) -> Result<RankMetric, SqlError> {
    match metric {
        IndexMetric::Cosine => Ok(RankMetric::Cosine),
        IndexMetric::Euclidean => Ok(RankMetric::Euclidean),
        IndexMetric::DotProduct => Ok(RankMetric::DotProduct),
        other => Err(SqlError::UnsupportedFeature(format!(
            "ranking a MATCH query by {other:?} distance"
        ))),
    }
}

/// Split `expr` on `AND` into the conditions that must all be true.
fn split_conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            split_conjuncts(left, out);
            split_conjuncts(right, out);
        }
        Expr::Nested(inner) => split_conjuncts(inner, out),
        _ => out.push(expr),
    }
}

/// Collect the columns that a condition reads. The right side of a comparison
/// is a value or a parameter, never a column.
fn collect_columns<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And | BinaryOperator::Or,
            right,
        } => {
            collect_columns(left, out);
            collect_columns(right, out);
        }
        Expr::Nested(inner)
        | Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr: inner,
        } => collect_columns(inner, out),
        Expr::BinaryOp { left: column, .. }
        | Expr::IsNull(column)
        | Expr::IsNotNull(column)
        | Expr::InList { expr: column, .. }
        | Expr::Like { expr: column, .. } => out.push(column),
        _ => {}
    }
}

fn is_identifier(alias: &str) -> bool {
    alias.starts_with(|c: char| c.is_alphabetic() || c == '_')
        && alias.chars().all(|c| c.is_alphanumeric() || c == '_')
}
