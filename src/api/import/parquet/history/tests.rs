//! Round trip through the history files: the target database must answer every
//! valid-time read as the source does (Issue #3990).

use std::path::PathBuf;
use std::sync::Arc;

use arrow::array::{Array, ArrayRef, Int64Array, RecordBatch, TimestampMicrosecondArray};
use parquet::arrow::ArrowWriter;
use tempfile::TempDir;

use super::*;
use crate::api::import::{ColumnType, ImportConfig, LabelSource};
use crate::core::property::{PropertyMap, PropertyMapBuilder};
use crate::core::temporal::time;
use crate::db::AletheiaDB;
use crate::test_utils::create_test_db;

const Y2000: i64 = 946_684_800;
const YEAR: i64 = 31_557_600;

fn year(y: i64) -> Timestamp {
    time::from_secs(Y2000 + (y - 2000) * YEAR)
}

fn k(value: i64) -> PropertyMap {
    PropertyMapBuilder::new().insert("k", value).build()
}

fn node_mapping() -> NodeMapping {
    NodeMapping::new(LabelSource::column("label"), "id").property_same("k", ColumnType::Int)
}

fn edge_mapping() -> EdgeMapping {
    EdgeMapping::new(LabelSource::column("edge_type"), "source_key", "target_key")
        .property_same("k", ColumnType::Int)
}

struct Files {
    _dir: TempDir,
    nodes: PathBuf,
    edges: PathBuf,
}

fn export(db: &AletheiaDB) -> Files {
    let dir = TempDir::new().unwrap();
    let nodes = dir.path().join("x.node_history.parquet");
    let edges = dir.path().join("x.edge_history.parquet");
    db.export().node_history_to_parquet(&nodes).unwrap();
    db.export().edge_history_to_parquet(&edges).unwrap();
    Files {
        _dir: dir,
        nodes,
        edges,
    }
}

fn create_node(db: &AletheiaDB, value: i64, from: Timestamp) -> NodeId {
    db.write(|tx| tx.create_node_with_valid_time("Fact", k(value), Some(from)))
        .unwrap()
}

fn update_node(db: &AletheiaDB, id: NodeId, value: i64, from: Timestamp) {
    db.write(|tx| tx.update_node_with_valid_time(id, k(value), Some(from)))
        .unwrap();
}

/// What a node read at a valid time shows: the label and the properties.
fn node_as_of(db: &AletheiaDB, id: NodeId, at: Timestamp) -> Option<(String, PropertyMap)> {
    let node = db.get_node_at_time(id, at, time::now()).ok()?;
    let label = crate::core::interning::GLOBAL_INTERNER
        .resolve_with(node.label, |s| s.to_string())
        .unwrap();
    Some((label, node.properties.clone()))
}

/// Every half year from before the first fact to after the last.
fn probes() -> impl Iterator<Item = Timestamp> {
    (0..60).map(|half| time::from_secs(Y2000 - YEAR + half * YEAR / 2))
}

fn assert_same_node(from: &AletheiaDB, a: NodeId, to: &AletheiaDB, b: NodeId) {
    for at in probes() {
        assert_eq!(node_as_of(to, b, at), node_as_of(from, a, at), "at {at:?}");
    }
    assert_eq!(from.get_node(a).is_ok(), to.get_node(b).is_ok(), "liveness");
}

fn imported(importer: &Importer<'_>, id: NodeId) -> NodeId {
    importer.resolve_key(&id.as_u64().to_string()).unwrap()
}

#[test]
fn reads_before_the_last_update_survive() {
    let (_t1, db) = create_test_db().unwrap();
    let id = create_node(&db, 1, year(2000));
    update_node(&db, id, 2, year(2010));
    let files = export(&db);

    let (_t2, target) = create_test_db().unwrap();
    let mut importer = target.import();
    let report = importer
        .history_from_parquet(&files.nodes, node_mapping(), None)
        .unwrap();
    let new = imported(&importer, id);

    let read = |y| node_as_of(&target, new, year(y)).map(|(_, p)| p);
    assert_eq!(read(1999), None);
    assert_eq!(read(2005), Some(k(1)));
    assert_eq!(read(2024), Some(k(2)));
    assert_eq!((report.nodes_imported, report.node_slices_imported), (1, 2));
    assert_same_node(&db, id, &target, new);
}

