use super::*;
use crate::core::NodeId;
use crate::core::hlc::HybridTimestamp;
use crate::core::property::PropertyMap;
use crate::core::temporal::time;
use crate::storage::wal::segment_reader::{
    WAL_MAGIC, WAL_VERSION_DESTRUCTIVE_PROVENANCE, WAL_VERSION_STRING_LABELS,
};
use crate::storage::wal::serialization::{
    OP_BEGIN_TX, OP_COMMIT_TX, OP_CREATE_NODE, OP_DECLARE_UNIQUE_CONSTRAINT,
};
use std::io::Write;
use std::path::Path;
use tempfile::TempDir;

/// Frame one WAL entry (LSN + 12-byte HLC timestamp + 4-byte CRC slot + op
/// payload), with the CRC taken over the header and the payload (the 4-byte
/// checksum slot excluded), exactly as the writer's `serialize_operation_into`.
fn build_framed_entry(lsn: u64, ts: Timestamp, write_op: &dyn Fn(&mut Vec<u8>)) -> Vec<u8> {
    let mut buffer = Vec::new();
    buffer.extend_from_slice(&LSN(lsn).0.to_le_bytes());
    ts.serialize_into(&mut buffer);
    let cs = buffer.len();
    buffer.extend_from_slice(&[0u8; 4]); // checksum placeholder
    write_op(&mut buffer);
    let mut h = crc32fast::Hasher::new();
    h.update(&buffer[0..cs]);
    h.update(&buffer[cs + 4..]);
    buffer[cs..cs + 4].copy_from_slice(&h.finalize().to_le_bytes());
    buffer
}

/// v11 (≤v12) `CreateNode` label codec: a RAW u32 file-space interner id, no
/// inline string and no re-intern — the un-resolvable ≤v12 shape the guard
/// must range-check.
fn write_create_node_raw(
    buf: &mut Vec<u8>,
    node_id: NodeId,
    raw_label: u32,
    valid_from: Timestamp,
) {
    buf.push(OP_CREATE_NODE);
    buf.extend_from_slice(&node_id.as_u64().to_le_bytes());
    buf.extend_from_slice(&raw_label.to_le_bytes());
    PropertyMap::new().serialize_into(buf).unwrap();
    valid_from.serialize_into(buf); // op-level valid_from
    buf.push(0u8); // provenance: absent
}

/// v11 (≤v12) `DeclareUniqueConstraint` codec: two RAW u32 file-space
/// interner ids (label + property key), no inline strings and no re-intern —
/// the un-resolvable ≤v12 shape the vocabulary guard must range-check when the
/// declaration reaches the constraint slice. An out-of-range `raw_label` is
/// the dangling id the guard must refuse.
fn write_declare_constraint_raw(buf: &mut Vec<u8>, raw_label: u32, raw_property: u32) {
    buf.push(OP_DECLARE_UNIQUE_CONSTRAINT);
    buf.extend_from_slice(&raw_label.to_le_bytes());
    buf.extend_from_slice(&raw_property.to_le_bytes());
}

/// Write a single framed control/data op as its own segment under WAL format
/// `version`, at `lsn`/`ts`. A framed control op (e.g. a constraint
/// declaration) parses as a self-committing singleton band, so no
/// `BeginTx`/`CommitTx` framing is needed (Issue #3745 constraint-slice
/// coverage).
fn write_single_op_segment(
    path: &Path,
    version: u8,
    lsn: u64,
    ts: Timestamp,
    write_op: &dyn Fn(&mut Vec<u8>),
) {
    let entry = build_framed_entry(lsn, ts, write_op);
    let mut f = std::fs::File::create(path).unwrap();
    f.write_all(&WAL_MAGIC).unwrap();
    f.write_all(&[version]).unwrap();
    f.write_all(&entry).unwrap();
    f.sync_all().unwrap();
}

