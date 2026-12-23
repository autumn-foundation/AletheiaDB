//! Import of a history export: rebuilds each entity's valid-time slices (Issue #3990).
//!
//! A current-state file has one row per entity, so it cannot carry what was true before
//! the entity's last update. The history files can. Their still-recorded rows
//! (`transaction_to` is null) are the entity's slices: they partition its valid time
//! (ADR-0061). This module writes them in valid-time order: a create for the first
//! slice, a full replace for each later one, and a retraction when the last slice is
//! closed. `AS OF VALID_TIME` then answers as it did in the source database.
//!
//! Superseded rows are not imported. The target records its own transaction time, so it
//! cannot hold what the source believed at an earlier one.

use std::collections::HashSet;
use std::path::Path;

use super::super::parse::{Cell, Row, RowIter};
use super::super::{
    EdgeMapping, EdgePrepError, FailureMode, ImportError, Importer, NodeMapping, PreparedEdge,
    PreparedNode, RowError, UnresolvedEndpoint, extract_valid_time, prepare_edge, prepare_node,
};
use crate::api::export::{
    COL_ID, COL_STRUCTURAL, COL_TRANSACTION_TO, COL_VALID_FROM, COL_VALID_TO, META_ENTITY,
    META_MODE, MODE_HISTORY,
};
use crate::api::transaction::{WriteOps, WriteRequestOptions, WriteTransaction};
use crate::core::error::{Error, Result};
use crate::core::id::{EdgeId, NodeId};
use crate::core::property::PropertyValue;
use crate::core::provenance::Provenance;
use crate::core::temporal::Timestamp;

/// Summary of an [`Importer::history_from_parquet`] call.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct HistoryImportReport {
    /// Rows read from both files, superseded rows included.
    pub rows_read: usize,
    /// Nodes imported, retracted ones included.
    pub nodes_imported: usize,
    /// Valid-time slices written for those nodes.
    pub node_slices_imported: usize,
    /// Edges imported, retracted ones included.
    pub edges_imported: usize,
    /// Valid-time slices written for those edges.
    pub edge_slices_imported: usize,
    /// Nodes that the source database had deleted. They have no slice to import.
    pub deleted_nodes: usize,
    /// Edges that the source database had deleted. They have no slice to import.
    pub deleted_edges: usize,
    /// Edges not imported because the source database had deleted an endpoint. These
    /// never abort the import: the file is valid, but the edge has no node to attach to.
    pub orphaned_edges: Vec<UnresolvedEndpoint>,
    /// Bad rows (only populated in [`FailureMode::SkipAndReport`]). A bad row skips its
    /// whole entity, so an entity is never imported with a slice missing.
    pub skipped: Vec<RowError>,
    /// Edges with an endpoint that is not in the node file (only populated in
    /// [`FailureMode::SkipAndReport`]).
    pub unresolved_endpoints: Vec<UnresolvedEndpoint>,
}

/// One valid-time slice of an entity, ready to be written.
struct Slice<P> {
    row: usize,
    valid_from: Timestamp,
    /// `None` when the slice is open-ended.
    valid_to: Option<Timestamp>,
    prepared: P,
}

/// Entities waiting to be written, and how many slices they hold.
struct Batch<P> {
    entities: Vec<Vec<Slice<P>>>,
    slices: usize,
}

impl<P> Batch<P> {
    const fn new() -> Self {
        Batch {
            entities: Vec::new(),
            slices: 0,
        }
    }

    fn push(&mut self, slices: Vec<Slice<P>>) {
        self.slices += slices.len();
        self.entities.push(slices);
    }
}