/// Entities with different numbers of slices, a backfill, a replace that drops a key and
/// changes the label, and a retraction, at batch sizes that split and join them.
#[test]
fn mixed_histories_match_the_source_at_every_batch_size() {
    let (_t1, db) = create_test_db().unwrap();
    let plain = create_node(&db, 1, year(2001));
    let backfilled = create_node(&db, 10, year(2000));
    update_node(&db, backfilled, 30, year(2015));
    update_node(&db, backfilled, 20, year(2008));
    let replaced = db
        .write(|tx| {
            let props = PropertyMapBuilder::new()
                .insert("k", 5_i64)
                .insert("tags", PropertyValue::bytes([1_u8, 2]))
                .build();
            tx.create_node_with_valid_time("Draft", props, Some(year(2002)))
        })
        .unwrap();
    db.write(|tx| {
        tx.replace_node_with_valid_time(replaced, "Final", PropertyMap::new(), Some(year(2012)))
    })
    .unwrap();
    let retracted = create_node(&db, 7, year(2003));
    update_node(&db, retracted, 8, year(2006));
    db.retract_node(retracted, year(2018)).unwrap();
    let files = export(&db);

    for batch_size in [1, 2, 3, 1000] {
        let (_t2, target) = create_test_db().unwrap();
        let mut importer = target.import().batch_size(batch_size);
        let report = importer
            .history_from_parquet(&files.nodes, node_mapping(), None)
            .unwrap();
        assert_eq!(report.nodes_imported, 4);
        assert_eq!(report.node_slices_imported, 1 + 3 + 2 + 2);
        for id in [plain, backfilled, replaced, retracted] {
            assert_same_node(&db, id, &target, imported(&importer, id));
        }
    }
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

    /// Updates in any valid-time order (appends, backfills, replacements at the same
    /// instant), with or without a retraction, read the same after the round trip.
    #[test]
    fn any_update_order_round_trips(
        updates in proptest::collection::vec((0_i64..20, 0_i64..5), 0..8),
        retract_at in proptest::option::of(20_i64..25),
        batch_size in 1_usize..5,
    ) {
        let (_t1, db) = create_test_db().unwrap();
        let id = create_node(&db, -1, year(2000));
        for (offset, value) in updates {
            update_node(&db, id, value, year(2000 + offset));
        }
        if let Some(offset) = retract_at {
            db.retract_node(id, year(2000 + offset)).unwrap();
        }
        let files = export(&db);

        let (_t2, target) = create_test_db().unwrap();
        let mut importer = target.import().batch_size(batch_size);
        importer
            .history_from_parquet(&files.nodes, node_mapping(), None)
            .unwrap();
        assert_same_node(&db, id, &target, imported(&importer, id));
    }
}