/// v13+ `CreateNode` label codec: the label STRING inline (length-prefixed
/// UTF-8), re-interned to a live global-interner id on read.
fn write_create_node_string(
    buf: &mut Vec<u8>,
    node_id: NodeId,
    label: &str,
    valid_from: Timestamp,
) {
    buf.push(OP_CREATE_NODE);
    buf.extend_from_slice(&node_id.as_u64().to_le_bytes());
    let bytes = label.as_bytes();
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(bytes);
    PropertyMap::new().serialize_into(buf).unwrap();
    valid_from.serialize_into(buf); // op-level valid_from
    buf.push(0u8); // provenance: absent
}

/// Write a single-`CreateNode` framed transaction band
/// `[BeginTx, CreateNode, CommitTx]` occupying `begin_lsn..=begin_lsn+2` to
/// `path` under WAL format `version`, committing at `commit_ts`.
/// `write_create` supplies the version-specific `CreateNode` label codec.
fn write_band_segment(
    path: &Path,
    version: u8,
    begin_lsn: u64,
    tx_id: u64,
    commit_ts: Timestamp,
    write_create: &dyn Fn(&mut Vec<u8>),
) {
    let begin = build_framed_entry(begin_lsn, commit_ts, &|b| {
        b.push(OP_BEGIN_TX);
        b.extend_from_slice(&tx_id.to_le_bytes());
    });
    let create = build_framed_entry(begin_lsn + 1, commit_ts, write_create);
    let commit = build_framed_entry(begin_lsn + 2, commit_ts, &|b| {
        b.push(OP_COMMIT_TX);
        b.extend_from_slice(&tx_id.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes()); // entry_count
        commit_ts.serialize_into(b);
    });
    let mut f = std::fs::File::create(path).unwrap();
    f.write_all(&WAL_MAGIC).unwrap();
    f.write_all(&[version]).unwrap();
    f.write_all(&begin).unwrap();
    f.write_all(&create).unwrap();
    f.write_all(&commit).unwrap();
    f.sync_all().unwrap();
}

/// Create a real base backup with a small archived vocabulary; return the
/// artifact path, its `source_lsn`, and a wallclock floor (`>=` the base's
/// commit time) that hand-built post-backup bands must sit above so the PITR
/// window validates.
fn make_base_backup(dir: &Path) -> (std::path::PathBuf, u64, i64) {
    let db = AletheiaDB::new().unwrap();
    db.create_node("PitrBase3745", PropertyMap::new()).unwrap();
    let albk = dir.join("base.albk");
    let source_lsn = db.backup(&albk).unwrap().source_lsn;
    let base_wall = time::now().wallclock();
    drop(db);
    (albk, source_lsn, base_wall)
}