impl Importer<'_> {
    /// Import a history export and rebuild the valid-time history of each node and edge
    /// (Issue #3990).
    ///
    /// `nodes` and `edges` are the files that
    /// [`node_history_to_parquet`](crate::api::export::Exporter::node_history_to_parquet)
    /// and
    /// [`edge_history_to_parquet`](crate::api::export::Exporter::edge_history_to_parquet)
    /// write. For any valid time, a read at the current transaction time gives the same
    /// answer as in the source database. This includes retracted entities.
    ///
    /// Rows are grouped on the `id` column, and the temporal columns have fixed names, so
    /// the mappings give only the label, the keys and the properties. Use `id` as the node
    /// key: the edge file refers to it.
    ///
    /// Both files go in one call because a retracted node must stay live until its edges
    /// are written.
    ///
    /// # What is not carried over
    ///
    /// - Superseded rows: the target has its own transaction time.
    /// - Entities that the source had deleted, and the edges that touch such a node (see
    ///   [`HistoryImportReport::orphaned_edges`]).
    /// - The exported provenance. As in every import,
    ///   [`ImportConfig::provenance`](super::super::ImportConfig::provenance) is stamped.
    ///
    /// # Atomicity
    ///
    /// Slices commit in batches of [`ImportConfig::batch_size`](super::super::ImportConfig::batch_size),
    /// and an entity's slices commit in separate transactions. After an error, discard the
    /// target database and start again.
    ///
    /// # Errors
    ///
    /// - A file is not a history export of the right kind, or predates the `structural`
    ///   column (Issue #3989) and so has slices missing.
    /// - A mapping sets a `valid_time_column`.
    /// - The rows of one entity are not contiguous.
    /// - A cell cannot be decoded. This aborts in both failure modes, because the entity
    ///   that the row belongs to is not known.
    /// - In [`FailureMode::Abort`], any other bad row or unresolved endpoint.
    pub fn history_from_parquet(
        &mut self,
        nodes: impl AsRef<Path>,
        node_mapping: NodeMapping,
        edges: Option<(&Path, EdgeMapping)>,
    ) -> Result<HistoryImportReport> {
        // Check both files before the first write.
        let node_file = HistoryFile::open(nodes.as_ref(), "node")?;
        let node_mapping = NodeMapping {
            valid_time_column: valid_from_column(node_mapping.valid_time_column.as_deref())?,
            ..node_mapping
        };
        let edges = edges
            .map(|(path, mapping)| {
                let mapping = EdgeMapping {
                    valid_time_column: valid_from_column(mapping.valid_time_column.as_deref())?,
                    ..mapping
                };
                Ok::<_, Error>((HistoryFile::open(path, "edge")?, mapping))
            })
            .transpose()?;

        let mut report = HistoryImportReport::default();
        let mut deleted_keys = HashSet::new();
        let retractions =
            self.import_node_history(node_file, &node_mapping, &mut deleted_keys, &mut report)?;
        if let Some((file, mapping)) = edges {
            self.import_edge_history(file, &mapping, &deleted_keys, &mut report)?;
        }

        let provenance = self.config.provenance.clone();
        for chunk in retractions.chunks(self.config.batch_size.max(1)) {
            self.db.write(|tx| {
                for &(id, valid_to) in chunk {
                    let _ = tx.retract_node_with_provenance(id, valid_to, provenance.clone())?;
                }
                Ok::<(), Error>(())
            })?;
        }
        Ok(report)
    }

    /// Write every node's slices. Returns the retractions, to run after the edges.
    fn import_node_history(
        &mut self,
        file: HistoryFile,
        mapping: &NodeMapping,
        deleted_keys: &mut HashSet<String>,
        report: &mut HistoryImportReport,
    ) -> Result<Vec<(NodeId, Timestamp)>> {
        let mut retractions = Vec::new();
        let mut batch = Batch::new();
        let name = file.name.clone();
        for entity in file.entities() {
            let rows = entity?;
            report.rows_read += rows.len();
            let slices = collect_slices(&rows, |row| prepare_node(row, mapping));
            match slices {
                Ok(slices) if slices.is_empty() => {
                    report.deleted_nodes += 1;
                    deleted_keys.extend(
                        rows.last()
                            .and_then(|row| row.get_str(&mapping.key_column).ok()),
                    );
                }
                Ok(slices) => batch.push(slices),
                Err(e) => self.skip_row(e, &name, report)?,
            }
            if batch.slices >= self.config.batch_size {
                self.commit_node_history(&mut batch, &mut retractions, report)?;
            }
        }
        self.commit_node_history(&mut batch, &mut retractions, report)?;
        Ok(retractions)
    }

    fn commit_node_history(
        &mut self,
        batch: &mut Batch<PreparedNode>,
        retractions: &mut Vec<(NodeId, Timestamp)>,
        report: &mut HistoryImportReport,
    ) -> Result<()> {
        let Batch { entities, slices } = std::mem::replace(batch, Batch::new());
        // The newest slice names the node, as a current-state file does.
        let tails: Vec<_> = entities
            .iter()
            .filter_map(|slices| slices.last())
            .map(|s| (s.prepared.key.clone(), s.valid_to))
            .collect();
        let provenance = self.config.provenance.as_ref();
        let ids = self.write_slices(
            entities,
            |tx, slice| {
                let node = slice.prepared;
                let options = slice_options(slice.valid_from, provenance);
                tx.create_node_with_options(&node.label, node.properties, options)
            },
            |tx, id, slice| {
                let node = slice.prepared;
                let options = slice_options(slice.valid_from, provenance);
                tx.replace_node_with_options(id, &node.label, node.properties, options)
            },
        )?;

        report.nodes_imported += ids.len();
        report.node_slices_imported += slices;
        for (id, (key, valid_to)) in ids.into_iter().zip(tails) {
            self.key_to_id.insert(key, id);
            retractions.extend(valid_to.map(|t| (id, t)));
        }
        Ok(())
    }

    fn import_edge_history(
        &self,
        file: HistoryFile,
        mapping: &EdgeMapping,
        deleted_keys: &HashSet<String>,
        report: &mut HistoryImportReport,
    ) -> Result<()> {
        let mut batch = Batch::new();
        let name = file.name.clone();
        for entity in file.entities() {
            let rows = entity?;
            report.rows_read += rows.len();
            let slices = collect_slices(&rows, |row| prepare_edge(&self.key_to_id, row, mapping));
            match slices {
                Ok(slices) if slices.is_empty() => report.deleted_edges += 1,
                Ok(slices) => batch.push(slices),
                Err(EdgePrepError::Row(e)) => self.skip_row(e, &name, report)?,
                Err(EdgePrepError::Unresolved(mut endpoint)) => {
                    endpoint.file = Some(name.clone());
                    if deleted_keys.contains(&endpoint.key) {
                        report.orphaned_edges.push(endpoint);
                    } else if self.config.failure_mode == FailureMode::Abort {
                        return Err(ImportError::UnresolvedEndpoint(endpoint).into());
                    } else {
                        report.unresolved_endpoints.push(endpoint);
                    }
                }
            }
            if batch.slices >= self.config.batch_size {
                self.commit_edge_history(&mut batch, report)?;
            }
        }
        self.commit_edge_history(&mut batch, report)
    }

    fn commit_edge_history(
        &self,
        batch: &mut Batch<PreparedEdge>,
        report: &mut HistoryImportReport,
    ) -> Result<()> {
        let Batch { entities, slices } = std::mem::replace(batch, Batch::new());
        let ends: Vec<_> = entities
            .iter()
            .map(|slices| slices.last().and_then(|s| s.valid_to))
            .collect();
        let provenance = self.config.provenance.as_ref();
        let ids: Vec<EdgeId> = self.write_slices(
            entities,
            |tx, slice| {
                let edge = slice.prepared;
                let options = slice_options(slice.valid_from, provenance);
                tx.create_edge_with_options(
                    edge.source,
                    edge.target,
                    &edge.label,
                    edge.properties,
                    options,
                )
            },
            |tx, id, slice| {
                let options = slice_options(slice.valid_from, provenance);
                tx.replace_edge_with_options(id, slice.prepared.properties, options)
            },
        )?;

        report.edges_imported += ids.len();
        report.edge_slices_imported += slices;
        let retractions: Vec<_> = ids
            .into_iter()
            .zip(ends)
            .filter_map(|(id, end)| Some((id, end?)))
            .collect();
        if retractions.is_empty() {
            return Ok(());
        }
        self.db.write(|tx| {
            for (id, valid_to) in retractions {
                let _ = tx.retract_edge_with_provenance(id, valid_to, provenance.cloned())?;
            }
            Ok::<(), Error>(())
        })
    }

    /// Write a batch of entities: one transaction creates them all from their first slice,
    /// then one transaction per round adds the next slice of each entity that has one.
    ///
    /// Slices of one entity cannot share a transaction. The later write would replace the
    /// earlier one in the buffer, and only the last slice would be recorded.
    fn write_slices<P, Id: Copy>(
        &self,
        entities: Vec<Vec<Slice<P>>>,
        create: impl Fn(&mut WriteTransaction, Slice<P>) -> Result<Id>,
        replace: impl Fn(&mut WriteTransaction, Id, Slice<P>) -> Result<()>,
    ) -> Result<Vec<Id>> {
        if entities.is_empty() {
            return Ok(Vec::new());
        }
        let mut pending: Vec<_> = entities.into_iter().map(Vec::into_iter).collect();
        let first: Vec<_> = pending.iter_mut().filter_map(Iterator::next).collect();
        let ids = self.db.write(|tx| {
            first
                .into_iter()
                .map(|slice| create(tx, slice))
                .collect::<Result<Vec<Id>>>()
        })?;
        loop {
            let round: Vec<_> = ids
                .iter()
                .zip(&mut pending)
                .filter_map(|(&id, slices)| Some((id, slices.next()?)))
                .collect();
            if round.is_empty() {
                return Ok(ids);
            }
            self.db.write(|tx| {
                round
                    .into_iter()
                    .try_for_each(|(id, slice)| replace(tx, id, slice))
            })?;
        }
    }

    /// Apply the failure mode to a bad row, which costs its whole entity.
    fn skip_row(
        &self,
        mut error: RowError,
        file: &str,
        report: &mut HistoryImportReport,
    ) -> Result<()> {
        error.file = Some(file.to_string());
        match self.config.failure_mode {
            FailureMode::Abort => Err(ImportError::Row(error).into()),
            FailureMode::SkipAndReport => {
                report.skipped.push(error);
                Ok(())
            }
        }
    }
}

