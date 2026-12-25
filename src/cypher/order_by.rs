//! The names that an `ORDER BY` key can use (Issue #4074).
//!
//! As in openCypher, a name is a `RETURN` alias first, then a variable in
//! scope. Any other name is refused. It must never become a sort on a property
//! of that name: an absent property is null on every row, so the rows would
//! keep insertion order and look sorted.

use std::collections::HashSet;

use super::ast::{CypherExpr, CypherReturn, CypherReturnItem};
use super::error::CypherError;

/// Replace each `RETURN` alias in the `ORDER BY` keys of `ret` by what it
/// names.
///
/// `a` becomes the expression that `RETURN <expression> AS a` returns. In
/// `a.key` and `confidence(a)`, `a` is replaced only when it names a variable.
/// The result is not resolved again, so `RETURN a AS b, b AS a` swaps the two.
///
/// # Errors
///
/// Refuses a key on an alias that `RETURN` gives to two different expressions.
pub(super) fn resolve_aliases(ret: &mut CypherReturn) -> Result<(), CypherError> {
    for item in &mut ret.order_by {
        if let CypherExpr::Variable(name) = &item.expr {
            if let Some(target) = alias_target(&ret.items, name)? {
                item.expr = target.clone();
            }
        } else {
            rename_variables(&mut item.expr, &ret.items)?;
        }
    }
    Ok(())
}

/// The expression that `RETURN` gives the alias `name`.
fn alias_target<'a>(
    items: &'a [CypherReturnItem],
    name: &str,
) -> Result<Option<&'a CypherExpr>, CypherError> {
    let mut targets = items.iter().filter_map(|item| match item {
        CypherReturnItem::Expression {
            expr,
            alias: Some(alias),
        } if alias == name => Some(expr),
        _ => None,
    });
    let first = targets.next();
    if targets.any(|other| Some(other) != first) {
        return Err(CypherError::SemanticError(format!(
            "ORDER BY references '{name}', but more than one RETURN item has that name"
        )));
    }
    Ok(first)
}

/// Rename the variables of a property access, or of a call's arguments, whose
/// name is the alias of another variable. No other expression is a sort key.
fn rename_variables(expr: &mut CypherExpr, items: &[CypherReturnItem]) -> Result<(), CypherError> {
    let args = match expr {
        CypherExpr::FunctionCall { args, .. } => args.as_mut_slice(),
        other => std::slice::from_mut(other),
    };
    for arg in args {
        match arg {
            CypherExpr::Variable(name) | CypherExpr::Property { variable: name, .. } => {
                if let Some(CypherExpr::Variable(variable)) = alias_target(items, name)? {
                    name.clone_from(variable);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The error for a bare name that is neither an alias nor a variable.
pub(super) fn undefined_name(name: &str) -> CypherError {
    CypherError::SemanticError(format!(
        "'{name}' is not defined: it is neither a RETURN alias nor a variable of the MATCH; \
         to read a property, write <variable>.{name}"
    ))
}

/// Refuse a sort key that the row cannot answer. The single-entity pipeline
/// carries one entity per row, bound to `current`; `visible` are all the
/// variables in scope, and `refs` the variables that the key reads.
pub(super) fn check_key(
    key: &CypherExpr,
    refs: &HashSet<String>,
    visible: &HashSet<String>,
    current: Option<&str>,
) -> Result<(), CypherError> {
    if let CypherExpr::Variable(name) = key {
        return Err(if visible.contains(name) {
            CypherError::UnsupportedFeature(format!(
                "ORDER BY on the whole entity '{name}'; name one of its properties: {name}.<key>"
            ))
        } else {
            undefined_name(name)
        });
    }
    for name in refs {
        if !visible.contains(name) {
            return Err(CypherError::SemanticError(format!(
                "ORDER BY references undefined variable '{name}'"
            )));
        }
        if current != Some(name.as_str()) {
            return Err(CypherError::UnsupportedFeature(format!(
                "ORDER BY on variable '{name}': at this point a row carries only the last node of the \
                 preceding clause{}",
                current.map_or_else(String::new, |c| format!(" ('{c}')"))
            )));
        }
    }
    Ok(())
}