/// Fail-closed, end-to-end (Issue #3745): a REAL on-disk ≤v12 (v11)
/// raw-label WAL archive whose post-backup band carries a label id OUT OF
/// RANGE of the base backup's interner must drive
/// [`AletheiaDB::restore_to_data_dir_at`] to an actual
/// [`BackupError::WindowCrossesVocabularyChange`] refusal — and, because the
/// guard fires BEFORE `materialize_to_dir`, must leave the target directory
/// **unmaterialized** (no partial restore). Deleting the guard's `if` block
/// in `restore_to_data_dir_at` would replay the dangling raw id and make this
/// test fail (it would `Ok`), which the two isolated unit conjuncts cannot
/// catch.
#[test]
#[serial_test::serial]
fn pre_v13_raw_label_out_of_range_archive_refuses_and_leaves_target_unmaterialized() {
    let tmp = TempDir::new().unwrap();

    // --- 1. A real base backup with a small base vocabulary. Its archived
    //        interner defines only ids `0..restored_interner_count`. ---
    let db = AletheiaDB::new().unwrap();
    db.create_node("PitrBase3745", PropertyMap::new()).unwrap();
    let albk = tmp.path().join("base.albk");
    let source_lsn = db.backup(&albk).unwrap().source_lsn;
    drop(db);

    // --- 2. A hand-built v11 (≤v12) raw-label WAL archive: one FRAMED
    //        transaction band `[BeginTx, CreateNode, CommitTx]` (a v11
    //        segment is a framed WAL version, so a bare data op is not a
    //        window-forming transaction; the `CommitTx` supplies the band's
    //        stop coordinate). The `CreateNode`'s RAW file-space label id is
    //        astronomically beyond any interner count, so it is guaranteed
    //        `>=` the base backup's `restored_interner_count` regardless of
    //        live interner state. LSNs sit above `source_lsn` so the band is
    //        post-backup and included in the replay window; the commit
    //        timestamp is the PITR target. The per-entry framing (LSN +
    //        timestamp + CRC over header + payload) mirrors the writer's
    //        `serialize_operation_into` and the segment-writer technique
    //        proven by `reports_raw_labels_for_pre_v13_segment_only`. ---
    const OUT_OF_RANGE_RAW_LABEL: u32 = 2_000_000_000;
    let tx_id = 3745u64;
    let node_id = NodeId::new(3745).unwrap();
    let commit_ts = time::now();

    // Frame one WAL entry: LSN + 12-byte HLC timestamp + 4-byte CRC slot +
    // op payload, with the CRC taken over the header and the payload (the
    // 4-byte checksum slot excluded), exactly as `serialize_operation_into`.
    let build_entry = |lsn: u64, ts: Timestamp, write_op: &dyn Fn(&mut Vec<u8>)| -> Vec<u8> {
        let mut buffer = Vec::new();
        buffer.extend_from_slice(&LSN(lsn).0.to_le_bytes());
        ts.serialize_into(&mut buffer);
        let cs = buffer.len();
        buffer.extend_from_slice(&[0u8; 4]); // checksum placeholder
        write_op(&mut buffer);
        let mut h = crc32fast::Hasher::new();
        h.update(&buffer[0..cs]);
        h.update(&buffer[cs + 4..]);
        buffer[cs..cs + 4].copy_from_slice(&h.finalize().to_le_bytes());
        buffer
    };

    let begin_lsn = source_lsn + 1;
    let begin = build_entry(begin_lsn, commit_ts, &|buf| {
        buf.push(OP_BEGIN_TX);
        buf.extend_from_slice(&tx_id.to_le_bytes());
    });
    let create = build_entry(begin_lsn + 1, commit_ts, &|buf| {
        buf.push(OP_CREATE_NODE);
        buf.extend_from_slice(&node_id.as_u64().to_le_bytes());
        // v11 label codec: a raw u32 file-space id (no inline string, no
        // re-intern) — the un-resolvable ≤v12 shape the guard must catch.
        buf.extend_from_slice(&OUT_OF_RANGE_RAW_LABEL.to_le_bytes());
        PropertyMap::new().serialize_into(buf).unwrap();
        commit_ts.serialize_into(buf); // op-level valid_from
        buf.push(0u8); // provenance: absent
    });
    let commit = build_entry(begin_lsn + 2, commit_ts, &|buf| {
        buf.push(OP_COMMIT_TX);
        buf.extend_from_slice(&tx_id.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes()); // entry_count
        commit_ts.serialize_into(buf);
    });

    let archive = tmp.path().join("archive");
    std::fs::create_dir_all(&archive).unwrap();
    {
        let mut f = std::fs::File::create(archive.join("0.log")).unwrap();
        f.write_all(&WAL_MAGIC).unwrap();
        f.write_all(&[WAL_VERSION_DESTRUCTIVE_PROVENANCE]).unwrap();
        f.write_all(&begin).unwrap();
        f.write_all(&create).unwrap();
        f.write_all(&commit).unwrap();
        f.sync_all().unwrap();
    }

    // --- 3. Drive it through the PUBLIC restore API. The guard must REFUSE. ---
    let dst = TempDir::new().unwrap();
    let data_dir = dst.path().join("db");
    let err =
        AletheiaDB::restore_to_data_dir_at(&albk, &archive, PitrTarget::AsOf(commit_ts), &data_dir)
            .expect_err(
                "a ≤v12 raw-label archive with an out-of-range label id must be REFUSED \
             fail-closed, not silently replayed (Issue #3745)",
            );
    assert!(
        matches!(
            err,
            Error::Backup(BackupError::WindowCrossesVocabularyChange { .. })
        ),
        "expected WindowCrossesVocabularyChange, got {err:?}"
    );

    // --- 4. Fail-closed: the guard fires BEFORE materialize, so the target
    //        `indexes/` must NOT exist (no partial restore left behind). ---
    assert!(
        !data_dir.join("indexes").exists(),
        "a refused restore must leave the target directory unmaterialized"
    );
}