fn slice_options(valid_from: Timestamp, provenance: Option<&Provenance>) -> WriteRequestOptions {
    let options = WriteRequestOptions::new().with_valid_from(valid_from);
    match provenance {
        Some(provenance) => options.with_provenance(provenance.clone()),
        None => options,
    }
}

/// The valid-time column of a history file, which the caller must not choose.
fn valid_from_column(requested: Option<&str>) -> Result<Option<String>> {
    match requested {
        Some(column) => Err(Error::other(format!(
            "a history import reads valid time from '{COL_VALID_FROM}' and '{COL_VALID_TO}'; \
             remove the valid-time column '{column}' from the mapping"
        ))),
        None => Ok(Some(COL_VALID_FROM.to_string())),
    }
}

/// Turn the still-recorded rows of an entity into slices in valid-time order. An entity
/// that the source database had deleted has none.
///
/// The slices of an entity have no gap and no overlap. A replace extends to the next
/// slice, so a gap would give the earlier slice a wrong end; it is an error instead.
fn collect_slices<P, E: From<RowError>>(
    rows: &[Row],
    prepare: impl Fn(&Row) -> std::result::Result<P, E>,
) -> std::result::Result<Vec<Slice<P>>, E> {
    let mut slices = Vec::new();
    for row in rows.iter().filter(|row| is_recorded(row)) {
        let valid_from = required_time(row, COL_VALID_FROM)?;
        let valid_to = extract_valid_time(row, &Some(COL_VALID_TO.to_string()))?;
        // Two updates in one microsecond leave a slice that is empty in the file, which
        // drops the logical clock. No valid time falls in it.
        if valid_to.is_some_and(|end| end <= valid_from) {
            continue;
        }
        slices.push(Slice {
            row: row.index,
            valid_from,
            valid_to,
            prepared: prepare(row)?,
        });
    }
    slices.sort_by_key(|s| s.valid_from);
    for pair in slices.windows(2) {
        if pair[0].valid_to != Some(pair[1].valid_from) {
            return Err(RowError::new(
                pair[1].row,
                format!(
                    "'{COL_VALID_FROM}' is not the '{COL_VALID_TO}' of the entity's previous \
                     recorded slice (row {}); the file has a row missing or changed",
                    pair[0].row
                ),
            )
            .into());
        }
    }
    Ok(slices)
}

