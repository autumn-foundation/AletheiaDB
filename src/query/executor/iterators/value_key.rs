//! [`ValueKey`]: the one identity that grouping and `DISTINCT` use for a value.

use crate::core::property::PropertyValue;
use std::sync::Arc;

/// A hashable, `Eq` projection of a property value, used for grouping keys and
/// for every kind of `DISTINCT` (Issue #4076).
///
/// Two values have the same key when openCypher calls them equivalent:
///
/// - An integral float equals the same integer: `2.0` and `2`.
/// - `-0.0` equals `0.0`, and `NaN` equals `NaN`.
/// - An absent value equals null.
/// - Lists compare element by element with these rules.
///
/// A string or a byte array shares the property's allocation, so building a
/// key for a row copies no text.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) enum ValueKey {
    Null,
    Bool(bool),
    Int(i64),
    /// The bits of a float that no `i64` equals.
    Float(u64),
    Str(Arc<str>),
    Bytes(Arc<[u8]>),
    List(Vec<ValueKey>),
    /// The bits of each component.
    Vector(Vec<u32>),
    /// Any other value, by its debug representation.
    Other(String),
}

impl ValueKey {
    pub(crate) fn from_property(value: Option<&PropertyValue>) -> Self {
        value.map_or(ValueKey::Null, Self::new)
    }

    pub(crate) fn new(value: &PropertyValue) -> Self {
        match value {
            PropertyValue::Null => ValueKey::Null,
            PropertyValue::Bool(b) => ValueKey::Bool(*b),
            PropertyValue::Int(i) => ValueKey::Int(*i),
            PropertyValue::Float(f) => Self::float_key(*f),
            PropertyValue::String(s) => ValueKey::Str(Arc::clone(s)),
            PropertyValue::Bytes(b) => ValueKey::Bytes(Arc::clone(b)),
            PropertyValue::Array(items) => ValueKey::List(items.iter().map(Self::new).collect()),
            PropertyValue::Vector(v) => ValueKey::Vector(v.iter().map(|x| f32_bits(*x)).collect()),
            other => ValueKey::Other(format!("{other:?}")),
        }
    }

    fn float_key(f: f64) -> Self {
        // `i64::MAX as f64` rounds up to 2^63, which is not an `i64`.
        if f.fract() == 0.0 && f >= i64::MIN as f64 && f < i64::MAX as f64 {
            // `-0.0` becomes `0` here.
            ValueKey::Int(f as i64)
        } else if f.is_nan() {
            ValueKey::Float(f64::NAN.to_bits())
        } else {
            ValueKey::Float(f.to_bits())
        }
    }
}

/// The bits of `x`, with one pattern for both zeros and one for every NaN.
fn f32_bits(x: f32) -> u32 {
    if x == 0.0 {
        0
    } else if x.is_nan() {
        f32::NAN.to_bits()
    } else {
        x.to_bits()
    }
}

#[cfg(test)]
mod tests;
