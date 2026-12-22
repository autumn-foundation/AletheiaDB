//! Lowering of `RETURN`, `ORDER BY` and `COUNT(v.key)` on a named variable
//! of the `MATCH` pattern (Issue #4001).
//!
//! A row's entity is the last node of the pattern. A query whose clauses name
//! only that node needs nothing from this module. When a clause names another
//! variable, the converter saves that variable's entity on the row
//! ([`VariableOp::Save`]) and makes it the row's entity for the clause that
//! reads it ([`VariableOp::Select`]).

use std::collections::{BTreeSet, HashMap, HashSet};

use super::{AstConverter, EdgeScope, provenance_field_name};
use crate::core::error::{Error, QueryError, Result};
use crate::query::ast::{
    Expression, OrderItem, PatternElement, PropertyAccess, QueryAst, ReturnClause, SourceClause,
};
use crate::query::ir::{QueryOp, ReturnedItem, SortKey, VariableOp};

/// What a variable named in `RETURN` or `ORDER BY` refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bound {
    /// The pattern's node at this position. The first node is 0.
    Node(usize),
    /// The relationship of a pattern with one fixed-length hop.
    Edge,
}

/// A named variable and what it refers to.
type NamedVar = (String, Bound);

/// The node variables of a `MATCH`, by position.
struct MatchVariables {
    /// Position of each node variable in the last pattern.
    nodes: HashMap<String, usize>,
    /// Position of the last node: the entity of each row.
    last: usize,
    /// Variables that only an earlier comma-separated pattern declares. The
    /// single-entity pipeline runs the last pattern only.
    dropped: HashSet<String>,
}

impl MatchVariables {
    /// `None` when the source is not a `MATCH`.
    fn from_source(source: &SourceClause) -> Option<Self> {
        let SourceClause::Match(patterns) = source else {
            return None;
        };
        let (last_pattern, earlier) = patterns.split_last()?;
        let mut nodes = HashMap::new();
        let mut hops = 0;
        for element in &last_pattern.elements {
            match element {
                PatternElement::Relationship(_) => hops += 1,
                PatternElement::Node(node) => {
                    if let Some(name) = &node.variable {
                        nodes.insert(name.clone(), hops);
                    }
                }
            }
        }
        let dropped = earlier
            .iter()
            .flat_map(|pattern| &pattern.elements)
            .filter_map(|element| match element {
                PatternElement::Node(node) => node.variable.clone(),
                PatternElement::Relationship(rel) => rel.variable.clone(),
            })
            .filter(|name| !nodes.contains_key(name))
            .collect();
        Some(MatchVariables {
            nodes,
            last: hops,
            dropped,
        })
    }

    /// Resolve `name`, or refuse a variable that no row can answer for.
    fn resolve(&self, name: &str, scope: &EdgeScope) -> Result<NamedVar> {
        if let Some(position) = self.nodes.get(name) {
            return Ok((name.to_string(), Bound::Node(*position)));
        }
        if self.dropped.contains(name) {
            return Err(Error::Query(QueryError::UnsupportedFeature {
                feature: format!(
                    "RETURN/ORDER BY on variable '{name}' of a comma-separated MATCH pattern \
                     in AQL; name a variable of the last pattern, or use Cypher"
                ),
            }));
        }
        if scope.single_hop_rel.as_deref() == Some(name) {
            return Ok((name.to_string(), Bound::Edge));
        }
        if scope.rel_vars.contains(name) {
            return Err(Error::Query(QueryError::UnsupportedFeature {
                feature: format!(
                    "RETURN/ORDER BY on relationship variable '{name}' requires a single, \
                     fixed-length hop"
                ),
            }));
        }
        Err(Error::Query(QueryError::SyntaxError {
            message: format!(
                "RETURN/ORDER BY references unknown variable '{name}' that is not bound by the \
                 MATCH pattern"
            ),
        }))
    }

    /// The last node, under its variable name. An unnamed node gets the empty
    /// name, which no query can write.
    fn last_node(&self) -> NamedVar {
        let name = self
            .nodes
            .iter()
            .find(|(_, position)| **position == self.last)
            .map(|(name, _)| name.clone())
            .unwrap_or_default();
        (name, Bound::Node(self.last))
    }
}

/// One `ORDER BY` key and the variable it reads. `None`: the key does not
/// read a named variable.
struct ScopedSortKey {
    key: SortKey,
    descending: bool,
    var: Option<NamedVar>,
}