/// T2a — the headline fix (Issue #3745 follow-up). A MIXED archive whose
/// replay window is fully v13 must RESTORE even though the archive also
/// contains an out-of-band ≤v12 raw-label segment (here, one committing
/// AFTER the target, so no raw entry falls in the window). The OLD
/// whole-archive gating armed the guard over the entire replay window the
/// moment ANY pre-v13 segment existed, range-checking the v13 window entries'
/// live re-interned ids against the foreign backup's file-space count and
/// FALSE-REJECTING them. Per-entry tagging arms only over entries decoded
/// from a raw-label segment, so a fully-v13 window is never checked.
#[test]
#[serial_test::serial]
fn mixed_archive_with_v13_replay_window_restores() {
    let tmp = TempDir::new().unwrap();
    let (albk, source_lsn, base_wall) = make_base_backup(tmp.path());

    // The v13 band commits BEFORE the target; the ≤v12 raw band AFTER it.
    let t_v13 = HybridTimestamp::new_unchecked(base_wall + 1_000, 0);
    let t_v11 = HybridTimestamp::new_unchecked(base_wall + 2_000, 0);

    let archive = tmp.path().join("archive");
    std::fs::create_dir_all(&archive).unwrap();
    // 0.log: v13 band IN the replay window. Its fresh inline-string label
    // re-interns to a live global-interner id far above the tiny base
    // backup's `restored_interner_count` — the id the OLD guard wrongly
    // range-checked and rejected.
    write_band_segment(
        &archive.join("0.log"),
        WAL_VERSION_STRING_LABELS,
        source_lsn + 1,
        3745,
        t_v13,
        &|b| {
            write_create_node_string(
                b,
                NodeId::new(3745).unwrap(),
                "MixedT2aWindowLabel3745",
                t_v13,
            )
        },
    );
    // 1.log: ≤v12 raw-label band committing AFTER the target — out of the
    // replay window, but present in the archive (arms the whole-archive
    // fast-path). Its raw id is astronomically out of range.
    write_band_segment(
        &archive.join("1.log"),
        WAL_VERSION_DESTRUCTIVE_PROVENANCE,
        source_lsn + 4,
        3746,
        t_v11,
        &|b| write_create_node_raw(b, NodeId::new(3746).unwrap(), 2_000_000_000, t_v11),
    );

    let dst = TempDir::new().unwrap();
    let data_dir = dst.path().join("db");
    let db =
        AletheiaDB::restore_to_data_dir_at(&albk, &archive, PitrTarget::AsOf(t_v13), &data_dir)
            .expect(
                "a MIXED archive with a fully-v13 replay window must RESTORE: the only \
             raw-label segment commits after the target, so no raw entry is in the \
             window (Issue #3745 follow-up)",
            );

    // The v13 window transaction actually replayed.
    assert!(
        db.get_node(NodeId::new(3745).unwrap()).is_ok(),
        "the v13 replay-window node must be materialized by the restore"
    );
    drop(db);
}

