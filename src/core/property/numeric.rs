//! Exact comparison of an integer with a float.
//!
//! The query languages compare numbers by value across `Int` and `Float`
//! (openCypher: `1 = 1.0` is true). `i64 as f64` rounds above 2^53, so a
//! compare after that cast is not an equivalence: 2^53 and 2^53 + 1 would both
//! equal the float 2^53. These functions never round, so equality stays
//! transitive and an equality index can key on it.

use super::PropertyValue;
use std::cmp::Ordering;

/// 2^63, the first float above every `i64`. `-TWO_POW_63` is `i64::MIN`.
const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;

/// Compare `int` with `float` by exact value. `None` if `float` is NaN.
#[allow(clippy::cast_possible_truncation)] // in range, checked first
pub(crate) fn cmp_int_float(int: i64, float: f64) -> Option<Ordering> {
    if float.is_nan() {
        return None;
    }
    if float >= TWO_POW_63 {
        return Some(Ordering::Less);
    }
    if float < -TWO_POW_63 {
        return Some(Ordering::Greater);
    }
    // `as` truncates toward zero. On a tie, the dropped fraction decides.
    let by_whole = int.cmp(&(float as i64));
    Some(by_whole.then_with(|| 0.0_f64.partial_cmp(&float.fract()).unwrap_or(by_whole)))
}

/// The integer with the same value as `float`, if there is one.
#[allow(clippy::cast_possible_truncation)] // the compare rejects a changed value
pub(crate) fn float_to_int(float: f64) -> Option<i64> {
    let int = float as i64;
    (cmp_int_float(int, float) == Some(Ordering::Equal)).then_some(int)
}

/// The float with the same value as `int`, if there is one.
#[allow(clippy::cast_precision_loss)] // the compare rejects a rounded value
pub(crate) fn int_to_float(int: i64) -> Option<f64> {
    let float = int as f64;
    (cmp_int_float(int, float) == Some(Ordering::Equal)).then_some(float)
}

/// `=` as the query languages define it: numbers compare by value across
/// `Int` and `Float`; every other pair uses [`PropertyValue`]'s `==`, which is
/// type-strict.
pub(crate) fn query_eq(a: &PropertyValue, b: &PropertyValue) -> bool {
    match (a, b) {
        (PropertyValue::Int(i), PropertyValue::Float(f))
        | (PropertyValue::Float(f), PropertyValue::Int(i)) => {
            cmp_int_float(*i, *f) == Some(Ordering::Equal)
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests;
