//! Sentinel: The Semantic Firewall 🛡️
//!
//! A semantic validation layer that inspects incoming data (PropertyMaps)
//! and enforces rules based on vector similarity, logic, or other properties.
//!
//! # The Hook
//! "Your database doesn't just store data; it understands it. Sentinel blocks toxic content,
//! off-topic inserts, or logical contradictions *before* they enter the system."
//!
//! # Example
//!
//! ```rust,no_run
//! use aletheiadb::experimental::sentinel::{Sentinel, VectorBanRule, SemanticRule};
//! use aletheiadb::core::property::PropertyMapBuilder;
//!
//! let mut sentinel = Sentinel::new();
//!
//! // Rule: Ban anything semantically similar to "Hate Speech" (vector: [1.0, 0.0])
//! let mut ban_rule = VectorBanRule::new("embedding", 0.9);
//! ban_rule.add_banned_vector(vec![1.0, 0.0]).unwrap();
//! sentinel.add_rule(Box::new(ban_rule));
//!
//! // This should fail validation
//! let toxic_props = PropertyMapBuilder::new()
//!     .insert_vector("embedding", &[0.95, 0.1])
//!     .build();
//!
//! assert!(sentinel.validate(&toxic_props).is_err());
//! ```

use crate::core::error::{Error, Result, StorageError};
use crate::core::property::PropertyMap;
use crate::core::vector::cosine_similarity;

/// A rule that validates a PropertyMap.
pub trait SemanticRule {
    /// Validate the given properties.
    /// Returns Ok if valid, Err with a reason if invalid.
    fn validate(&self, props: &PropertyMap) -> Result<()>;
}

/// The Sentinel validates data against a set of rules.
pub struct Sentinel {
    rules: Vec<Box<dyn SemanticRule>>,
}

impl Sentinel {
    /// Create a new Sentinel with no rules.
    pub fn new() -> Self {
        Self { rules: Vec::new() }
    }

    /// Add a rule to the Sentinel.
    pub fn add_rule(&mut self, rule: Box<dyn SemanticRule>) {
        self.rules.push(rule);
    }

    /// Validate a PropertyMap against all rules.
    pub fn validate(&self, props: &PropertyMap) -> Result<()> {
        for rule in &self.rules {
            rule.validate(props)?;
        }
        Ok(())
    }
}

impl Default for Sentinel {
    fn default() -> Self {
        Self::new()
    }
}

/// A rule that bans vectors similar to a set of forbidden vectors.
pub struct VectorBanRule {
    /// The name of the vector property to check.
    pub property_name: String,
    /// The similarity threshold (0.0 to 1.0).
    /// If similarity > threshold, the validation fails.
    pub threshold: f32,
    /// List of banned vectors.
    banned_vectors: Vec<Vec<f32>>,
}

impl VectorBanRule {
    /// Create a new VectorBanRule.
    pub fn new(property_name: impl Into<String>, threshold: f32) -> Self {
        Self {
            property_name: property_name.into(),
            threshold,
            banned_vectors: Vec::new(),
        }
    }

    /// Add a banned vector to the rule.
    pub fn add_banned_vector(&mut self, vector: Vec<f32>) -> Result<()> {
        const MAX_BANNED_VECTORS_PER_RULE: usize = 1_000;
        if self.banned_vectors.len() >= MAX_BANNED_VECTORS_PER_RULE {
            return Err(Error::Storage(StorageError::CapacityExceeded {
                resource: "VectorBanRule.banned_vectors".to_string(),
                current: self.banned_vectors.len(),
                limit: MAX_BANNED_VECTORS_PER_RULE,
            }));
        }
        self.banned_vectors.push(vector);
        Ok(())
    }
}

impl SemanticRule for VectorBanRule {
    fn validate(&self, props: &PropertyMap) -> Result<()> {
        // If the property doesn't exist or isn't a vector, we skip validation (or should we fail?)
        // Let's be lenient: if no vector is provided, the rule doesn't apply.
        // Unless it's a required field, which is a different rule (SchemaRule).
        let val = match props.get(&self.property_name) {
            Some(v) => v,
            None => return Ok(()),
        };

        let vec = match val.as_vector() {
            Some(v) => v,
            None => return Ok(()), // Not a vector, ignore
        };

        for banned in &self.banned_vectors {
            // Note: cosine_similarity handles dimension mismatch by returning Error
            match cosine_similarity(vec, banned) {
                Ok(similarity) => {
                    if !similarity.is_finite() {
                        // Reject non-finite similarity as a potential bypass attempt
                        return Err(Error::other(format!(
                            "Vector property '{}' similarity check resulted in non-finite value (NaN/Inf)",
                            self.property_name
                        )));
                    }

                    if similarity > self.threshold {
                        return Err(Error::other(format!(
                            "Vector property '{}' is too similar to a banned vector (similarity: {:.4} > {:.4})",
                            self.property_name, similarity, self.threshold
                        )));
                    }
                }
                Err(_) => {
                    // Dimension mismatch or other error in calculation.
                    // For now, we ignore this mismatch and continue checking others,
                    // assuming the banned vector might be from a different space.
                    // Ideally, we might want to enforce dimension matching if configured.
                    continue;
                }
            }
        }

        Ok(())
    }
}

/// A rule that enforces a logical condition on a numeric property.
/// e.g. "age >= 18"
pub struct NumericRangeRule {
    /// The property to check.
    pub property_name: String,
    /// Minimum allowed value (inclusive).
    pub min: Option<f64>,
    /// Maximum allowed value (inclusive).
    pub max: Option<f64>,
}

impl NumericRangeRule {
    /// Create a new NumericRangeRule for the given property.
    pub fn new(property_name: impl Into<String>) -> Self {
        Self {
            property_name: property_name.into(),
            min: None,
            max: None,
        }
    }

    /// Set the minimum allowed value.
    pub fn min(mut self, min: f64) -> Self {
        self.min = Some(min);
        self
    }

    /// Set the maximum allowed value.
    pub fn max(mut self, max: f64) -> Self {
        self.max = Some(max);
        self
    }
}

impl SemanticRule for NumericRangeRule {
    fn validate(&self, props: &PropertyMap) -> Result<()> {
        let val = match props.get(&self.property_name) {
            Some(v) => v,
            None => return Ok(()),
        };

        // Try to get as float, then int
        let num = if let Some(f) = val.as_float() {
            f
        } else if let Some(i) = val.as_int() {
            i as f64
        } else {
            return Ok(()); // Not a number
        };

        if !num.is_finite() {
            return Err(Error::other(format!(
                "Property '{}' value is not finite (NaN or Inf)",
                self.property_name
            )));
        }

        if let Some(min) = self.min
            && num < min
        {
            return Err(Error::other(format!(
                "Property '{}' value is less than minimum {}",
                self.property_name, min
            )));
        }

        if let Some(max) = self.max
            && num > max
        {
            return Err(Error::other(format!(
                "Property '{}' value is greater than maximum {}",
                self.property_name, max
            )));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests;