impl AstConverter {
    /// Lower `RANK BY`, `RETURN` and `ORDER BY` when one of them reads a
    /// variable other than the pattern's last node.
    ///
    /// Returns `false` when the caller must lower these clauses itself: every
    /// variable they read is the last node, or `RETURN` is a `COUNT`. For
    /// `COUNT(v.key)`, this makes `v` the row's entity first.
    ///
    /// Call this after the `WHERE` clause is lowered, because `WHERE` reads
    /// the last node.
    ///
    /// # Errors
    ///
    /// Refuses a variable the pattern does not declare, a relationship
    /// variable of a pattern that is not one fixed-length hop, and a variable
    /// of an earlier comma-separated pattern.
    pub(super) fn convert_named_variables(
        &self,
        ast: &QueryAst,
        ops: &mut Vec<QueryOp>,
        scope: &EdgeScope,
    ) -> Result<bool> {
        let Some(vars) = MatchVariables::from_source(&ast.source) else {
            return Ok(false);
        };
        let last = vars.last_node();

        if let Some(args) = ast.return_clause.as_ref().and_then(count_args) {
            if let [Expression::Property(prop)] = args
                && let var @ (_, Bound::Node(position)) = vars.resolve(&prop.variable, scope)?
                && position != vars.last
            {
                save_variables(ops, &vars, std::slice::from_ref(&var));
                ops.push(QueryOp::Variables(VariableOp::Select(var.0)));
            }
            return Ok(false);
        }

        let mut returned: Vec<(NamedVar, ReturnedItem)> = Vec::new();
        let mut other_expression = false;
        for item in ast.return_clause.iter().flat_map(|clause| &clause.items) {
            let (name, key) = match &item.expression {
                Expression::Identifier(name) if is_row_metadata(name, &vars, scope) => continue,
                Expression::Identifier(name) => (name, None),
                Expression::Property(prop) => (&prop.variable, Some(prop.property.clone())),
                // `build_provenance_projection` accepts or refuses these.
                Expression::FunctionCall { name, .. } if provenance_field_name(name).is_some() => {
                    return Ok(false);
                }
                _ => {
                    other_expression = true;
                    continue;
                }
            };
            let var = vars.resolve(name, scope)?;
            let output_name = item.alias.clone().unwrap_or_else(|| match &key {
                Some(key) => format!("{name}.{key}"),
                None => name.clone(),
            });
            returned.push((
                var,
                ReturnedItem {
                    variable: name.clone(),
                    key,
                    output_name,
                },
            ));
        }

        let sort_keys = ast
            .order
            .iter()
            .flat_map(|clause| &clause.items)
            .map(|item| self.scoped_sort_key(item, ast.return_clause.as_ref(), &vars, scope))
            .collect::<Result<Vec<_>>>()?;

        let reads_last_node_only = returned
            .iter()
            .map(|(var, _)| var)
            .chain(sort_keys.iter().filter_map(|key| key.var.as_ref()))
            .all(|(_, bound)| *bound == last.1);
        if reads_last_node_only {
            return Ok(false);
        }
        if other_expression {
            return Err(Error::Query(QueryError::UnsupportedFeature {
                feature: "RETURN of an expression other than a variable or a property, together \
                          with a variable that is not the last node of the pattern"
                    .to_string(),
            }));
        }
        if returned.is_empty() {
            returned.push((
                last.clone(),
                ReturnedItem {
                    variable: last.0.clone(),
                    key: None,
                    output_name: last.0.clone(),
                },
            ));
        }

        // RANK BY and an ORDER BY key without a variable read the returned
        // node. When RETURN names several variables, they read the last node.
        let subject = match returned.split_first() {
            Some(((var @ (_, Bound::Node(_)), _), rest)) if rest.iter().all(|(v, _)| v == var) => {
                var.clone()
            }
            _ => last,
        };

        let mut saved: Vec<NamedVar> = returned.iter().map(|(var, _)| var.clone()).collect();
        saved.extend(sort_keys.iter().filter_map(|key| key.var.clone()));
        saved.push(subject.clone());
        save_variables(ops, &vars, &saved);

        ops.push(QueryOp::Variables(VariableOp::Select(subject.0.clone())));
        if let Some(rank) = &ast.rank {
            self.convert_rank_clause(rank, ops)?;
        }
        push_sorts(ops, sort_keys, &subject.0);
        ops.push(QueryOp::Variables(VariableOp::Return(
            returned.into_iter().map(|(_, item)| item).collect(),
        )));
        if ast.return_clause.as_ref().is_some_and(|c| c.distinct) {
            ops.push(QueryOp::Distinct);
        }
        Ok(true)
    }

