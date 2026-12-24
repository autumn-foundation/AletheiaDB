//! The names that an `ORDER BY` key can use (Issue #4074).
//!
//! A name is, in this order: a `RETURN` alias, a built-in key (`score`,
//! `timestamp`), or a variable of the `MATCH` pattern. Any other name is
//! refused. It must never become a sort on a property of that name: an absent
//! property is null on every row, so the rows would keep insertion order and
//! look sorted.

use super::EdgeScope;
use crate::core::error::{Error, QueryError, Result};
use crate::query::ast::{Expression, PropertyAccess, ReturnClause};
use crate::query::ir::SortKey;

/// `expression`, with each `RETURN` alias replaced by what it names.
///
/// `a` becomes the expression that `RETURN <expression> AS a` returns. In
/// `a.key` and `confidence(a)`, `a` is replaced only when it names a variable.
/// The result is not resolved again, so `RETURN a AS b, b AS a` swaps the two.
pub(super) fn resolve_aliases(
    expression: &Expression,
    return_clause: Option<&ReturnClause>,
) -> Expression {
    let target = |name: &str| {
        return_clause?
            .items
            .iter()
            .find(|item| item.alias.as_deref() == Some(name))
            .map(|item| &item.expression)
    };
    let variable = |name: &String| match target(name) {
        Some(Expression::Identifier(variable)) => variable.clone(),
        _ => name.clone(),
    };
    match expression {
        Expression::Identifier(name) => target(name).unwrap_or(expression).clone(),
        Expression::Property(prop) => Expression::Property(PropertyAccess {
            variable: variable(&prop.variable),
            property: prop.property.clone(),
        }),
        Expression::FunctionCall { name, args } => Expression::FunctionCall {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| match arg {
                    Expression::Identifier(name) => Expression::Identifier(variable(name)),
                    other => other.clone(),
                })
                .collect(),
        },
        Expression::Literal(_) | Expression::Parameter(_) => expression.clone(),
    }
}

/// Whether a bare `score` or `timestamp` means the row's own field, which
/// every row carries, and not a variable of the pattern.
pub(super) fn is_row_metadata(name: &str, scope: &EdgeScope) -> bool {
    matches!(name, "score" | "timestamp")
        && !scope.node_vars.contains(name)
        && !scope.rel_vars.contains(name)
}

impl EdgeScope {
    /// The sort key of a bare name that is not a `RETURN` alias.
    ///
    /// A vector search has no pattern variable, so there a bare name is a
    /// property of the found node.
    pub(super) fn bare_sort_key(&self, name: &str) -> Result<SortKey> {
        if is_row_metadata(name, self) {
            return Ok(match name {
                "score" => SortKey::Score,
                _ => SortKey::Timestamp,
            });
        }
        if !self.match_source {
            return Ok(SortKey::Property(name.to_string()));
        }
        if self.node_vars.contains(name) || self.rel_vars.contains(name) {
            return Err(Error::Query(QueryError::UnsupportedFeature {
                feature: format!(
                    "ORDER BY on the whole entity '{name}'; name one of its properties: \
                     {name}.<key>"
                ),
            }));
        }
        Err(Error::Query(QueryError::SyntaxError {
            message: format!(
                "ORDER BY references '{name}', which is not a RETURN alias or a variable; to \
                 sort by a property, write <variable>.{name}"
            ),
        }))
    }

    /// Refuse a name that is not a variable of the `MATCH` pattern.
    pub(super) fn check_known_var(&self, name: &str) -> Result<()> {
        if self.rel_vars.contains(name) {
            return Ok(());
        }
        self.check_known_node_var(name)
    }
}