impl From<RowError> for EdgePrepError {
    fn from(e: RowError) -> Self {
        EdgePrepError::Row(e)
    }
}

fn required_time(row: &Row, column: &str) -> std::result::Result<Timestamp, RowError> {
    extract_valid_time(row, &Some(column.to_string()))?
        .ok_or_else(|| RowError::new(row.index, format!("column '{column}' is empty")))
}

/// A checked history file.
struct HistoryFile {
    name: String,
    rows: RowIter,
}

impl HistoryFile {
    fn open(path: &Path, entity: &str) -> Result<Self> {
        let name = path.display().to_string();
        let builder = super::open(path)?;
        if super::metadata_value(&builder, META_MODE) != Some(MODE_HISTORY)
            || super::metadata_value(&builder, META_ENTITY) != Some(entity)
        {
            return Err(Error::other(format!(
                "{name} is not an AletheiaDB {entity} history export"
            )));
        }
        for column in [COL_ID, COL_VALID_FROM, COL_VALID_TO, COL_TRANSACTION_TO] {
            if builder.schema().field_with_name(column).is_err() {
                return Err(Error::other(format!("{name} has no '{column}' column")));
            }
        }
        // Issue #3989 added this column and the carry-forward slices together.
        if builder.schema().field_with_name(COL_STRUCTURAL).is_err() {
            return Err(Error::other(format!(
                "{name} has no '{COL_STRUCTURAL}' column, so an older version wrote it without \
                 the valid-time slices; export the history again with this version"
            )));
        }
        Ok(HistoryFile {
            rows: super::rows_from(builder, path)?,
            name,
        })
    }

