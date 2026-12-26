//! SQL:2011 Temporal Syntax Support for AletheiaDB
//!
//! This module provides SQL query language support with SQL:2011 temporal extensions,
//! enabling developers to query the database using familiar SQL syntax while maintaining
//! full bi-temporal capabilities.
//!
//! # Feature Flag
//!
//! This module is only available when the `sql` feature is enabled:
//!
//! ```toml
//! [dependencies]
//! aletheiadb = { version = "0.5", features = ["sql"] }
//! ```
//!
//! # Architecture
//!
//! ```text
//! SQL String → [sqlparser] → SQL AST → [SqlConverter] → Query → [Planner] → Results
//! ```
//!
//! # Quick Start
//!
//! ```rust,ignore
//! use aletheiadb::sql::parse_sql;
//!
//! // Basic query
//! let query = parse_sql("SELECT * FROM nodes WHERE label = 'Person' LIMIT 10")?;
//!
//! // Temporal query (SQL:2011)
//! let query = parse_sql(
//!     "SELECT * FROM nodes FOR SYSTEM_TIME AS OF TIMESTAMP '2024-01-15 10:00:00'"
//! )?;
//! ```
//!
//! # Supported Syntax
//!
//! ## Phase 1: Basic SQL
//! - `SELECT` with column projection
//! - `FROM nodes` / `FROM edges` table references, in any case
//! - `FROM Person` reads the nodes with the label `Person`. Labels are
//!   case-sensitive. Quote a label that is not an identifier: `FROM "Order Line"`
//! - `WHERE` with comparison and logical operators
//! - `ORDER BY` with ASC/DESC
//! - `LIMIT` and `OFFSET`
//!
//! ## Phase 2: Temporal Extensions (SQL:2011)
//! - `FOR SYSTEM_TIME AS OF timestamp` - Point-in-time query
//! - `FOR SYSTEM_TIME BETWEEN t1 AND t2` - Time range query
//! - `FOR VALID_TIME AS OF timestamp` - Valid time query
//!
//! ## Phase 3: Graph Extensions
//! - `MATCH (source)-[:EDGE_TYPE*1..3]->(target)` - Path traversal
//!
//! In a `MATCH` query, `alias.column` reads the node that the alias names, in
//! `WHERE`, `ORDER BY` and `SELECT`. The table is the first node of the first
//! pattern. `*` and a column without an alias read the last node. A later
//! `MATCH` starts at any node already bound and binds a new one. A `WHERE`
//! condition reads one node: join conditions on different nodes with `AND`.
//!
//! ## Phase 4: Vector Extensions
//! - `ORDER BY embedding <=> '[0.1, 0.2, ...]'::vector LIMIT 10` - k-NN search
//! - `FROM KNN('table', 'embedding', $query, 10)` - the 10 nearest rows of a table
//! - `WHERE SIMILAR_TO(embedding, $query, 0.8)` - similarity filter
//!
//! `ORDER BY` a distance ranks the rows of the table that pass `WHERE`, and then
//! `LIMIT` applies (10 rows without a `LIMIT`). Without a `WHERE` the vector
//! index answers it. With one, every row that passes is read and scored.
//! `WHERE` after `KNN(...)` filters the rows that `KNN` found.

mod converter;
mod error;
mod match_parser;
mod match_query;
mod parser;
mod temporal;
mod temporal_parser;
mod vector_parser;

pub use converter::{SqlConverter, SqlParameterValue, parse_sql, parse_sql_with_params};
pub use error::SqlError;
pub use parser::SqlParser;
pub use temporal::TemporalClause;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod rejection_tests;