/// T2c — per-entry precision + fail-closed preserved. A MIXED archive where a
/// ≤v12 raw entry falls INSIDE the replay window with an out-of-range id,
/// alongside an in-window v13 band, must still REFUSE: the per-entry guard
/// must catch the real raw entry (not merely skip the check because v13
/// entries are also present) and leave the target unmaterialized.
#[test]
#[serial_test::serial]
fn mixed_archive_raw_entry_inside_window_out_of_range_refuses() {
    let tmp = TempDir::new().unwrap();
    let (albk, source_lsn, base_wall) = make_base_backup(tmp.path());

    // Both bands commit at-or-before the target, so BOTH are in the replay
    // window (the target is the later band's commit — the achievable tail).
    let t_v13 = HybridTimestamp::new_unchecked(base_wall + 1_000, 0);
    let t_v11 = HybridTimestamp::new_unchecked(base_wall + 2_000, 0);
    let target = t_v11;

    let archive = tmp.path().join("archive");
    std::fs::create_dir_all(&archive).unwrap();
    write_band_segment(
        &archive.join("0.log"),
        WAL_VERSION_STRING_LABELS,
        source_lsn + 1,
        3745,
        t_v13,
        &|b| {
            write_create_node_string(
                b,
                NodeId::new(3745).unwrap(),
                "MixedT2cWindowLabel3745",
                t_v13,
            )
        },
    );
    // ≤v12 raw band IN the window with an out-of-range raw id.
    write_band_segment(
        &archive.join("1.log"),
        WAL_VERSION_DESTRUCTIVE_PROVENANCE,
        source_lsn + 4,
        3746,
        t_v11,
        &|b| write_create_node_raw(b, NodeId::new(3746).unwrap(), 2_000_000_000, t_v11),
    );

    let dst = TempDir::new().unwrap();
    let data_dir = dst.path().join("db");
    let err =
        AletheiaDB::restore_to_data_dir_at(&albk, &archive, PitrTarget::AsOf(target), &data_dir)
            .expect_err(
                "a raw ≤v12 entry with an out-of-range id INSIDE the replay window must be \
             REFUSED fail-closed, even in a mixed archive with in-window v13 entries",
            );
    assert!(
        matches!(
            err,
            Error::Backup(BackupError::WindowCrossesVocabularyChange { .. })
        ),
        "expected WindowCrossesVocabularyChange, got {err:?}"
    );
    assert!(
        !data_dir.join("indexes").exists(),
        "a refused restore must leave the target directory unmaterialized"
    );
}

/// T2d — regression guard. An all-v13 archive arms no raw-label entry, so the
/// guard is never run and the window restores (unchanged behavior).
#[test]
#[serial_test::serial]
fn all_v13_archive_restores() {
    let tmp = TempDir::new().unwrap();
    let (albk, source_lsn, base_wall) = make_base_backup(tmp.path());

    let t_v13 = HybridTimestamp::new_unchecked(base_wall + 1_000, 0);

    let archive = tmp.path().join("archive");
    std::fs::create_dir_all(&archive).unwrap();
    write_band_segment(
        &archive.join("0.log"),
        WAL_VERSION_STRING_LABELS,
        source_lsn + 1,
        3745,
        t_v13,
        &|b| {
            write_create_node_string(
                b,
                NodeId::new(3745).unwrap(),
                "AllV13WindowLabel3745",
                t_v13,
            )
        },
    );

    let dst = TempDir::new().unwrap();
    let data_dir = dst.path().join("db");
    let db =
        AletheiaDB::restore_to_data_dir_at(&albk, &archive, PitrTarget::AsOf(t_v13), &data_dir)
            .expect("an all-v13 archive must restore (guard never armed)");
    assert!(
        db.get_node(NodeId::new(3745).unwrap()).is_ok(),
        "the v13 node must be materialized"
    );
    drop(db);
}

/// T2f — the guard checks RANGE, not mere presence. A ≤v12 raw entry INSIDE
/// the replay window whose raw id is IN range (`< restored_interner_count`)
/// resolves against the base vocabulary and must be ALLOWED to restore.
#[test]
#[serial_test::serial]
fn raw_entry_in_window_in_range_is_allowed() {
    let tmp = TempDir::new().unwrap();
    let (albk, source_lsn, base_wall) = make_base_backup(tmp.path());

    let t_v11 = HybridTimestamp::new_unchecked(base_wall + 1_000, 0);

    let archive = tmp.path().join("archive");
    std::fs::create_dir_all(&archive).unwrap();
    // A ≤v12 raw band IN the window whose raw label id is the base node's
    // label: in range, and a string the backup carries (a backup empties the
    // positions its own data does not reference, and the guard refuses
    // those), so it resolves and the guard permits the restore.
    let base_label = crate::core::GLOBAL_INTERNER
        .get_id("PitrBase3745")
        .expect("the base node's label is interned")
        .as_u32();
    write_band_segment(
        &archive.join("0.log"),
        WAL_VERSION_DESTRUCTIVE_PROVENANCE,
        source_lsn + 1,
        3745,
        t_v11,
        &|b| write_create_node_raw(b, NodeId::new(3745).unwrap(), base_label, t_v11),
    );

    let dst = TempDir::new().unwrap();
    let data_dir = dst.path().join("db");
    let db =
        AletheiaDB::restore_to_data_dir_at(&albk, &archive, PitrTarget::AsOf(t_v11), &data_dir)
            .expect(
                "a raw ≤v12 entry whose id is IN range must be allowed (the guard checks \
             range, not the mere presence of a raw-label segment)",
            );
    assert!(
        data_dir.join("indexes").exists(),
        "an allowed restore must materialize the target"
    );
    drop(db);
}

