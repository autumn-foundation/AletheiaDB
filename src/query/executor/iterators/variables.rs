//! The operator that keeps named `MATCH` variables on a row (Issue #4001).

use super::ResultIterator;
use crate::core::PropertyMapBuilder;
use crate::core::error::{Error, QueryError, Result};
use crate::core::graph::{Edge, Node};
use crate::core::namespace::NAMESPACE_KEY;
use crate::core::property::{PropertyMap, PropertyValue};
use crate::query::executor::{EntityResult, QueryRow};
use crate::query::ir::{ReturnedItem, VariableOp};

/// Applies one [`VariableOp`] to each row. It emits one row per input row, in
/// the same order.
///
/// Until the plan's [`VariableOp::Return`], a row's
/// [`bindings`](QueryRow::bindings) hold the saved variables.
pub struct VariableIterator {
    input: Box<dyn ResultIterator>,
    op: VariableOp,
}

impl VariableIterator {
    /// Create an iterator that applies `op` to each row of `input`.
    pub fn new(input: Box<dyn ResultIterator>, op: VariableOp) -> Self {
        VariableIterator { input, op }
    }

    fn apply(&self, mut row: QueryRow) -> Result<QueryRow> {
        match &self.op {
            VariableOp::Save(name) => {
                let entity = row.entity.clone();
                row.bindings
                    .get_or_insert_default()
                    .push((name.clone(), entity));
                Ok(row)
            }
            VariableOp::SaveEdge(name) => {
                let edge = row.edge.clone().ok_or_else(|| unbound(name))?;
                row.bindings
                    .get_or_insert_default()
                    .push((name.clone(), EntityResult::Edge(edge)));
                Ok(row)
            }
            VariableOp::Select(name) => {
                row.entity = saved(&row, name)?.clone();
                Ok(row)
            }
            VariableOp::NextMatch => {
                row.crossed = None;
                Ok(row)
            }
            VariableOp::Return(items) => return_items(row, items),
            VariableOp::ReturnScored { items, score_at } => {
                Ok(return_scored(row, items, *score_at))
            }
        }
    }
}

impl ResultIterator for VariableIterator {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        Some(self.input.next()?.and_then(|row| self.apply(row)))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.input.size_hint()
    }

    fn limit_hint(&mut self, max_rows: usize) {
        self.input.limit_hint(max_rows);
    }

    fn in_sort_order(&self) -> bool {
        self.input.in_sort_order()
    }
}

/// The converter saves each variable before it reads it, so a caller sees
/// this only for a hand-built plan.
fn unbound(name: &str) -> Error {
    Error::Query(QueryError::SyntaxError {
        message: format!("variable '{name}' is not saved on the row"),
    })
}

fn saved<'a>(row: &'a QueryRow, name: &str) -> Result<&'a EntityResult> {
    row.bindings
        .iter()
        .flatten()
        .find(|(saved, _)| saved == name)
        .map(|(_, entity)| entity)
        .ok_or_else(|| unbound(name))
}

/// Replace the saved variables with what `RETURN` names.
///
/// Items on one variable give a row whose entity is that variable, as a
/// `RETURN` of the last node does. Items on several variables give one
/// binding per bare variable and one column per property.
fn return_items(mut row: QueryRow, items: &[ReturnedItem]) -> Result<QueryRow> {
    let one_variable = match items.split_first() {
        Some((first, rest)) if rest.iter().all(|item| item.variable == first.variable) => {
            Some(first.variable.as_str())
        }
        _ => None,
    };
    if let Some(name) = one_variable {
        let entity = saved(&row, name)?;
        row.entity = match items
            .iter()
            .map(|item| item.key.as_deref())
            .collect::<Option<Vec<_>>>()
        {
            Some(keys) => project_entity(entity, &keys)?,
            // A bare variable returns the whole entity.
            None => entity.clone(),
        };
        row.bindings = None;
    } else {
        let mut bindings = Vec::new();
        let mut columns = row.columns.take().unwrap_or_default();
        for item in items {
            let entity = saved(&row, &item.variable)?;
            match &item.key {
                None => bindings.push((item.output_name.clone(), entity.clone())),
                Some(key) => columns.push((item.output_name.clone(), property(entity, key))),
            }
        }
        row.entity = EntityResult::Null;
        row.bindings = (!bindings.is_empty()).then_some(bindings);
        row.columns = (!columns.is_empty()).then_some(columns);
    }
    row.edge = None;
    Ok(row)
}

/// Name the items beside the score, which is already in the row's columns.
/// The columns end up in `RETURN` order.
fn return_scored(mut row: QueryRow, items: &[ReturnedItem], score_at: usize) -> QueryRow {
    let mut score = row.columns.take();
    let mut columns = Vec::with_capacity(items.len() + 1);
    for (index, item) in items.iter().enumerate() {
        if index == score_at {
            columns.extend(score.take().unwrap_or_default());
        }
        match &item.key {
            None => row.entity_names.push(item.output_name.clone()),
            Some(key) => columns.push((item.output_name.clone(), property(&row.entity, key))),
        }
    }
    columns.extend(score.unwrap_or_default());
    row.columns = Some(columns);
    row
}

/// The value of a property, or null when `entity` does not have it.
fn property(entity: &EntityResult, key: &str) -> PropertyValue {
    properties(entity)
        .and_then(|props| props.get(key))
        .cloned()
        .unwrap_or(PropertyValue::Null)
}

fn properties(entity: &EntityResult) -> Option<&PropertyMap> {
    match entity {
        EntityResult::Node(node) => Some(&node.properties),
        EntityResult::Edge(edge) => Some(&edge.properties),
        _ => None,
    }
}

/// `entity` with only the properties in `keys`, and its namespace, which is
/// stored among them.
fn project_entity(entity: &EntityResult, keys: &[&str]) -> Result<EntityResult> {
    Ok(match entity {
        EntityResult::Node(node) => EntityResult::Node(Node {
            properties: project_properties(&node.properties, keys)?,
            ..node.clone()
        }),
        EntityResult::Edge(edge) => EntityResult::Edge(Edge {
            properties: project_properties(&edge.properties, keys)?,
            ..edge.clone()
        }),
        other => other.clone(),
    })
}

fn project_properties(props: &PropertyMap, keys: &[&str]) -> Result<PropertyMap> {
    let mut projected = PropertyMapBuilder::new();
    for (index, key) in keys.iter().chain(&[NAMESPACE_KEY]).enumerate() {
        if keys.iter().take(index).any(|earlier| earlier == key) {
            continue;
        }
        if let Some(value) = props.get(key) {
            projected = projected.try_insert(key, value.clone())?;
        }
    }
    Ok(projected.build())
}

#[cfg(test)]
mod tests;
