//! The order `ORDER BY`, `min` and `max` put property values in.
//!
//! [`PropertyValue::total_order`] is a total order over every variant, as a
//! sort needs: `slice::sort_by` may panic when its comparator is not one. It
//! follows openCypher orderability. Ascending: lists, vectors, byte arrays,
//! strings, booleans, numbers, null.
//!
//! This is not the order of `WHERE`. There, `1 < 'a'` has no answer (null).

use super::PropertyValue;
use std::cmp::Ordering;
use std::sync::Arc;

impl PropertyValue {
    /// Order two values of any types.
    ///
    /// - Values of different types order by type; `Int` and `Float` are one
    ///   type and compare by exact numeric value.
    /// - `NaN` equals itself and is above every other number. `-0.0` equals
    ///   `0.0`.
    /// - Lists compare element by element; a list is above its own prefixes.
    pub(crate) fn total_order(&self, other: &Self) -> Ordering {
        match (self, other) {
            (PropertyValue::Array(a), PropertyValue::Array(b)) => cmp_arrays(a, b),
            _ => cmp_flat(self, other),
        }
    }

    /// Order two `ORDER BY` keys. A missing key and a stored null are the
    /// same null: last when ascending, first when descending.
    pub(crate) fn sort_key_order(a: Option<&Self>, b: Option<&Self>, descending: bool) -> Ordering {
        let a = a.filter(|v| !v.is_null());
        let b = b.filter(|v| !v.is_null());
        let ord = match (a, b) {
            (Some(a), Some(b)) => a.total_order(b),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        };
        if descending { ord.reverse() } else { ord }
    }

    /// The position of this value's type in the order.
    const fn type_rank(&self) -> u8 {
        match self {
            PropertyValue::Array(_) => 0,
            PropertyValue::Vector(_) => 1,
            PropertyValue::SparseVector(_) => 2,
            PropertyValue::Bytes(_) => 3,
            PropertyValue::String(_) => 4,
            PropertyValue::Bool(_) => 5,
            PropertyValue::Int(_) | PropertyValue::Float(_) => 6,
            PropertyValue::Null => 7,
        }
    }
}

/// Order two values without looking inside arrays: two arrays are `Equal`.
fn cmp_flat(a: &PropertyValue, b: &PropertyValue) -> Ordering {
    match (a, b) {
        (PropertyValue::Int(x), PropertyValue::Int(y)) => x.cmp(y),
        (PropertyValue::Float(x), PropertyValue::Float(y)) => cmp_floats(*x, *y),
        (PropertyValue::Int(x), PropertyValue::Float(y)) => cmp_int_float(*x, *y),
        (PropertyValue::Float(x), PropertyValue::Int(y)) => cmp_int_float(*y, *x).reverse(),
        (PropertyValue::String(x), PropertyValue::String(y)) => x.cmp(y),
        (PropertyValue::Bool(x), PropertyValue::Bool(y)) => x.cmp(y),
        (PropertyValue::Bytes(x), PropertyValue::Bytes(y)) => x.cmp(y),
        (PropertyValue::Vector(x), PropertyValue::Vector(y)) => cmp_components(x, y),
        (PropertyValue::SparseVector(x), PropertyValue::SparseVector(y)) => x
            .dimension()
            .cmp(&y.dimension())
            .then_with(|| x.indices().cmp(y.indices()))
            .then_with(|| cmp_components(x.values(), y.values())),
        _ => a.type_rank().cmp(&b.type_rank()),
    }
}

/// Order two arrays. Nested arrays go on a work stack, not the call stack: an
/// array built in code can nest deep enough to overflow it.
fn cmp_arrays(a: &Arc<Vec<PropertyValue>>, b: &Arc<Vec<PropertyValue>>) -> Ordering {
    if Arc::ptr_eq(a, b) {
        return Ordering::Equal;
    }
    let mut stack = vec![(a.as_slice(), b.as_slice())];
    while let Some((a, b)) = stack.pop() {
        let ((x, a), (y, b)) = match (a.split_first(), b.split_first()) {
            (Some(a), Some(b)) => (a, b),
            (None, None) => continue,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
        };
        // The rest of this pair waits until its first elements are compared.
        stack.push((a, b));
        match (x, y) {
            (PropertyValue::Array(x), PropertyValue::Array(y)) => {
                if !Arc::ptr_eq(x, y) {
                    stack.push((x, y));
                }
            }
            _ => match cmp_flat(x, y) {
                Ordering::Equal => {}
                ord => return ord,
            },
        }
    }
    Ordering::Equal
}

/// Order two vectors component by component, then by length.
fn cmp_components(a: &[f32], b: &[f32]) -> Ordering {
    a.iter()
        .zip(b)
        .map(|(x, y)| cmp_floats(f64::from(*x), f64::from(*y)))
        .find(|ord| ord.is_ne())
        .unwrap_or_else(|| a.len().cmp(&b.len()))
}

fn cmp_floats(a: f64, b: f64) -> Ordering {
    // Only a NaN has no order: compare which side is one.
    a.partial_cmp(&b)
        .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
}

/// Order an integer and a float by exact value.
///
/// Converting the integer to `f64` rounds it above 2^53. Then 2^53 and
/// 2^53 + 1 both equal the float 2^53 but not each other, which is not a
/// total order.
fn cmp_int_float(int: i64, float: f64) -> Ordering {
    /// 2^63: the first float above every `i64`. Its negation is `i64::MIN`.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if float.is_nan() || float >= LIMIT {
        return Ordering::Less;
    }
    if float < -LIMIT {
        return Ordering::Greater;
    }
    // In range, so the cast is exact.
    let whole = float.trunc();
    int.cmp(&(whole as i64))
        .then_with(|| cmp_floats(0.0, float - whole))
}

#[cfg(test)]
mod tests;