/// Constraint-slice fail-closed (Issue #3745). The guard filters
/// `filtered.entries.chain(constraint_slice.iter())`, so a raw ≤v12
/// `DeclareUniqueConstraint` op carrying an OUT-OF-RANGE interned label id
/// must be range-checked and REFUSED just like a raw data op — the constraint
/// arm of the chain, not previously exercised end-to-end. Here the raw
/// constraint band commits IN the replay window (at-or-before the target), so
/// it lands in the constraint slice with `segment_version = Some(v11)`
/// (`entry_needs_vocab_check == true`); its dangling label id must drive an
/// actual [`BackupError::WindowCrossesVocabularyChange`] refusal BEFORE
/// materialize, leaving the target unmaterialized.
#[test]
#[serial_test::serial]
fn raw_constraint_declaration_in_window_out_of_range_refuses() {
    let tmp = TempDir::new().unwrap();
    let (albk, source_lsn, base_wall) = make_base_backup(tmp.path());

    // A v13 data band supplies the window's reachable tail (its `CommitTx`
    // fixes `latest_ts`); the target is its commit so the window validates.
    let t_v13 = HybridTimestamp::new_unchecked(base_wall + 1_000, 0);
    // The raw constraint declaration commits at-or-before the target, so it
    // is collected into the constraint slice.
    let t_constraint = HybridTimestamp::new_unchecked(base_wall + 500, 0);
    let target = t_v13;

    let archive = tmp.path().join("archive");
    std::fs::create_dir_all(&archive).unwrap();
    // 0.log: v13 data band IN the window — its live re-interned id resolves
    // and is (correctly) never range-checked.
    write_band_segment(
        &archive.join("0.log"),
        WAL_VERSION_STRING_LABELS,
        source_lsn + 1,
        3745,
        t_v13,
        &|b| {
            write_create_node_string(
                b,
                NodeId::new(3745).unwrap(),
                "ConstraintSliceWindowLabel3745",
                t_v13,
            )
        },
    );
    // 1.log: a single ≤v12 (v11) raw `DeclareUniqueConstraint` op IN the
    // window whose raw label id is astronomically out of range of the base
    // backup's interner. It reaches the guard via the constraint slice.
    write_single_op_segment(
        &archive.join("1.log"),
        WAL_VERSION_DESTRUCTIVE_PROVENANCE,
        source_lsn + 4,
        t_constraint,
        &|b| write_declare_constraint_raw(b, 2_000_000_000, 1),
    );

    let dst = TempDir::new().unwrap();
    let data_dir = dst.path().join("db");
    let err =
        AletheiaDB::restore_to_data_dir_at(&albk, &archive, PitrTarget::AsOf(target), &data_dir)
            .expect_err(
                "a raw ≤v12 constraint declaration with an out-of-range label id in the \
             replay window must be REFUSED fail-closed via the constraint slice \
             (Issue #3745)",
            );
    assert!(
        matches!(
            err,
            Error::Backup(BackupError::WindowCrossesVocabularyChange { .. })
        ),
        "expected WindowCrossesVocabularyChange, got {err:?}"
    );
    assert!(
        !data_dir.join("indexes").exists(),
        "a refused restore must leave the target directory unmaterialized"
    );
}