#[test]
fn edges_keep_their_history_when_an_endpoint_was_retracted() {
    let (_t1, db) = create_test_db().unwrap();
    let a = create_node(&db, 1, year(2000));
    let b = create_node(&db, 2, year(2000));
    let c = create_node(&db, 3, year(2000));
    let edge = |to, value| {
        db.write(|tx| tx.create_edge_with_valid_time(a, to, "KNOWS", k(value), Some(year(2001))))
            .unwrap()
    };
    let live = edge(c, 1);
    let ended = edge(b, 2);
    for (id, value) in [(live, 10), (ended, 20)] {
        db.write(|tx| tx.update_edge_with_valid_time(id, k(value), Some(year(2005))))
            .unwrap();
    }
    db.retract_node_detach(b, year(2010)).unwrap();
    let files = export(&db);

    let (_t2, target) = create_test_db().unwrap();
    let mut importer = target.import();
    let report = importer
        .history_from_parquet(
            &files.nodes,
            node_mapping(),
            Some((&files.edges, edge_mapping())),
        )
        .unwrap();
    assert_eq!((report.edges_imported, report.edge_slices_imported), (2, 4));
    assert_same_node(&db, b, &target, imported(&importer, b));

    // A fresh database gives edge ids in file order, which is id order.
    for id in [live, ended] {
        for at in probes() {
            let read = |db: &AletheiaDB| {
                db.get_edge_at_time(id, at, time::now())
                    .ok()
                    .map(|e| (e.source, e.target, e.properties.clone()))
            };
            let want =
                read(&db).map(|(s, t, p)| (imported(&importer, s), imported(&importer, t), p));
            assert_eq!(read(&target), want, "edge {id:?} at {at:?}");
        }
        assert_eq!(db.get_edge(id).is_ok(), target.get_edge(id).is_ok());
    }
}

#[test]
fn deleted_entities_are_counted_and_do_not_abort() {
    let (_t1, db) = create_test_db().unwrap();
    let a = create_node(&db, 1, year(2000));
    let gone = create_node(&db, 2, year(2000));
    let orphan = db.create_edge(a, gone, "KNOWS", k(1)).unwrap();
    let removed = db.create_edge(a, a, "KNOWS", k(2)).unwrap();
    db.write(|tx| tx.delete_edge(removed)).unwrap();
    // The edge-preserving delete leaves `orphan` behind.
    db.write(|tx| tx.delete_node(gone)).unwrap();
    assert!(db.get_edge(orphan).is_ok());
    let files = export(&db);

    let (_t2, target) = create_test_db().unwrap();
    let mut importer = target.import();
    let report = importer
        .history_from_parquet(
            &files.nodes,
            node_mapping(),
            Some((&files.edges, edge_mapping())),
        )
        .unwrap();
    assert_eq!((report.nodes_imported, report.deleted_nodes), (1, 1));
    assert_eq!((report.edges_imported, report.deleted_edges), (0, 1));
    assert_eq!(report.orphaned_edges.len(), 1);
    assert_eq!(report.orphaned_edges[0].key, gone.as_u64().to_string());
    assert!(importer.resolve_key(&gone.as_u64().to_string()).is_none());
}

#[test]
fn configured_provenance_is_stamped_on_every_slice() {
    let (_t1, db) = create_test_db().unwrap();
    let id = create_node(&db, 1, year(2000));
    update_node(&db, id, 2, year(2010));
    db.retract_node(id, year(2015)).unwrap();
    let files = export(&db);

    let (_t2, target) = create_test_db().unwrap();
    let mut importer = target.import().with_config(ImportConfig {
        provenance: Some(Provenance::builder().source("migration").build().unwrap()),
        ..ImportConfig::default()
    });
    importer
        .history_from_parquet(&files.nodes, node_mapping(), None)
        .unwrap();
    let history = target
        .get_node_history(imported(&importer, id))
        .unwrap()
        .versions;
    assert_eq!(history.len(), 3, "two slices and the retraction");
    for version in history {
        let source = version.provenance.as_ref().and_then(Provenance::source);
        assert_eq!(source, Some("migration"));
    }
}

// --- Refused input ---------------------------------------------------------

/// The error of importing `nodes` (and `edges`) into an empty database.
fn import_error(nodes: &Path, mapping: NodeMapping, edges: Option<&Path>) -> String {
    let (_t, target) = create_test_db().unwrap();
    target
        .import()
        .history_from_parquet(nodes, mapping, edges.map(|p| (p, edge_mapping())))
        .unwrap_err()
        .to_string()
}

