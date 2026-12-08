//! `CountIterator`: one row holding the input's row count, and the input's
//! first error instead of a partial count.

use super::*;
use crate::core::error::{Error, QueryError};

struct Rows(std::vec::IntoIter<Result<QueryRow>>);

impl ResultIterator for Rows {
    fn next(&mut self) -> Option<Result<QueryRow>> {
        self.0.next()
    }
}

fn rows(n: u64) -> Rows {
    Rows(
        (1..=n)
            .map(|i| {
                Ok(QueryRow::from_entity(EntityResult::NodeId(
                    NodeId::new(i).unwrap(),
                )))
            })
            .collect::<Vec<_>>()
            .into_iter(),
    )
}

fn count_of(row: &QueryRow) -> Option<&PropertyValue> {
    row.columns
        .as_ref()?
        .iter()
        .find(|(name, _)| name == "count")
        .map(|(_, v)| v)
}

#[test]
fn count_yields_one_row_with_the_input_size() {
    let mut it = CountIterator::new(Box::new(rows(3)));
    assert_eq!(it.size_hint(), (1, Some(1)));
    let row = it.next().expect("one row").expect("ok");
    assert_eq!(count_of(&row), Some(&PropertyValue::Int(3)));
    assert!(it.next().is_none());
    assert_eq!(it.size_hint(), (0, Some(0)));
}

#[test]
fn count_of_an_empty_input_is_zero() {
    let mut it = CountIterator::new(Box::new(rows(0)));
    let row = it.next().expect("one row").expect("ok");
    assert_eq!(count_of(&row), Some(&PropertyValue::Int(0)));
}

#[test]
fn count_surfaces_the_input_error() {
    let failing = Rows(
        vec![
            Ok(QueryRow::from_entity(EntityResult::NodeId(
                NodeId::new(1).unwrap(),
            ))),
            Err(Error::Query(QueryError::SyntaxError {
                message: "boom".to_string(),
            })),
        ]
        .into_iter(),
    );
    let mut it = CountIterator::new(Box::new(failing));
    let err = it
        .next()
        .expect("one item")
        .expect_err("error passes through");
    assert!(err.to_string().contains("boom"), "{err}");
    assert!(it.next().is_none());
}
