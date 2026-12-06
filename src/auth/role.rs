//! Roles and access classes for RBAC (Issue #3350).

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// The category of access an operation requires.
///
/// Every API surface operation is classified into exactly one access class;
/// [`Role::allows`] decides whether a role may perform it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessClass {
    /// Read the graph (lookups, traversals, read-only queries).
    Read,
    /// Mutate the graph (create/update/delete, mutating queries).
    Write,
    /// Manage credentials and server administration.
    Admin,
    /// Liveness/health/metrics probes.
    Metrics,
}

impl fmt::Display for AccessClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read => f.write_str("read"),
            Self::Write => f.write_str("write"),
            Self::Admin => f.write_str("admin"),
            Self::Metrics => f.write_str("metrics"),
        }
    }
}

/// Error returned when parsing an unknown role string.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown role '{0}': expected one of admin, writer, reader, metrics")]
pub struct RoleParseError(pub String);

/// A principal's role, deciding which [`AccessClass`]es it may exercise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Full access: read, write, admin, metrics.
    Admin,
    /// Read + write + metrics; no credential management.
    Writer,
    /// Read + metrics only.
    Reader,
    /// Metrics only (health probes, monitoring agents).
    Metrics,
}

impl Role {
    /// Whether this role may exercise the given access class.
    ///
    /// | Role    | Read | Write | Admin | Metrics |
    /// |---------|------|-------|-------|---------|
    /// | Admin   | yes  | yes   | yes   | yes     |
    /// | Writer  | yes  | yes   | no    | yes     |
    /// | Reader  | yes  | no    | no    | yes     |
    /// | Metrics | no   | no    | no    | yes     |
    #[must_use]
    pub fn allows(self, class: AccessClass) -> bool {
        match self {
            Self::Admin => true,
            Self::Writer => matches!(
                class,
                AccessClass::Read | AccessClass::Write | AccessClass::Metrics
            ),
            Self::Reader => matches!(class, AccessClass::Read | AccessClass::Metrics),
            Self::Metrics => matches!(class, AccessClass::Metrics),
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Admin => f.write_str("admin"),
            Self::Writer => f.write_str("writer"),
            Self::Reader => f.write_str("reader"),
            Self::Metrics => f.write_str("metrics"),
        }
    }
}

impl FromStr for Role {
    type Err = RoleParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "admin" => Ok(Self::Admin),
            "writer" => Ok(Self::Writer),
            "reader" => Ok(Self::Reader),
            "metrics" => Ok(Self::Metrics),
            other => Err(RoleParseError(other.to_string())),
        }
    }
}

#[cfg(test)]
mod tests;