/// Copy a history file with the batch changed by `edit`.
fn rewrite(path: &Path, edit: impl Fn(&RecordBatch) -> RecordBatch) -> PathBuf {
    let builder = super::super::open(path).unwrap();
    // The reader gives batches without the file metadata, which marks an export.
    let metadata = builder.schema().metadata().clone();
    let batches: Vec<_> = builder
        .build()
        .unwrap()
        .map(|b| edit(&b.unwrap()))
        .map(|b| {
            let schema = b.schema().as_ref().clone().with_metadata(metadata.clone());
            b.with_schema(Arc::new(schema)).unwrap()
        })
        .collect();
    let out = path.with_extension("edited.parquet");
    let file = std::fs::File::create(&out).unwrap();
    let mut writer = ArrowWriter::try_new(file, batches[0].schema(), None).unwrap();
    for batch in &batches {
        writer.write(batch).unwrap();
    }
    writer.close().unwrap();
    out
}

fn take(batch: &RecordBatch, rows: &[usize]) -> RecordBatch {
    let parts: Vec<_> = rows.iter().map(|&i| batch.slice(i, 1)).collect();
    arrow::compute::concat_batches(&batch.schema(), &parts).unwrap()
}

fn with_column(batch: &RecordBatch, name: &str, array: ArrayRef) -> RecordBatch {
    let mut columns = batch.columns().to_vec();
    columns[batch.schema().index_of(name).unwrap()] = array;
    RecordBatch::try_new(batch.schema(), columns).unwrap()
}

fn two_updated_nodes() -> (TempDir, AletheiaDB, NodeId, NodeId) {
    let (tmp, db) = create_test_db().unwrap();
    let a = create_node(&db, 1, year(2000));
    update_node(&db, a, 2, year(2010));
    let b = create_node(&db, 3, year(2000));
    update_node(&db, b, 4, year(2010));
    (tmp, db, a, b)
}

/// The index of the first carry-forward row.
fn structural_row(batch: &RecordBatch) -> usize {
    let flags = batch.column_by_name(COL_STRUCTURAL).unwrap();
    let flags = flags
        .as_any()
        .downcast_ref::<arrow::array::BooleanArray>()
        .unwrap();
    (0..flags.len()).find(|&i| flags.value(i)).unwrap()
}

#[test]
fn a_file_of_the_wrong_kind_is_refused() {
    let (_t, db, ..) = two_updated_nodes();
    let files = export(&db);
    let current = files.nodes.with_file_name("current.parquet");
    db.export().nodes_to_parquet(&current).unwrap();

    let error = import_error(&current, node_mapping(), None);
    assert!(error.contains("not an AletheiaDB node history"), "{error}");
    let error = import_error(&files.edges, node_mapping(), None);
    assert!(error.contains("not an AletheiaDB node history"), "{error}");
    let error = import_error(&files.nodes, node_mapping(), Some(&files.nodes));
    assert!(error.contains("not an AletheiaDB edge history"), "{error}");
}

#[test]
fn the_row_importer_refuses_a_history_file() {
    let (_t, db, ..) = two_updated_nodes();
    let files = export(&db);
    let (_t2, target) = create_test_db().unwrap();
    let mut importer = target.import();
    let nodes = importer.nodes_from_parquet(&files.nodes, node_mapping());
    let edges = importer.edges_from_parquet(&files.edges, edge_mapping());
    for error in [nodes.unwrap_err(), edges.unwrap_err()] {
        assert!(
            error.to_string().contains("history_from_parquet"),
            "{error}"
        );
    }
    assert_eq!(target.node_count(), 0);
}

#[test]
fn a_file_without_a_needed_column_is_refused() {
    let (_t, db, ..) = two_updated_nodes();
    let files = export(&db);
    for (column, want) in [
        (COL_STRUCTURAL, "export the history again"),
        (COL_TRANSACTION_TO, "no 'transaction_to' column"),
    ] {
        let edited = rewrite(&files.nodes, |batch| {
            let mut batch = batch.clone();
            batch.remove_column(batch.schema().index_of(column).unwrap());
            batch
        });
        let error = import_error(&edited, node_mapping(), None);
        assert!(error.contains(want), "{error}");
    }
}