    fn entities(self) -> Entities {
        Entities {
            file: self.name,
            rows: self.rows.peekable(),
            seen: HashSet::new(),
        }
    }
}

/// Groups the rows of a history file by entity. The exporter writes the rows of an
/// entity together, so only one entity is in memory at a time.
struct Entities {
    file: String,
    rows: std::iter::Peekable<RowIter>,
    seen: HashSet<i64>,
}

impl Entities {
    fn error(&self, row: usize, message: String) -> Error {
        let mut error = RowError::new(row, message);
        error.file = Some(self.file.clone());
        ImportError::Row(error).into()
    }

    fn read_entity(&mut self, first: Row) -> Result<Vec<Row>> {
        let id = self.entity_id(&first)?;
        if !self.seen.insert(id) {
            return Err(self.error(
                first.index,
                format!(
                    "the rows of '{COL_ID}' {id} are not together; sort the file on '{COL_ID}'"
                ),
            ));
        }
        let mut entity = vec![first];
        // An unreadable row ends the group here. The next call reports it.
        while let Some(Ok(row)) = self
            .rows
            .next_if(|row| matches!(row, Ok(row) if int_cell(row, COL_ID) == Some(id)))
        {
            entity.push(row);
        }
        Ok(entity)
    }

    fn entity_id(&self, row: &Row) -> Result<i64> {
        int_cell(row, COL_ID)
            .ok_or_else(|| self.error(row.index, format!("column '{COL_ID}' is not an integer")))
    }
}

impl Iterator for Entities {
    type Item = Result<Vec<Row>>;

    fn next(&mut self) -> Option<Self::Item> {
        let row = match self.rows.next()? {
            Ok(row) => row,
            Err(e) => return Some(Err(e.into())),
        };
        Some(self.read_entity(row))
    }
}

fn int_cell(row: &Row, column: &str) -> Option<i64> {
    match row.cells.get(column) {
        Some(Cell::Native(PropertyValue::Int(i))) => Some(*i),
        _ => None,
    }
}

/// `true` when the source database still believed this row at export time.
fn is_recorded(row: &Row) -> bool {
    matches!(
        row.cells.get(COL_TRANSACTION_TO),
        Some(Cell::Native(PropertyValue::Null))
    )
}

#[cfg(test)]
mod tests;