    /// Lower one `ORDER BY` item and find the variable it reads. The alias of
    /// a returned property reads that property.
    fn scoped_sort_key(
        &self,
        item: &OrderItem,
        return_clause: Option<&ReturnClause>,
        vars: &MatchVariables,
        scope: &EdgeScope,
    ) -> Result<ScopedSortKey> {
        let of_property = |prop: &PropertyAccess| -> Result<(SortKey, Option<NamedVar>)> {
            let var = vars.resolve(&prop.variable, scope)?;
            let key = prop.property.clone();
            Ok(match var.1 {
                // The key reads the row's traversed edge, whatever the row's
                // entity is.
                Bound::Edge => (SortKey::EdgeProperty(key), None),
                Bound::Node(_) => (SortKey::Property(key), Some(var)),
            })
        };
        let (key, var) = match &item.expression {
            Expression::Property(prop) => of_property(prop)?,
            expression => {
                let key = Self::convert_sort_key(expression, scope)?;
                match (&key, expression) {
                    (SortKey::Property(name), _) => match aliased_property(return_clause, name) {
                        Some(prop) => of_property(prop)?,
                        None => (key, None),
                    },
                    (SortKey::Provenance(_), Expression::FunctionCall { args, .. }) => {
                        let var = match args.as_slice() {
                            [Expression::Identifier(name)] => Some(vars.resolve(name, scope)?),
                            _ => None,
                        };
                        (key, var)
                    }
                    _ => (key, None),
                }
            }
        };
        Ok(ScopedSortKey {
            key,
            descending: item.descending,
            var,
        })
    }
}

/// The arguments of a `RETURN COUNT(...)`.
fn count_args(clause: &ReturnClause) -> Option<&[Expression]> {
    match clause.items.as_slice() {
        [item] => match &item.expression {
            Expression::FunctionCall { name, args } if name == "COUNT" => Some(args),
            _ => None,
        },
        _ => None,
    }
}

/// Whether a bare `score` or `timestamp` means the row's own field, which
/// every row carries, and not a variable of the pattern.
fn is_row_metadata(name: &str, vars: &MatchVariables, scope: &EdgeScope) -> bool {
    matches!(name, "score" | "timestamp")
        && !vars.nodes.contains_key(name)
        && !scope.rel_vars.contains(name)
}

/// The property that `RETURN v.key AS alias` returns as `alias`.
fn aliased_property<'a>(
    return_clause: Option<&'a ReturnClause>,
    alias: &str,
) -> Option<&'a PropertyAccess> {
    return_clause?
        .items
        .iter()
        .find_map(|item| match &item.expression {
            Expression::Property(prop) if item.alias.as_deref() == Some(alias) => Some(prop),
            _ => None,
        })
}

/// Save each variable's entity on the row, at the point where the row holds
/// it: a node just before the hop that leaves it, the last node and the edge
/// at the end of `ops`.
fn save_variables(ops: &mut Vec<QueryOp>, vars: &MatchVariables, names: &[NamedVar]) {
    let hop_indexes: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, op)| {
            matches!(
                op,
                QueryOp::TraverseOut { .. }
                    | QueryOp::TraverseIn { .. }
                    | QueryOp::TraverseBoth { .. }
            )
        })
        .map(|(index, _)| index)
        .collect();
    // The hops of the last pattern. An earlier pattern's hops come first.
    let first_hop = hop_indexes.len().saturating_sub(vars.last);
    let hop_indexes = &hop_indexes[first_hop..];

    let mut inserts: BTreeSet<(usize, &str)> = BTreeSet::new();
    let mut edge = None;
    for (name, bound) in names {
        match bound {
            Bound::Node(position) => {
                let index = hop_indexes.get(*position).copied().unwrap_or(ops.len());
                inserts.insert((index, name));
            }
            Bound::Edge => edge = Some(name),
        }
    }
    // From the back, so that an insert does not move a later index.
    for (index, name) in inserts.into_iter().rev() {
        ops.insert(
            index,
            QueryOp::Variables(VariableOp::Save(name.to_string())),
        );
    }
    if let Some(name) = edge {
        ops.push(QueryOp::Variables(VariableOp::SaveEdge(name.clone())));
    }
}

/// Emit the sorts for `keys`, whose first key is the primary one.
///
/// Adjacent sorts fold into one multi-key sort, which reads one entity. Keys
/// on different variables become several stable sorts, least significant
/// first. A `Select` separates them, so they do not fold.
fn push_sorts(ops: &mut Vec<QueryOp>, keys: Vec<ScopedSortKey>, subject: &str) {
    let mut runs: Vec<(String, Vec<QueryOp>)> = Vec::new();
    for ScopedSortKey {
        key,
        descending,
        var,
    } in keys
    {
        let name = var.map_or_else(|| subject.to_string(), |(name, _)| name);
        let sort = QueryOp::Sort { key, descending };
        match runs.last_mut() {
            Some((current, sorts)) if *current == name => sorts.push(sort),
            _ => runs.push((name, vec![sort])),
        }
    }
    for (name, sorts) in runs.into_iter().rev() {
        ops.push(QueryOp::Variables(VariableOp::Select(name)));
        ops.extend(sorts);
    }
}

#[cfg(test)]
mod tests;