#[test]
fn a_valid_time_column_in_the_mapping_is_refused() {
    let (_t, db, ..) = two_updated_nodes();
    let files = export(&db);
    let mapping = node_mapping().valid_time_column("valid_from");
    let error = import_error(&files.nodes, mapping, None);
    assert!(error.contains("remove the valid-time column"), "{error}");
}

#[test]
fn a_missing_slice_is_refused_not_papered_over() {
    let (_t, db) = create_test_db().unwrap();
    let id = create_node(&db, 1, year(2000));
    update_node(&db, id, 2, year(2005));
    update_node(&db, id, 3, year(2010));
    let files = export(&db);
    // Drop the middle slice, [2005, 2010).
    let edited = rewrite(&files.nodes, |batch| {
        let from = batch.column_by_name(COL_VALID_FROM).unwrap();
        let from = from
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .unwrap();
        let keep: Vec<_> = (0..batch.num_rows())
            .filter(|&i| from.value(i) != year(2005).wallclock())
            .collect();
        take(batch, &keep)
    });
    let error = import_error(&edited, node_mapping(), None);
    assert!(error.contains("row missing or changed"), "{error}");
}

#[test]
fn rows_of_one_entity_must_be_together() {
    let (_t, db, ..) = two_updated_nodes();
    let files = export(&db);
    let edited = rewrite(&files.nodes, |batch| {
        let last = batch.num_rows() - 1;
        let order: Vec<_> = (1..=last).chain([0]).collect();
        take(batch, &order)
    });
    let error = import_error(&edited, node_mapping(), None);
    assert!(error.contains("not together"), "{error}");
}

#[test]
fn an_edge_to_an_unknown_node_follows_the_failure_mode() {
    let (_t, db) = create_test_db().unwrap();
    let a = create_node(&db, 1, year(2000));
    db.create_edge(a, a, "KNOWS", k(1)).unwrap();
    let files = export(&db);
    let edited = rewrite(&files.edges, |batch| {
        let unknown = Arc::new(Int64Array::from(vec![999; batch.num_rows()]));
        with_column(batch, "target_key", unknown)
    });

    let error = import_error(&files.nodes, node_mapping(), Some(&edited));
    assert!(error.contains("unresolved target key '999'"), "{error}");

    let (_t2, target) = create_test_db().unwrap();
    let report = target
        .import()
        .failure_mode(FailureMode::SkipAndReport)
        .history_from_parquet(
            &files.nodes,
            node_mapping(),
            Some((&edited, edge_mapping())),
        )
        .unwrap();
    assert_eq!(report.edges_imported, 0);
    assert_eq!(report.unresolved_endpoints.len(), 1);
    assert!(report.orphaned_edges.is_empty());
}

/// Skipping only the bad row would leave the entity with a wrong history.
#[test]
fn a_bad_row_skips_its_whole_entity() {
    let (_t, db, a, b) = two_updated_nodes();
    let files = export(&db);
    let edited = rewrite(&files.nodes, |batch| {
        let bad = structural_row(batch);
        let ends = batch.column_by_name(COL_VALID_FROM).unwrap();
        let ends = ends
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .unwrap();
        let ends: TimestampMicrosecondArray = (0..ends.len())
            .map(|i| (i != bad).then(|| ends.value(i)))
            .collect();
        let ends = Arc::new(ends.with_timezone("UTC"));
        with_column(batch, COL_VALID_FROM, ends)
    });
    let error = import_error(&edited, node_mapping(), None);
    assert!(error.contains("column 'valid_from' is empty"), "{error}");

    let (_t2, target) = create_test_db().unwrap();
    let mut importer = target.import().failure_mode(FailureMode::SkipAndReport);
    let report = importer
        .history_from_parquet(&edited, node_mapping(), None)
        .unwrap();
    assert_eq!((report.nodes_imported, report.skipped.len()), (1, 1));
    assert!(importer.resolve_key(&a.as_u64().to_string()).is_none());
    assert_same_node(&db, b, &target, imported(&importer, b));
}
