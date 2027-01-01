//! The integration test binary (ADR-0071 D2, Phase 4 of
//! `docs/plans/2026-12-01-workspace-reorganization.md`).
//!
//! Every file in `tests/integration/` is one module here, so `cargo test`
//! links the library into this binary once instead of once per file. A new
//! integration test goes here as a module, not as a new `tests/*.rs` file:
//! `tests/module_layout.rs` caps the number of top-level test binaries and
//! fails if a file in this directory has no `mod` line.

mod aql_as_of_deleted_edge;
mod aql_as_of_property_filter;
mod aql_count;
mod aql_return_variables;
mod aql_similarity_metric;
mod aql_where_node_scope;
#[cfg(all(feature = "audit-export", feature = "mcp-server"))]
mod audit_text_forgery;
mod cascade_same_transaction;
#[cfg(feature = "cypher")]
mod cypher_pattern_end_index;
#[cfg(feature = "cypher")]
mod cypher_vector_paging;
mod encrypted_open_key;
mod history_flush;
mod incremental_saves;
mod looped_history_reopen;
mod newer_files_refused;
#[cfg(feature = "cypher")]
mod order_by_alias;
mod ordered_property_index;
mod orphaned_edge_reads;
mod pattern_end_index;
mod persist_on_shutdown;
mod query_float_equality;
mod query_node_labels;
mod query_null_semantics;
mod query_range_comparisons;
mod relationship_rows;
mod release_compat;
mod replica_changefeed;
mod replica_restart_constraints;
mod scoped_label_listing;
mod scoped_similarity;
mod scoped_traverse_deleted_edge;
mod single_writer_lock;
mod sql_edges_time_travel;
mod sql_guide;
mod sql_match_aliases;
mod sql_table_labels;
mod temporal_adjacency_reopen;
mod temporal_vector_anchor_snapshots;
mod torn_vector_index_save;
mod version_id_seed_reopen;
mod wal_config_reopen;
mod wal_retention;
mod warden_chain_derived_indexes;
mod warden_chain_unsealed_state;
#[cfg(feature = "audit-export")]
mod warden_crypto_shred_writes;
mod warden_read_interning;
mod warden_window_limits;
