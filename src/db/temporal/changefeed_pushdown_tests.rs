use super::LAST_LIST_CHANGES_CANDIDATES;
use crate::AletheiaDB;
use crate::api::WriteOps;
use crate::core::PropertyMap;
use crate::core::PropertyMapBuilder;
use crate::core::changefeed::{
    ChangeCursor, ChangeFeedPage, ChangeFeedQuery, ChangeRecord, ChangeType, EntityKind, RawChange,
    build_raw_change,
};
use crate::core::error::{Error, Result};
use crate::core::id::{EdgeId, NodeId, VersionId};
use crate::core::interning::{GLOBAL_INTERNER, InternedString};
use crate::core::namespace::{
    Namespace, NamespaceId, intern_namespace, namespace_of, unresolved_namespace_id,
};
use crate::core::temporal::{BiTemporalInterval, TIMESTAMP_MAX, TimeRange, Timestamp, time};
use crate::core::version::{EdgeVersion, NodeVersion, VersionData};
use crate::storage::redb_cold_storage::RedbColdStorage;
use crate::storage::tiered_storage::TieredStorage;
use std::sync::Arc;

fn props(name: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert("name", name).build()
}

fn all() -> (Timestamp, Timestamp) {
    (Timestamp::from(0), TIMESTAMP_MAX)
}

fn query(from: Timestamp, to: Timestamp, limit: usize) -> ChangeFeedQuery {
    ChangeFeedQuery::new(from, to, limit)
}

fn ts(micros: i64) -> Timestamp {
    Timestamp::from(micros)
}

/// A synthetic cold node "Created" anchor with a caller-chosen version id and tx-time.
fn cold_node(vid: u64, nid: u64, tx: Timestamp, label: &str) -> NodeVersion {
    NodeVersion::new_anchor(
        VersionId::new(vid).unwrap(),
        NodeId::new(nid).unwrap(),
        BiTemporalInterval::now(tx, tx),
        GLOBAL_INTERNER.intern(label).unwrap(),
        PropertyMap::new(),
    )
}

/// A synthetic cold node tombstone (empty valid range `[v, v)`) committed at `tx`.
fn cold_node_tomb(vid: u64, nid: u64, tx: Timestamp, valid_instant: Timestamp) -> NodeVersion {
    let interval = BiTemporalInterval::new(
        TimeRange::new(valid_instant, valid_instant).unwrap(),
        TimeRange::from(tx),
    );
    NodeVersion::new_anchor(
        VersionId::new(vid).unwrap(),
        NodeId::new(nid).unwrap(),
        interval,
        GLOBAL_INTERNER.intern("Ghost").unwrap(),
        PropertyMap::new(),
    )
}

/// A synthetic cold edge "Created" anchor.
fn cold_edge(vid: u64, eid: u64, tx: Timestamp, label: &str) -> EdgeVersion {
    EdgeVersion::new_anchor(
        VersionId::new(vid).unwrap(),
        EdgeId::new(eid).unwrap(),
        BiTemporalInterval::now(tx, tx),
        GLOBAL_INTERNER.intern(label).unwrap(),
        NodeId::new(1).unwrap(),
        NodeId::new(2).unwrap(),
        PropertyMap::new(),
    )
}

/// Attach a cold tier holding the given synthetic versions to `db`. Returns the tempdir,
/// which must be kept alive for the duration of the test.
fn attach_cold(db: &AletheiaDB, nodes: &[NodeVersion], edges: &[EdgeVersion]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let cold =
        Arc::new(RedbColdStorage::with_default_config(dir.path().join("cold.redb")).unwrap());
    for v in nodes {
        cold.store_node_version(v).unwrap();
    }
    for v in edges {
        cold.store_edge_version(v).unwrap();
    }
    let tiered = Arc::new(TieredStorage::with_default_config(cold));
    db.__test_historical_storage()
        .write()
        .set_tiered_storage(tiered);
    dir
}

/// Clone a node version out of the hot maps by version id (used to build a dual-tier version).
fn hot_node_version(db: &AletheiaDB, version_id: u64) -> NodeVersion {
    db.__test_historical_storage()
        .read()
        .get_node_version(VersionId::new(version_id).unwrap())
        .expect("hot version present")
        .clone()
}

/// Faithful copy of the pre-pushdown `list_changes` algorithm — the parity oracle.
fn list_changes_reference(db: &AletheiaDB, query: &ChangeFeedQuery) -> Result<ChangeFeedPage> {
    let tx_window = TimeRange::new(query.tx_from, query.tx_to)?;
    let valid_window = match (query.valid_from, query.valid_to) {
        (Some(from), Some(to)) => Some(TimeRange::new(from, to)?),
        (None, None) => None,
        _ => {
            return Err(crate::core::error::QueryError::InvalidParameter {
                parameter: "valid_time".to_string(),
                reason: "valid_from and valid_to must be supplied together".to_string(),
            }
            .into());
        }
    };
    let cursor = match &query.cursor {
        Some(token) => Some(ChangeCursor::decode(token)?),
        None => None,
    };
    let label = query.label.as_deref();
    let valid = valid_window.as_ref();

    let (mut changes, tiered) = {
        let hist = db.__test_historical_storage().read();
        (
            hist.collect_changes(&tx_window, valid, label, None, usize::MAX),
            hist.tiered_storage_arc(),
        )
    };

    if let Some(tiered) = tiered {
        let mut seen: std::collections::HashSet<(u8, u64)> = changes
            .iter()
            .map(|r| (r.cursor.kind_ord, r.cursor.version_id))
            .collect();
        // Namespace derivation for cold versions (Issue #3349, PR3c). Mirror the
        // production `collect_changes_filtered` anchor→namespace map, built here
        // from a full pre-scan (order-independent) so this oracle stays
        // byte-identical to the pushed-down path: an anchor carries the immutable
        // ride-along key (recorded for EVERY anchor, default included), a delta
        // reads its entity's namespace back from the map. A delta MISS (its
        // covering anchor is not in the cold tier — the LRU anchor-split case)
        // resolves to the fail-closed UNRESOLVED sentinel, exactly as the cold
        // scan does; the tier-aware `resolve_unresolved_namespaces` fixup below
        // then re-derives the real namespace, mirroring the production path.
        let unresolved_ns_id = unresolved_namespace_id();
        let node_cold = tiered.scan_node_versions_cold()?;
        let edge_cold = tiered.scan_edge_versions_cold()?;
        let mut node_ns: std::collections::HashMap<u64, NamespaceId> =
            std::collections::HashMap::new();
        for v in &node_cold {
            if let VersionData::Anchor { properties, .. } = &v.data {
                node_ns.insert(
                    v.node_id.as_u64(),
                    intern_namespace(&namespace_of(properties)),
                );
            }
        }
        let mut edge_ns: std::collections::HashMap<u64, NamespaceId> =
            std::collections::HashMap::new();
        for v in &edge_cold {
            if let VersionData::Anchor { properties, .. } = &v.data {
                edge_ns.insert(
                    v.edge_id.as_u64(),
                    intern_namespace(&namespace_of(properties)),
                );
            }
        }
        for v in &node_cold {
            let ns_id = node_ns
                .get(&v.node_id.as_u64())
                .copied()
                .unwrap_or(unresolved_ns_id);
            if let Some(rec) = build_raw_change(
                v.id.as_u64(),
                v.node_id.as_u64(),
                EntityKind::Node,
                &v.temporal,
                v.label,
                v.prev_version.is_none(),
                &tx_window,
                valid,
                label,
                || ns_id,
            )
            .filter(|rec| seen.insert((rec.cursor.kind_ord, rec.cursor.version_id)))
            {
                changes.push(rec);
            }
        }
        for v in &edge_cold {
            let ns_id = edge_ns
                .get(&v.edge_id.as_u64())
                .copied()
                .unwrap_or(unresolved_ns_id);
            if let Some(rec) = build_raw_change(
                v.id.as_u64(),
                v.edge_id.as_u64(),
                EntityKind::Edge,
                &v.temporal,
                v.label,
                v.prev_version.is_none(),
                &tx_window,
                valid,
                label,
                || ns_id,
            )
            .filter(|rec| seen.insert((rec.cursor.kind_ord, rec.cursor.version_id)))
            {
                changes.push(rec);
            }
        }
    }

    let limit = query.limit.max(1);
    if let Some(c) = cursor {
        changes.retain(|record| record.cursor > c);
    }
    let has_more = changes.len() > limit;
    if has_more {
        changes.select_nth_unstable_by_key(limit, |record| record.cursor);
        changes.truncate(limit);
    }
    changes.sort_unstable_by_key(|record| record.cursor);
    // Mirror the production tier-aware fixup for any UNRESOLVED cold delta
    // (LRU anchor-split), so the oracle stays byte-identical (Issue #3349, PR3c).
    {
        let sentinel = unresolved_namespace_id();
        if changes.iter().any(|r| r.namespace_id == sentinel) {
            db.__test_historical_storage()
                .read()
                .resolve_unresolved_namespaces(&mut changes);
        }
    }
    let next_cursor = if has_more {
        changes.last().map(|record| record.cursor.encode())
    } else {
        None
    };
    let records: Vec<_> = changes.into_iter().map(RawChange::into_record).collect();
    Ok(ChangeFeedPage {
        changes: records,
        next_cursor,
    })
}

/// Assert the production path and the reference oracle produce byte-identical pages, and
/// return the production page for further assertions.
fn assert_parity(db: &AletheiaDB, query: &ChangeFeedQuery) -> ChangeFeedPage {
    let got = db.list_changes(query).expect("list_changes ok");
    let want = list_changes_reference(db, query).expect("reference ok");
    assert_eq!(
        got.changes, want.changes,
        "page rows must be byte-identical"
    );
    assert_eq!(
        got.next_cursor, want.next_cursor,
        "next_cursor must be byte-identical"
    );
    got
}

/// Drain every page of a query (following `next_cursor`) into one ordered Vec.
fn drain_all(db: &AletheiaDB, base: &ChangeFeedQuery) -> Vec<(u64, u8, u64)> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut q = base.clone();
        q.cursor = cursor.clone();
        let page = db.list_changes(&q).unwrap();
        for r in &page.changes {
            out.push((r.entity_id, r.kind.ord(), r.version_id));
        }
        match page.next_cursor {
            Some(tok) => cursor = Some(tok),
            None => break,
        }
    }
    out
}

/// A **second**, fully independent reference implementation of `list_changes` that shares
/// none of the production changefeed machinery — it does not call `collect_changes`,
/// `consider_version`, `build_raw_change`, or `BoundedChanges`. Instead it walks every hot
/// version (`visit_node_versions`/`visit_edge_versions`) and every cold version
/// (`scan_node_versions_cold`/`scan_edge_versions_cold`), and re-derives the filter,
/// classification, sort key, dedup, resume, and pagination from scratch here in the test.
///
/// This discharges the #3685 deferred follow-up: the existing `list_changes_reference`
/// oracle reuses `collect_changes`/`build_raw_change`, so it is only a *partial* differential
/// (it cannot catch a bug living inside those shared helpers). This one is a genuine
/// hand-rolled cross-check. The semantics replicated below are those of `build_raw_change`
/// (`src/core/changefeed.rs`): half-open tx-window `contains(tx_start)`; valid-window
/// intersection with the tombstone-point (`contains(start)`) vs live-overlap (`overlaps`)
/// distinction; label equality; Created/Modified/Deleted classification; the
/// `(tx_wallclock, tx_logical, kind_ord, entity_id, version_id)` sort key; strict
/// `> resume_after`; cross-tier dedup by `(kind_ord, version_id)` keeping the hot copy.
fn list_changes_reference_independent(
    db: &AletheiaDB,
    query: &ChangeFeedQuery,
) -> Result<ChangeFeedPage> {
    // Validate the windows exactly as production does.
    let tx_window = TimeRange::new(query.tx_from, query.tx_to)?;
    let valid_window = match (query.valid_from, query.valid_to) {
        (Some(from), Some(to)) => Some(TimeRange::new(from, to)?),
        (None, None) => None,
        _ => {
            return Err(crate::core::error::QueryError::InvalidParameter {
                parameter: "valid_time".to_string(),
                reason: "valid_from and valid_to must be supplied together".to_string(),
            }
            .into());
        }
    };
    let cursor = match &query.cursor {
        Some(token) => Some(ChangeCursor::decode(token)?),
        None => None,
    };
    let label = query.label.as_deref();
    let valid = valid_window.as_ref();

    // Namespace derivation (Issue #3349, PR3c), re-derived independently here: an entity's
    // namespace is immutable, carried on its anchor's ride-along key. Pre-scan every hot and
    // cold anchor (order-independent) into an entity-id -> Namespace map, so a delta resolves
    // to the same immutable namespace its anchor carries — matching production's final
    // (post tier-aware `resolve_unresolved_namespaces` fixup) output — without touching any
    // production namespace helper other than the pure `namespace_of` property reader.
    let mut node_namespaces: std::collections::HashMap<u64, Namespace> =
        std::collections::HashMap::new();
    let mut edge_namespaces: std::collections::HashMap<u64, Namespace> =
        std::collections::HashMap::new();
    let ns_tiered = {
        let hist = db.__test_historical_storage().read();
        hist.visit_node_versions(|v| {
            if let VersionData::Anchor { properties, .. } = &v.data {
                node_namespaces
                    .entry(v.node_id.as_u64())
                    .or_insert_with(|| namespace_of(properties));
            }
        });
        hist.visit_edge_versions(|v| {
            if let VersionData::Anchor { properties, .. } = &v.data {
                edge_namespaces
                    .entry(v.edge_id.as_u64())
                    .or_insert_with(|| namespace_of(properties));
            }
        });
        hist.tiered_storage_arc()
    };
    if let Some(tiered) = &ns_tiered {
        for v in tiered.scan_node_versions_cold()? {
            if let VersionData::Anchor { properties, .. } = &v.data {
                node_namespaces
                    .entry(v.node_id.as_u64())
                    .or_insert_with(|| namespace_of(properties));
            }
        }
        for v in tiered.scan_edge_versions_cold()? {
            if let VersionData::Anchor { properties, .. } = &v.data {
                edge_namespaces
                    .entry(v.edge_id.as_u64())
                    .or_insert_with(|| namespace_of(properties));
            }
        }
    }
    let node_namespace = |id: u64| node_namespaces.get(&id).cloned().unwrap_or_default();
    let edge_namespace = |id: u64| edge_namespaces.get(&id).cloned().unwrap_or_default();

    // Inline, from-scratch filter + classification. Returns the row iff it survives every
    // filter and the strict `> cursor` resume. No production helper is consulted.
    let consider = |version_id: u64,
                    entity_id: u64,
                    kind: EntityKind,
                    temporal: &crate::core::temporal::BiTemporalInterval,
                    label_id: InternedString,
                    prev_is_none: bool,
                    namespace: Namespace|
     -> Option<ChangeRecord> {
        // Structural (carry-forward / re-assertion) versions carry the
        // reserved tag bit 62 and are never changes.
        if version_id & (1u64 << 62) != 0 {
            return None;
        }
        let tx_range = temporal.transaction_time();
        // Half-open transaction-time window [t1, t2).
        if !tx_window.contains(tx_range.start()) {
            return None;
        }

        let valid_range = temporal.valid_time();
        let is_deletion = valid_range.is_empty();

        if let Some(vw) = valid {
            // Tombstone is a degenerate point at its instant; a live version is a range.
            let intersects = if is_deletion {
                vw.contains(valid_range.start())
            } else {
                valid_range.overlaps(vw)
            };
            if !intersects {
                return None;
            }
        }

        if let Some(filter) = label
            && GLOBAL_INTERNER.resolve_with(label_id, |s| s == filter) != Some(true)
        {
            return None;
        }

        let change_type = if is_deletion {
            ChangeType::Deleted
        } else if prev_is_none {
            ChangeType::Created
        } else {
            ChangeType::Modified
        };

        let label_str = GLOBAL_INTERNER
            .resolve_with(label_id, |s| s.to_string())
            .unwrap_or_default();
        let record = ChangeRecord {
            entity_id,
            version_id,
            kind,
            change_type,
            label: label_str,
            namespace,
            transaction_time_range: tx_range,
            valid_time_range: valid_range,
        };

        // Strict `> resume_after` on the derived sort key.
        if let Some(c) = cursor
            && record.cursor() <= c
        {
            return None;
        }
        Some(record)
    };

    let mut rows: Vec<ChangeRecord> = Vec::new();
    let mut seen: std::collections::HashSet<(u8, u64)> = std::collections::HashSet::new();

    // Hot tier: dedup wins go to the hot copy, so ingest it first.
    let tiered = {
        let hist = db.__test_historical_storage().read();
        hist.visit_node_versions(|v| {
            if let Some(rec) = consider(
                v.id.as_u64(),
                v.node_id.as_u64(),
                EntityKind::Node,
                &v.temporal,
                v.label,
                v.prev_version.is_none(),
                node_namespace(v.node_id.as_u64()),
            ) && seen.insert((rec.kind.ord(), rec.version_id))
            {
                rows.push(rec);
            }
        });
        hist.visit_edge_versions(|v| {
            if let Some(rec) = consider(
                v.id.as_u64(),
                v.edge_id.as_u64(),
                EntityKind::Edge,
                &v.temporal,
                v.label,
                v.prev_version.is_none(),
                edge_namespace(v.edge_id.as_u64()),
            ) && seen.insert((rec.kind.ord(), rec.version_id))
            {
                rows.push(rec);
            }
        });
        hist.tiered_storage_arc()
    };

    // Cold tier (full scan; skip versions already delivered by the hot tier).
    if let Some(tiered) = tiered {
        for v in tiered.scan_node_versions_cold()? {
            if let Some(rec) = consider(
                v.id.as_u64(),
                v.node_id.as_u64(),
                EntityKind::Node,
                &v.temporal,
                v.label,
                v.prev_version.is_none(),
                node_namespace(v.node_id.as_u64()),
            ) && seen.insert((rec.kind.ord(), rec.version_id))
            {
                rows.push(rec);
            }
        }
        for v in tiered.scan_edge_versions_cold()? {
            if let Some(rec) = consider(
                v.id.as_u64(),
                v.edge_id.as_u64(),
                EntityKind::Edge,
                &v.temporal,
                v.label,
                v.prev_version.is_none(),
                edge_namespace(v.edge_id.as_u64()),
            ) && seen.insert((rec.kind.ord(), rec.version_id))
            {
                rows.push(rec);
            }
        }
    }

    // Deterministic order, then bound to the page and compute the continuation cursor.
    let limit = query.limit.max(1);
    rows.sort_by_key(|r| r.cursor());
    let has_more = rows.len() > limit;
    rows.truncate(limit);
    let next_cursor = if has_more {
        rows.last().map(|r| r.cursor().encode())
    } else {
        None
    };

    Ok(ChangeFeedPage {
        changes: rows,
        next_cursor,
    })
}

/// Assert the production path and the **independent** hand-rolled oracle produce a
/// byte-identical page (`changes` Vec + `next_cursor`). Returns the production page.
fn assert_parity_independent(db: &AletheiaDB, query: &ChangeFeedQuery) -> ChangeFeedPage {
    let got = db.list_changes(query).expect("list_changes ok");
    let want = list_changes_reference_independent(db, query).expect("independent reference ok");
    assert_eq!(
        got.changes, want.changes,
        "page rows must match the independent oracle"
    );
    assert_eq!(
        got.next_cursor, want.next_cursor,
        "next_cursor must match the independent oracle"
    );
    got
}

// Defense-in-depth: the independent (non-shared-helper) oracle agrees with production over a
// mixed hot+cold fixture. This is expected to PASS — production is already correct; it guards
// against a latent bug hiding inside the shared `build_raw_change`/`collect_changes` helpers
// that the first `list_changes_reference` oracle cannot see (#3685).
#[test]
fn independent_oracle_matches_production_mixed_tiers() {
    let db = AletheiaDB::new().unwrap();
    // Hot tier: a handful of real committed node versions (create + modify).
    let (hid, _t) = db
        .write_with_timestamp(|tx| tx.create_node("Person", props("hot-alice")))
        .unwrap();
    db.write(|tx| {
        tx.update_node(hid, props("hot-alice-v2"))?;
        Ok::<_, Error>(())
    })
    .unwrap();
    db.write(|tx| {
        tx.create_node("Company", props("hot-acme"))?;
        Ok::<_, Error>(())
    })
    .unwrap();

    // Cold tier: synthetic node + edge versions (distinct high ids so no dual-tier overlap),
    // including a tombstone to exercise the Deleted classification path.
    let nodes = vec![
        cold_node(1000, 1000, ts(50), "Person"),
        cold_node(1001, 1001, ts(60), "Company"),
        cold_node_tomb(1002, 1003, ts(70), ts(65)),
    ];
    let edges = vec![
        cold_edge(2000, 2000, ts(55), "KNOWS"),
        cold_edge(2001, 2001, ts(80), "WORKS_AT"),
    ];
    let _dir = attach_cold(&db, &nodes, &edges);

    let (from, to) = all();
    // Whole-timeline scans at several limits (exercise pagination + next_cursor).
    for limit in [1usize, 2, 3, 5, 100] {
        assert_parity_independent(&db, &query(from, to, limit));
    }
    // Label-filtered scan.
    let mut q = query(from, to, 100);
    q.label = Some("Person".to_string());
    assert_parity_independent(&db, &q);
    // Narrow cold-only tx window.
    assert_parity_independent(&db, &query(ts(40), ts(90), 100));
}

// RED: fails until the ColdChangeDirectory pushdown lands (#3677).
//
// AC1 measurement: a bounded, narrowly-windowed `list_changes` over a large cold tier must
// decode only the handful of versions in the window, not every cold version. Today the cold
// scan decodes all 200 (see the "no `version_id` early-stop" correctness note in
// `redb_cold_storage`), so this asserts the target the green phase must reach.
#[test]
fn cold_directory_decodes_only_window() {
    let db = AletheiaDB::new().unwrap();

    // 200 cold node versions spread across a wide tx-time range (tx = i * 1000 µs).
    let nodes: Vec<_> = (1..=200u64)
        .map(|i| cold_node(i, i, ts((i as i64) * 1000), "Person"))
        .collect();
    let _dir = attach_cold(&db, &nodes, &[]);

    // A narrow, recent tx-window matching only versions i in {196,197,198,199,200}.
    let q = query(ts(195_500), ts(201_000), 5);

    // Warm-up: trigger the lazy (non-counter-incrementing) directory seed before measuring, so
    // the reset+measure below sees only query-time point-read decodes.
    let _ = db.list_changes(&q).unwrap();
    crate::storage::redb_cold_storage::reset_cold_decode_counter();
    let page = db.list_changes(&q).unwrap();
    let decoded = crate::storage::redb_cold_storage::cold_decode_count();

    // Sanity: the window really does match only a small set.
    assert_eq!(
        page.changes.len(),
        5,
        "window should surface exactly 5 rows"
    );

    assert!(
        decoded <= 20,
        "expected windowed query to decode only window candidates, decoded {decoded} of 200"
    );
}

// 1 -----------------------------------------------------------------------------------------
#[test]
fn parity_hot_only() {
    let db = AletheiaDB::new().unwrap();
    for i in 0..50 {
        db.write(|tx| {
            tx.create_node("Person", props(&format!("n{i}")))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    }
    let (from, to) = all();
    for limit in [1usize, 7, 10, 49, 50, 100] {
        assert_parity(&db, &query(from, to, limit));
    }
}

// 2 -----------------------------------------------------------------------------------------
#[test]
fn parity_cold_only() {
    let db = AletheiaDB::new().unwrap();
    let nodes: Vec<_> = (0..20)
        .map(|i| cold_node(1000 + i, 5000 + i, ts(100 + i as i64), "ColdNode"))
        .collect();
    let edges: Vec<_> = (0..10)
        .map(|i| cold_edge(2000 + i, 6000 + i, ts(200 + i as i64), "ColdEdge"))
        .collect();
    let _dir = attach_cold(&db, &nodes, &edges);

    let (from, to) = all();
    for limit in [1usize, 5, 15, 29, 30, 100] {
        let page = assert_parity(&db, &query(from, to, limit));
        assert!(page.changes.len() <= limit.max(1));
    }
}

// 3 -----------------------------------------------------------------------------------------
#[test]
fn parity_mixed_tiers_dedup() {
    let db = AletheiaDB::new().unwrap();
    // Real hot writes.
    for i in 0..15 {
        db.write(|tx| {
            tx.create_node("Person", props(&format!("hot{i}")))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    }
    // Pick one hot version and mirror it into cold to create a *dual-tier* version.
    let full = db.list_changes(&query(all().0, all().1, 1000)).unwrap();
    let dual = &full.changes[3];
    let dual_vid = dual.version_id;
    let dual_entity = dual.entity_id;
    let dual_version = hot_node_version(&db, dual_vid);

    let mut cold_nodes = vec![dual_version];
    cold_nodes.extend((0..10).map(|i| cold_node(9000 + i, 7000 + i, ts(50 + i as i64), "Cold")));
    let _dir = attach_cold(&db, &cold_nodes, &[]);

    let (from, to) = all();
    for limit in [1usize, 3, 10, 25, 100] {
        assert_parity(&db, &query(from, to, limit));
    }
    // Full drain: the dual-tier version appears exactly once across all pages.
    let drained = drain_all(&db, &query(from, to, 4));
    let dual_hits = drained
        .iter()
        .filter(|(eid, kind, vid)| {
            *eid == dual_entity && *kind == EntityKind::Node.ord() && *vid == dual_vid
        })
        .count();
    assert_eq!(dual_hits, 1, "dual-tier version must appear exactly once");
}

// 3b ----------------------------------------------------------------------------------------
/// Cold-tier LRU **anchor-split** namespace derivation (Issue #3349, PR3c
/// security fix). Models the state produced by `MigrationPolicy::aggressive()` /
/// `enable_lru`: a non-default entity's frequently-accessed **anchor stays HOT**
/// while an older **delta migrates COLD**. The cold scan sees the delta but not
/// its covering anchor, so its running anchor→namespace map MISSES.
///
/// The buggy behavior failed **open** to `default` (a real, subscribable
/// namespace): the change leaked to `default`-scoped subscribers and was hidden
/// from its own namespace's. The fix makes the derivation **tier-aware** at the
/// historical layer — reconstructing the delta across both tiers to recover its
/// REAL namespace (`agent:a`) — never `default`.
#[test]
fn cold_lru_anchor_split_derives_real_namespace_not_default() {
    use crate::core::namespace::{Namespace, NamespaceScope};

    let db = AletheiaDB::new().unwrap();

    // Real hot write: a non-default entity. Its anchor (v1) stays HOT and carries
    // the immutable `__aletheia_ns = agent:a` ride-along key.
    let node = db
        .create_node_in_namespace("Person", props("Alice"), "agent:a")
        .unwrap();

    // Learn the anchor's version id + tx-time from the (hot-only) feed.
    let (from, to) = all();
    let base = db.list_changes(&query(from, to, 100)).unwrap();
    let anchor_rec = base
        .changes
        .iter()
        .find(|r| r.entity_id == node.as_u64())
        .expect("anchor change present");
    assert_eq!(
        anchor_rec.namespace.as_str(),
        "agent:a",
        "hot anchor must resolve to its real namespace"
    );
    let anchor_vid = anchor_rec.version_id;
    let anchor_tx = anchor_rec.transaction_time_range.start();

    // Extract the anchor's stored properties (which include the ride-along key).
    let anchor_version = hot_node_version(&db, anchor_vid);
    let anchor_props = match &anchor_version.data {
        VersionData::Anchor { properties, .. } => properties.clone(),
        _ => panic!("v1 must be an anchor"),
    };

    // Build a synthetic COLD delta for the SAME node, chaining back to the HOT
    // anchor via `prev_version`. The delta changes only `name`, so it never
    // touches the immutable namespace key — exactly as a real update delta does.
    let new_props = PropertyMapBuilder::from_map(anchor_props.clone())
        .insert("name", "Alice2")
        .build();
    let delta_vid = anchor_vid + 1_000_000; // unused id, never in hot
    let delta_tx = ts(anchor_tx.wallclock() + 1_000_000);
    let delta = NodeVersion::new_delta(
        VersionId::new(delta_vid).unwrap(),
        node,
        BiTemporalInterval::now(delta_tx, delta_tx),
        anchor_version.label,
        &anchor_props,
        &new_props,
        VersionId::new(anchor_vid).unwrap(),
    );

    // Cold tier holds ONLY the delta; the anchor remains hot (the LRU split).
    let _dir = attach_cold(&db, &[delta], &[]);

    // The production path (and the byte-identical oracle) must attribute the cold
    // delta to `agent:a`, not `default`.
    let page = assert_parity(&db, &query(from, to, 100));
    let cold_rec = page
        .changes
        .iter()
        .find(|r| r.version_id == delta_vid)
        .expect("cold delta change present in feed");

    assert_eq!(
        cold_rec.namespace.as_str(),
        "agent:a",
        "cold LRU-split delta must derive its REAL namespace tier-aware, not `default`"
    );
    assert_ne!(
        cold_rec.namespace,
        Namespace::default(),
        "must never fail open to the real, subscribable `default` namespace"
    );

    // Scope semantics: the real-namespace reader receives it; `default` does NOT;
    // `All` does.
    let ns_a = NamespaceScope::Single(Namespace::new("agent:a").unwrap());
    let ns_default = NamespaceScope::Single(Namespace::default());
    assert!(
        ns_a.contains(&cold_rec.namespace),
        "agent:a-scoped reader must receive the cold delta"
    );
    assert!(
        !ns_default.contains(&cold_rec.namespace),
        "default-scoped reader must NOT receive a non-default entity's cold delta"
    );
    assert!(
        NamespaceScope::All.contains(&cold_rec.namespace),
        "All-scoped reader must receive it"
    );
}

// 4 -----------------------------------------------------------------------------------------
#[test]
fn parity_empty_window() {
    let db = AletheiaDB::new().unwrap();
    db.write(|tx| {
        tx.create_node("Person", props("a"))?;
        Ok::<_, Error>(())
    })
    .unwrap();
    let _dir = attach_cold(&db, &[cold_node(1, 42, ts(5), "Cold")], &[]);
    let now = time::now();
    let page = assert_parity(&db, &query(now, now, 100));
    assert!(page.changes.is_empty(), "empty window yields no rows");
    assert!(page.next_cursor.is_none());
}

// 5 -----------------------------------------------------------------------------------------
#[test]
fn parity_limit_smaller_than_matches() {
    let db = AletheiaDB::new().unwrap();
    for i in 0..50 {
        db.write(|tx| {
            tx.create_node("Person", props(&format!("n{i}")))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    }
    let (from, to) = all();
    let page = assert_parity(&db, &query(from, to, 10));
    assert_eq!(page.changes.len(), 10);
    assert!(page.next_cursor.is_some(), "has_more page carries a cursor");
}

// 6 -----------------------------------------------------------------------------------------
#[test]
fn limit_spans_hot_cold_boundary() {
    let db = AletheiaDB::new().unwrap();
    for i in 0..5 {
        db.write(|tx| {
            tx.create_node("Person", props(&format!("hot{i}")))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    }
    // Cold versions interleaved in tx-time with the hot ones (hot commit near time::now()).
    let cold_nodes: Vec<_> = (0..5)
        .map(|i| cold_node(4000 + i, 8000 + i, ts(10 + i as i64), "Cold"))
        .collect();
    let _dir = attach_cold(&db, &cold_nodes, &[]);

    let (from, to) = all();
    // Sweep the page boundary across the whole merged sequence.
    for limit in 1..=11 {
        assert_parity(&db, &query(from, to, limit));
    }
    // Full drain has no dup / gap: exactly the unbounded row set.
    let unbounded = db.list_changes(&query(from, to, 10_000)).unwrap();
    let drained = drain_all(&db, &query(from, to, 3));
    let want: Vec<_> = unbounded
        .changes
        .iter()
        .map(|r| (r.entity_id, r.kind.ord(), r.version_id))
        .collect();
    assert_eq!(drained, want, "paged drain equals unbounded, no dup/gap");
}

// 7 -----------------------------------------------------------------------------------------
#[test]
fn cursor_resume_after_cold_page() {
    let db = AletheiaDB::new().unwrap();
    for i in 0..8 {
        db.write(|tx| {
            tx.create_node("Person", props(&format!("h{i}")))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    }
    let cold_nodes: Vec<_> = (0..8)
        .map(|i| cold_node(4100 + i, 8100 + i, ts(20 + i as i64), "Cold"))
        .collect();
    let _dir = attach_cold(&db, &cold_nodes, &[]);

    let (from, to) = all();
    let unbounded = db.list_changes(&query(from, to, 10_000)).unwrap();
    let want: Vec<_> = unbounded
        .changes
        .iter()
        .map(|r| (r.entity_id, r.kind.ord(), r.version_id))
        .collect();
    for page_size in [1usize, 2, 5, 7] {
        let drained = drain_all(&db, &query(from, to, page_size));
        assert_eq!(
            drained, want,
            "resume union equals unbounded @page={page_size}"
        );
    }
}

// 8 -----------------------------------------------------------------------------------------
#[test]
fn resume_across_version_id_inversion() {
    // Craft two cold versions where the SMALLER version_id carries the LARGER tx-time. This is
    // a *static* reproduction of the on-disk state a version_id/tx-time inversion produces — a
    // guard against a naive `version_id`-range early-stop implementation, not a live
    // concurrent race (the production scan decodes every entry, so there is no early-stop for
    // this to defeat; the test asserts scan/resume ordering follows tx-time via ChangeCursor,
    // never version_id). A true concurrency test that drives two racing commits is a
    // documented follow-up.
    let db = AletheiaDB::new().unwrap();
    let earlier_txn_bigger_vid = cold_node(500, 100, ts(1_000), "Cold"); // vid 500, tx 1000
    let later_txn_smaller_vid = cold_node(100, 200, ts(2_000), "Cold"); // vid 100, tx 2000
    let _dir = attach_cold(&db, &[earlier_txn_bigger_vid, later_txn_smaller_vid], &[]);

    let (from, to) = all();
    // Parity at every page size.
    for limit in [1usize, 2, 3] {
        assert_parity(&db, &query(from, to, limit));
    }
    // Page-by-1 order must be tx-time ascending: entity 100 (tx 1000) then entity 200 (tx 2000).
    let drained = drain_all(&db, &query(from, to, 1));
    assert_eq!(
        drained,
        vec![
            (100u64, EntityKind::Node.ord(), 500u64),
            (200u64, EntityKind::Node.ord(), 100u64),
        ],
        "ordering follows tx-time, not version_id"
    );
}

// 9 -----------------------------------------------------------------------------------------
#[test]
fn tombstone_valid_window_boundary() {
    let db = AletheiaDB::new().unwrap();
    // Deletion recorded at tx=1000, valid instant v=500.
    let tomb = cold_node_tomb(700, 300, ts(1_000), ts(500));
    let _dir = attach_cold(&db, &[tomb], &[]);

    let (from, to) = all();
    // Window [500, 501) contains v=500 -> deletion included.
    let mut q_in = query(from, to, 100);
    q_in.valid_from = Some(ts(500));
    q_in.valid_to = Some(ts(501));
    let page_in = assert_parity(&db, &q_in);
    assert_eq!(page_in.changes.len(), 1);
    assert_eq!(page_in.changes[0].change_type, ChangeType::Deleted);

    // Window [499, 500) excludes v=500 (half-open) -> deletion excluded.
    let mut q_out = query(from, to, 100);
    q_out.valid_from = Some(ts(499));
    q_out.valid_to = Some(ts(500));
    let page_out = assert_parity(&db, &q_out);
    assert!(
        page_out.changes.is_empty(),
        "tombstone excluded when window omits v"
    );
}

// 10 ----------------------------------------------------------------------------------------
#[test]
fn half_open_tx_boundary() {
    let db = AletheiaDB::new().unwrap();
    let at_from = cold_node(810, 410, ts(1_000), "Cold");
    let at_to = cold_node(820, 420, ts(2_000), "Cold");
    let _dir = attach_cold(&db, &[at_from, at_to], &[]);

    // Window [1000, 2000): includes the tx=1000 row, excludes the tx=2000 row.
    let page = assert_parity(&db, &query(ts(1_000), ts(2_000), 100));
    let ids: Vec<u64> = page.changes.iter().map(|r| r.entity_id).collect();
    assert_eq!(ids, vec![410], "tx_from included, tx_to excluded");
}

// 11 ----------------------------------------------------------------------------------------
#[test]
fn empty_cold_tier() {
    let db = AletheiaDB::new().unwrap();
    db.write(|tx| {
        tx.create_node("Person", props("a"))?;
        Ok::<_, Error>(())
    })
    .unwrap();
    let _dir = attach_cold(&db, &[], &[]); // tiered enabled, nothing migrated
    let (from, to) = all();
    let page = assert_parity(&db, &query(from, to, 100));
    assert_eq!(page.changes.len(), 1);
}

// 12 ----------------------------------------------------------------------------------------
#[test]
fn cold_disabled_config() {
    let db = AletheiaDB::new().unwrap();
    for i in 0..5 {
        db.write(|tx| {
            tx.create_node("Person", props(&format!("n{i}")))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    }
    let (from, to) = all();
    // No tiered storage attached -> cold branch skipped entirely.
    for limit in [1usize, 3, 5, 100] {
        assert_parity(&db, &query(from, to, limit));
    }
}

// 13 ----------------------------------------------------------------------------------------
#[test]
fn limit_zero_floors_to_one() {
    let db = AletheiaDB::new().unwrap();
    for i in 0..3 {
        db.write(|tx| {
            tx.create_node("Person", props(&format!("n{i}")))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    }
    let (from, to) = all();
    let page = assert_parity(&db, &query(from, to, 0));
    assert_eq!(page.changes.len(), 1, "limit 0 floors to 1 row");
    assert!(
        page.next_cursor.is_some(),
        "cursor present since more remain"
    );
}

// 14 ----------------------------------------------------------------------------------------
#[test]
fn label_filter_pushdown_parity() {
    let db = AletheiaDB::new().unwrap();
    db.write(|tx| {
        tx.create_node("Person", props("p"))?;
        Ok::<_, Error>(())
    })
    .unwrap();
    db.write(|tx| {
        tx.create_node("Widget", props("w"))?;
        Ok::<_, Error>(())
    })
    .unwrap();
    let cold_nodes = vec![
        cold_node(3100, 9100, ts(30), "Person"),
        cold_node(3101, 9101, ts(31), "Widget"),
    ];
    let cold_edges = vec![cold_edge(3200, 9200, ts(40), "KNOWS")];
    let _dir = attach_cold(&db, &cold_nodes, &cold_edges);

    let (from, to) = all();
    for lbl in ["Person", "Widget", "KNOWS", "Nonexistent"] {
        let mut q = query(from, to, 100);
        q.label = Some(lbl.to_string());
        let page = assert_parity(&db, &q);
        assert!(
            page.changes.iter().all(|r| r.label == lbl),
            "only matching-label rows for {lbl}"
        );
    }
}

// 15 ----------------------------------------------------------------------------------------
#[test]
fn valid_window_pushdown_parity() {
    let db = AletheiaDB::new().unwrap();
    // Live node valid from t=100 (open), and a tombstone at valid instant 500.
    let live = cold_node(3300, 9300, ts(100), "Cold");
    let tomb = cold_node_tomb(3301, 9301, ts(1_000), ts(500));
    let _dir = attach_cold(&db, &[live, tomb], &[]);

    let (from, to) = all();
    for (vf, vt) in [(50i64, 200i64), (400, 600), (600, 700), (0, 2_000)] {
        let mut q = query(from, to, 100);
        q.valid_from = Some(ts(vf));
        q.valid_to = Some(ts(vt));
        assert_parity(&db, &q);
    }
}

// 16 ----------------------------------------------------------------------------------------
#[test]
fn candidate_set_is_bounded() {
    // 500 hot matches, page limit 10. After the pushdown the candidate working set the query
    // holds for pagination must be O(page) — not O(total matches). Before the pushdown this
    // was 500 (the whole match set), which is the RED failure this asserts against.
    let db = AletheiaDB::new().unwrap();
    for i in 0..500 {
        db.write(|tx| {
            tx.create_node("Person", props(&format!("n{i}")))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    }
    let (from, to) = all();
    let limit = 10usize;
    let page = assert_parity(&db, &query(from, to, limit));
    assert_eq!(page.changes.len(), limit);
    let candidates = LAST_LIST_CHANGES_CANDIDATES.with(|c| c.get());
    assert!(
        candidates <= limit + 1,
        "hot candidate working set must be bounded to limit+1, got {candidates}"
    );
}

// 16b: mixed-tier candidate bound (hot+cold each bounded to limit+1).
#[test]
fn candidate_set_is_bounded_mixed() {
    let db = AletheiaDB::new().unwrap();
    for i in 0..200 {
        db.write(|tx| {
            tx.create_node("Person", props(&format!("n{i}")))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    }
    let cold_nodes: Vec<_> = (0..200)
        .map(|i| cold_node(20_000 + i, 30_000 + i, ts(1 + i as i64), "Cold"))
        .collect();
    let _dir = attach_cold(&db, &cold_nodes, &[]);
    let (from, to) = all();
    let limit = 10usize;
    assert_parity(&db, &query(from, to, limit));
    let candidates = LAST_LIST_CHANGES_CANDIDATES.with(|c| c.get());
    assert!(
        candidates <= 2 * (limit + 1),
        "merged candidate set must be bounded to 2*(limit+1), got {candidates}"
    );
}

// 17 ----------------------------------------------------------------------------------------
/// Differentially validate the RESUME path against the oracle with a real mid-stream cursor.
///
/// Every other `assert_parity` call site passes a cursor-less query, so the oracle's resume
/// branch (`if let Some(c) = cursor { changes.retain(|r| r.cursor > c) }`) would otherwise be
/// dead code. Here we walk the whole hot+cold stream page-by-page and `assert_parity` each
/// *resumed* page (cursor set to a genuine interior `next_cursor`), so the production in-scan
/// `> cursor` filter is checked against the independent post-merge-retain oracle.
#[test]
fn resume_parity_midstream() {
    let db = AletheiaDB::new().unwrap();
    for i in 0..12 {
        db.write(|tx| {
            tx.create_node("Person", props(&format!("h{i}")))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    }
    let cold_nodes: Vec<_> = (0..12)
        .map(|i| cold_node(4300 + i, 8300 + i, ts(60 + i as i64), "Cold"))
        .collect();
    let _dir = attach_cold(&db, &cold_nodes, &[]);

    let (from, to) = all();
    for page_size in [1usize, 3, 5] {
        let mut cursor: Option<String> = None;
        let mut resumed_pages = 0usize;
        loop {
            let mut q = query(from, to, page_size);
            q.cursor = cursor.clone();
            // Only interior (resumed) pages carry a cursor — parity-check those so the oracle's
            // resume branch actually executes.
            if cursor.is_some() {
                assert_parity(&db, &q);
                resumed_pages += 1;
            }
            let page = db.list_changes(&q).unwrap();
            match page.next_cursor {
                Some(tok) => cursor = Some(tok),
                None => break,
            }
        }
        assert!(
            resumed_pages > 0,
            "expected at least one mid-stream resumed page @page={page_size}"
        );
    }
}

// 18 ----------------------------------------------------------------------------------------
/// The tightest correctness case: a page that interleaves rows from BOTH tiers while BOTH
/// tiers individually hold far more matches than the bound (heavy eviction in each). This is
/// where the per-tier `bound = limit + 1` proof is load-bearing: if the bounded heap dropped a
/// true top-N row from one tier because the *other* tier also contributed to the page, the
/// paged result would diverge from the unbounded oracle. Asserts order-sensitive byte equality.
#[test]
fn parity_both_tiers_over_bound_interleaved() {
    let db = AletheiaDB::new().unwrap();

    // Insert 100 HOT node versions directly at controlled EVEN tx-times (ts 2,4,…,200). Real
    // `db.write` commits cluster at `time::now()` and cannot be interleaved at the microsecond
    // level with small synthetic cold timestamps, so we drive the low-level historical insert
    // to place hot rows exactly between the cold ones.
    let hot_label = GLOBAL_INTERNER.intern("Hot").unwrap();
    {
        let hist = db.__test_historical_storage();
        let mut w = hist.write();
        for i in 0..100u64 {
            let t = ts(2 + (i as i64) * 2); // 2,4,…,200
            w.add_node_version(
                NodeId::new(60_000 + i).unwrap(),
                VersionId::new(70_000 + i).unwrap(),
                t,
                t,
                hot_label,
                PropertyMap::new(),
                false,
            )
            .unwrap();
        }
    }

    // 100 COLD node versions at controlled ODD tx-times (ts 1,3,…,199).
    let cold_nodes: Vec<_> = (0..100u64)
        .map(|i| cold_node(40_000 + i, 50_000 + i, ts(1 + (i as i64) * 2), "Cold"))
        .collect();
    let _dir = attach_cold(&db, &cold_nodes, &[]);

    let (from, to) = all();
    // Merged cursor order alternates cold(ts1), hot(ts2), cold(ts3), hot(ts4), … so any page of
    // the smallest L (L < 100) interleaves both tiers, and with bound = L+1 ≪ 100 BOTH tiers
    // evict heavily during their scans.
    for limit in [2usize, 5, 10, 25, 50] {
        let page = assert_parity(&db, &query(from, to, limit));
        assert_eq!(page.changes.len(), limit);
        let has_hot = page.changes.iter().any(|r| r.label == "Hot");
        let has_cold = page.changes.iter().any(|r| r.label == "Cold");
        assert!(
            has_hot && has_cold,
            "page must interleave BOTH tiers @limit={limit}"
        );
    }

    // Paginated drain must equal the unbounded scan exactly (order-sensitive, no dup/gap).
    let unbounded = db.list_changes(&query(from, to, 10_000)).unwrap();
    let want: Vec<_> = unbounded
        .changes
        .iter()
        .map(|r| (r.entity_id, r.kind.ord(), r.version_id))
        .collect();
    assert_eq!(want.len(), 200, "all 200 versions visible unbounded");
    let drained = drain_all(&db, &query(from, to, 7));
    assert_eq!(
        drained, want,
        "paged drain equals unbounded across both over-bound tiers"
    );
}

// ==========================================================================================
// Issue #3677: cold-tier directory pushdown — green-phase coverage.
//
// These run with the ColdChangeDirectory active (it is always on for an attached cold tier),
// so they double as the parity regression guard for the pushdown. `attach_cold_with_max` lets
// a test force a tiny directory budget (eviction) and reach the directory for white-box
// eligibility probes.
// ==========================================================================================

/// Like [`attach_cold`], but with a caller-chosen directory budget; returns the tiered handle
/// so a test can probe the directory (`eligible_candidates`, `len`, `is_complete`).
fn attach_cold_with_max(
    db: &AletheiaDB,
    nodes: &[NodeVersion],
    edges: &[EdgeVersion],
    max_entries: usize,
) -> (tempfile::TempDir, Arc<TieredStorage>) {
    let dir = tempfile::tempdir().unwrap();
    let cold =
        Arc::new(RedbColdStorage::with_default_config(dir.path().join("cold.redb")).unwrap());
    for v in nodes {
        cold.store_node_version(v).unwrap();
    }
    for v in edges {
        cold.store_edge_version(v).unwrap();
    }
    let config = crate::storage::tiered_storage::TieredStorageConfig {
        cold_change_directory_max_entries: max_entries,
        ..Default::default()
    };
    let tiered = Arc::new(TieredStorage::new(config, cold));
    db.__test_historical_storage()
        .write()
        .set_tiered_storage(tiered.clone());
    (dir, tiered)
}

// D1 --------------------------------------------------------------------------------------
#[test]
fn cold_directory_parity_hot_only() {
    let db = AletheiaDB::new().unwrap();
    for i in 0..40 {
        db.write(|tx| {
            tx.create_node("Person", props(&format!("h{i}")))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    }
    // Empty cold tier still activates the directory-backed cold path.
    let _dir = attach_cold(&db, &[], &[]);
    let (from, to) = all();
    for limit in [1usize, 5, 10, 40, 100] {
        assert_parity(&db, &query(from, to, limit));
        assert_parity_independent(&db, &query(from, to, limit));
    }
}

// D2 --------------------------------------------------------------------------------------
#[test]
fn cold_directory_parity_cold_only() {
    let db = AletheiaDB::new().unwrap();
    let nodes: Vec<_> = (0..20)
        .map(|i| cold_node(1_000 + i, 5_000 + i, ts(100 + i as i64), "ColdNode"))
        .collect();
    let edges: Vec<_> = (0..10)
        .map(|i| cold_edge(2_000 + i, 6_000 + i, ts(200 + i as i64), "ColdEdge"))
        .collect();
    let _dir = attach_cold(&db, &nodes, &edges);
    let (from, to) = all();
    for limit in [1usize, 5, 15, 29, 30, 100] {
        assert_parity(&db, &query(from, to, limit));
        assert_parity_independent(&db, &query(from, to, limit));
    }
}

// D3 --------------------------------------------------------------------------------------
#[test]
fn cold_directory_parity_mixed_tiers() {
    let db = AletheiaDB::new().unwrap();
    for i in 0..15 {
        db.write(|tx| {
            tx.create_node("Person", props(&format!("hot{i}")))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    }
    let nodes = vec![
        cold_node(1_000, 1_000, ts(50), "Person"),
        cold_node(1_001, 1_001, ts(60), "Company"),
        cold_node_tomb(1_002, 1_003, ts(70), ts(65)),
    ];
    let edges = vec![
        cold_edge(2_000, 2_000, ts(55), "KNOWS"),
        cold_edge(2_001, 2_001, ts(80), "WORKS_AT"),
    ];
    let _dir = attach_cold(&db, &nodes, &edges);
    let (from, to) = all();
    for limit in [1usize, 2, 3, 5, 100] {
        assert_parity(&db, &query(from, to, limit));
        assert_parity_independent(&db, &query(from, to, limit));
    }
    // Cold-only narrow window through the directory.
    assert_parity_independent(&db, &query(ts(40), ts(90), 100));
}

// D4 --------------------------------------------------------------------------------------
/// Directory ordering follows tx-time (`ChangeCursor`), never `version_id`: a smaller
/// version_id carrying a larger tx-time still pages after. Byte-parity + a small decode count
/// (only the two window candidates are point-read).
#[test]
fn cold_directory_version_id_inversion_parity() {
    let db = AletheiaDB::new().unwrap();
    let earlier_txn_bigger_vid = cold_node(500, 100, ts(1_000), "Cold"); // vid 500, tx 1000
    let later_txn_smaller_vid = cold_node(100, 200, ts(2_000), "Cold"); // vid 100, tx 2000
    let _dir = attach_cold(&db, &[earlier_txn_bigger_vid, later_txn_smaller_vid], &[]);

    let (from, to) = all();
    for limit in [1usize, 2, 3] {
        assert_parity(&db, &query(from, to, limit));
    }
    let drained = drain_all(&db, &query(from, to, 1));
    assert_eq!(
        drained,
        vec![
            (100u64, EntityKind::Node.ord(), 500u64),
            (200u64, EntityKind::Node.ord(), 100u64),
        ],
        "ordering follows tx-time, not version_id"
    );

    // Only the two in-window versions are decoded (point reads), not a full scan. The earlier
    // `assert_parity`/`drain_all` calls above already triggered the lazy directory seed, so the
    // reset+measure below sees only query-time point-read decodes.
    crate::storage::redb_cold_storage::reset_cold_decode_counter();
    let _ = db.list_changes(&query(from, to, 10)).unwrap();
    let decoded = crate::storage::redb_cold_storage::cold_decode_count();
    assert!(
        decoded <= 4,
        "expected only window candidates decoded, got {decoded}"
    );
}

// D5 --------------------------------------------------------------------------------------
/// A bounded query early-stops the ascending point-read walk after `bound` survivors, decoding
/// only ~`bound` versions even though the window matches all 200.
#[test]
fn cold_directory_early_stop_bound() {
    let db = AletheiaDB::new().unwrap();
    let nodes: Vec<_> = (1..=200u64)
        .map(|i| cold_node(i, i, ts((i as i64) * 1_000), "Person"))
        .collect();
    let _dir = attach_cold(&db, &nodes, &[]);

    // Whole-timeline window (all 200 match), small limit -> bound = limit + 1.
    let (from, to) = all();
    let limit = 5usize;
    // Warm-up: trigger the lazy (non-counter-incrementing) directory seed before measuring.
    let _ = db.list_changes(&query(from, to, limit)).unwrap();
    crate::storage::redb_cold_storage::reset_cold_decode_counter();
    let page = db.list_changes(&query(from, to, limit)).unwrap();
    let decoded = crate::storage::redb_cold_storage::cold_decode_count();
    assert_eq!(page.changes.len(), limit);
    assert!(
        decoded <= (limit as u64) + 2,
        "bounded walk must early-stop near bound, decoded {decoded} of 200"
    );
    // And it is still byte-identical to the oracle.
    assert_parity(&db, &query(from, to, limit));
}

// D6 --------------------------------------------------------------------------------------
/// Under a tiny budget a *recent* window (above the eviction watermark) stays on the fast
/// path: byte-parity and only the window candidates decoded.
#[test]
fn cold_directory_partial_coverage_recent_window() {
    let db = AletheiaDB::new().unwrap();
    let nodes: Vec<_> = (1..=200u64)
        .map(|i| cold_node(i, i, ts((i as i64) * 1_000), "Person"))
        .collect();
    // Budget 10 -> newest 10 retained (i = 191..=200), i = 1..=190 evicted.
    let (_dir, tiered) = attach_cold_with_max(&db, &nodes, &[], 10);
    // Seeding is lazy — trigger it before probing directory state.
    tiered.ensure_directory_seeded();
    assert!(tiered.cold_change_directory().is_seeded());
    assert!(!tiered.cold_change_directory().is_complete());
    assert_eq!(tiered.cold_change_directory().len(), 10);

    // Recent window matching i in {196..=200}, entirely above the watermark.
    let q = query(ts(195_500), ts(201_000), 5);
    assert!(
        tiered
            .cold_change_directory()
            .eligible_candidates(
                &TimeRange::new(ts(195_500), ts(201_000)).unwrap(),
                None,
                usize::MAX,
                false
            )
            .is_some(),
        "recent window must remain eligible under eviction"
    );

    crate::storage::redb_cold_storage::reset_cold_decode_counter();
    let page = db.list_changes(&q).unwrap();
    let decoded = crate::storage::redb_cold_storage::cold_decode_count();
    assert_eq!(page.changes.len(), 5);
    assert!(
        decoded <= 20,
        "recent-window query stays windowed under a tiny budget, decoded {decoded}"
    );
    assert_parity(&db, &q);
}

// D7 --------------------------------------------------------------------------------------
/// Under the same tiny budget an *old* window (below the watermark) degrades to the full scan:
/// still byte-correct, and confirmed to have taken the scan path (all versions decoded, and
/// `eligible_candidates` returns `None`).
#[test]
fn cold_directory_degrade_over_budget_parity() {
    let db = AletheiaDB::new().unwrap();
    let nodes: Vec<_> = (1..=200u64)
        .map(|i| cold_node(i, i, ts((i as i64) * 1_000), "Person"))
        .collect();
    let (_dir, tiered) = attach_cold_with_max(&db, &nodes, &[], 10);
    // Seeding is lazy — trigger it so the eviction watermark is established before probing.
    tiered.ensure_directory_seeded();

    // Old window matching i in {1..=5}, below the eviction watermark -> must degrade.
    let old_window = TimeRange::new(ts(500), ts(5_500)).unwrap();
    assert!(
        tiered
            .cold_change_directory()
            .eligible_candidates(&old_window, None, usize::MAX, false)
            .is_none(),
        "old window below watermark must degrade to scan"
    );

    let q = query(ts(500), ts(5_500), 100);
    crate::storage::redb_cold_storage::reset_cold_decode_counter();
    let page = db.list_changes(&q).unwrap();
    let decoded = crate::storage::redb_cold_storage::cold_decode_count();
    assert_eq!(
        page.changes.len(),
        5,
        "window matches exactly 5 old versions"
    );
    assert!(
        decoded >= 200,
        "degrade path performs the full cold scan, decoded {decoded}"
    );
    assert_parity(&db, &q);
}

// D8 --------------------------------------------------------------------------------------
/// The directory is seeded from the cold tier on first changefeed use (lazy seed), so a
/// freshly-built `TieredStorage` over a populated cold store answers with parity once seeded.
#[test]
fn cold_directory_startup_rebuild_parity() {
    let db = AletheiaDB::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cold =
        Arc::new(RedbColdStorage::with_default_config(dir.path().join("cold.redb")).unwrap());
    let nodes: Vec<_> = (0..25)
        .map(|i| cold_node(3_000 + i, 7_000 + i, ts(10 + i as i64), "Cold"))
        .collect();
    let edges: Vec<_> = (0..15)
        .map(|i| cold_edge(4_000 + i, 8_000 + i, ts(300 + i as i64), "ColdEdge"))
        .collect();
    for v in &nodes {
        cold.store_node_version(v).unwrap();
    }
    for v in &edges {
        cold.store_edge_version(v).unwrap();
    }

    // Fresh construction over the already-populated cold Arc: the directory is NOT seeded yet
    // (seeding is lazy, deferred to first changefeed use).
    let tiered = Arc::new(TieredStorage::with_default_config(cold));
    assert!(
        !tiered.cold_change_directory().is_seeded(),
        "directory is not seeded until first changefeed use"
    );
    // First changefeed use seeds it from the cold tier.
    tiered.ensure_directory_seeded();
    assert!(tiered.cold_change_directory().is_seeded());
    assert_eq!(
        tiered.cold_change_directory().len(),
        nodes.len() + edges.len(),
        "directory seeded from cold on first use"
    );
    assert!(tiered.cold_change_directory().is_complete());
    db.__test_historical_storage()
        .write()
        .set_tiered_storage(tiered);

    let (from, to) = all();
    for limit in [1usize, 5, 20, 40, 100] {
        assert_parity(&db, &query(from, to, limit));
        assert_parity_independent(&db, &query(from, to, limit));
    }
    drop(dir);
}

// D9 --------------------------------------------------------------------------------------
/// Directory correctness under concurrent hot→cold migration (AC4): writers create+update
/// nodes, a migrator loops `migrate_to_cold`, and a reader pages `list_changes` — all
/// concurrently. Each concurrent drain is duplicate-free, and after quiescence the paged drain
/// equals the unbounded ground truth (no gap, no dup).
#[test]
fn cold_directory_concurrent_migration_stress() {
    use crate::storage::migration::{MigrationPolicy, MigrationService};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let db = Arc::new(AletheiaDB::new().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let cold =
        Arc::new(RedbColdStorage::with_default_config(dir.path().join("cold.redb")).unwrap());
    let tiered = Arc::new(TieredStorage::with_default_config(cold.clone()));
    db.__test_historical_storage()
        .write()
        .set_tiered_storage(tiered);
    // age_threshold 0 => every non-head version is a migration candidate immediately.
    let policy = MigrationPolicy::builder()
        .age_threshold(Duration::ZERO)
        .min_hot_versions(1)
        .batch_size(1_000)
        .enabled(true)
        .build();
    let service = Arc::new(MigrationService::new(cold, policy));

    let stop = Arc::new(AtomicBool::new(false));
    let writers_done = Arc::new(AtomicBool::new(false));

    const WRITERS: u64 = 2;
    const PER_WRITER: u64 = 60;

    // Writers: create + update each node (2 versions; the anchor becomes migratable).
    let mut writer_handles = Vec::new();
    for w in 0..WRITERS {
        let db = db.clone();
        writer_handles.push(std::thread::spawn(move || {
            for i in 0..PER_WRITER {
                let name = format!("w{w}n{i}");
                let (id, _t) = db
                    .write_with_timestamp(|tx| tx.create_node("Person", props(&name)))
                    .unwrap();
                db.write(|tx| {
                    tx.update_node(id, props(&format!("{name}-v2")))?;
                    Ok::<_, Error>(())
                })
                .unwrap();
            }
        }));
    }

    // Migrator: loop migrate_to_cold until told to stop.
    let migrator = {
        let db = db.clone();
        let service = service.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let _ = db
                    .__test_historical_storage()
                    .write()
                    .migrate_to_cold(&service);
                std::thread::sleep(Duration::from_micros(200));
            }
        })
    };

    // Reader: drain repeatedly, concurrent with writes + migration; each drain is dup-free.
    let (from, to) = all();
    let reader = {
        let db = db.clone();
        let writers_done = writers_done.clone();
        std::thread::spawn(move || {
            let mut rounds = 0usize;
            loop {
                let drained = drain_all(&db, &query(from, to, 7));
                let mut seen = std::collections::HashSet::new();
                for k in &drained {
                    assert!(
                        seen.insert(*k),
                        "duplicate (entity,kind,version) within one concurrent drain: {k:?}"
                    );
                }
                rounds += 1;
                if writers_done.load(Ordering::Relaxed) && rounds > 3 {
                    break;
                }
            }
        })
    };

    for h in writer_handles {
        h.join().unwrap();
    }
    writers_done.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    stop.store(true, Ordering::Relaxed);
    migrator.join().unwrap();

    // Quiesce: migrate everything possible, then compare a paged drain to the unbounded truth.
    let _ = db
        .__test_historical_storage()
        .write()
        .migrate_to_cold(&service);
    let unbounded = db.list_changes(&query(from, to, 1_000_000)).unwrap();
    let want: Vec<_> = unbounded
        .changes
        .iter()
        .map(|r| (r.entity_id, r.kind.ord(), r.version_id))
        .collect();
    assert_eq!(
        want.len() as u64,
        WRITERS * PER_WRITER * 2,
        "every created + modified version is visible exactly once"
    );
    let drained = drain_all(&db, &query(from, to, 11));
    assert_eq!(
        drained, want,
        "paged drain equals unbounded across concurrent migration (no gap, no dup)"
    );
    drop(dir);
}

// D9b -------------------------------------------------------------------------------------
/// Directory correctness for cold-migrated **edges** (Issue #3677). The concurrent-migration
/// stress (D9) creates only nodes, so `migrate_to_cold`'s edge cursor-recording branch never
/// runs there. This test drives real node AND edge versions through `migrate_to_cold` so the
/// edge `record_cold_cursors` path executes, then asserts `list_changes` byte-parity (both
/// oracles) over a window spanning the cold-migrated edges — confirming the directory indexes
/// cold edges just as it does cold nodes.
#[test]
fn cold_directory_migrated_edge_cursor_recording_parity() {
    use crate::storage::migration::{MigrationPolicy, MigrationService};
    use std::time::Duration;

    let db = AletheiaDB::new().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cold =
        Arc::new(RedbColdStorage::with_default_config(dir.path().join("cold.redb")).unwrap());
    let tiered = Arc::new(TieredStorage::with_default_config(cold.clone()));
    db.__test_historical_storage()
        .write()
        .set_tiered_storage(tiered);

    // Build a small graph: two Person nodes plus a chain of edges between them. Each entity
    // gets a second version (update) so its anchor becomes a migration candidate while the
    // head stays hot.
    let (a, _t) = db
        .write_with_timestamp(|tx| tx.create_node("Person", props("alice")))
        .unwrap();
    let (b, _t) = db
        .write_with_timestamp(|tx| tx.create_node("Person", props("bob")))
        .unwrap();
    db.write(|tx| {
        tx.update_node(a, props("alice-v2"))?;
        tx.update_node(b, props("bob-v2"))?;
        Ok::<_, Error>(())
    })
    .unwrap();

    let mut edge_ids = Vec::new();
    for i in 0..4u64 {
        let (eid, _t) = db
            .write_with_timestamp(|tx| tx.create_edge(a, b, "KNOWS", props(&format!("edge-{i}"))))
            .unwrap();
        edge_ids.push(eid);
    }
    // Update each edge so its Created anchor becomes migratable (the head delta stays hot).
    db.write(|tx| {
        for (i, eid) in edge_ids.iter().enumerate() {
            tx.update_edge(*eid, props(&format!("edge-{i}-v2")))?;
        }
        Ok::<_, Error>(())
    })
    .unwrap();

    // age_threshold 0 + min_hot_versions 1 => every non-head version migrates immediately,
    // for BOTH nodes and edges.
    let policy = MigrationPolicy::builder()
        .age_threshold(Duration::ZERO)
        .min_hot_versions(1)
        .batch_size(1_000)
        .enabled(true)
        .build();
    let service = MigrationService::new(cold, policy);

    let migrated = db
        .__test_historical_storage()
        .write()
        .migrate_to_cold(&service)
        .unwrap();
    assert!(
        migrated >= edge_ids.len(),
        "at least each edge's anchor must migrate to cold (migrated={migrated})"
    );

    // The edge anchors now live in cold and were recorded in the ColdChangeDirectory by the
    // edge `record_cold_cursors` branch; the edge head deltas remain hot. A full-window
    // `list_changes` must therefore stitch the cold Created edges and hot Modified edges
    // together byte-identically to both oracles.
    let (from, to) = all();
    for limit in [1usize, 3, 5, 20, 100] {
        assert_parity(&db, &query(from, to, limit));
        assert_parity_independent(&db, &query(from, to, limit));
    }
    // Edge-type-filtered scan: only the cold-migrated + hot edges survive.
    let mut q = query(from, to, 100);
    q.label = Some("KNOWS".to_string());
    let page = assert_parity(&db, &q);
    assert_parity_independent(&db, &q);
    assert!(
        page.changes
            .iter()
            .any(|r| r.kind == EntityKind::Edge && r.change_type == ChangeType::Created),
        "a cold-migrated Created edge must appear in the KNOWS-filtered feed"
    );
    drop(dir);
}

// D10 -------------------------------------------------------------------------------------
/// FIX 1 regression (Issue #3677): a **failed** directory seed over a populated cold store must
/// degrade to the full cold scan, never serve an empty-but-"complete" directory that silently
/// drops every cold row. The fault-injection hook forces the streaming seed to error; the
/// directory latches `Degraded`, and `list_changes` still returns the full correct set
/// (byte-parity with the reference oracle).
#[test]
fn cold_directory_seed_failure_degrades_to_scan() {
    let db = AletheiaDB::new().unwrap();
    // Populate a cold tier with a spread of node + edge versions.
    let nodes: Vec<_> = (1..=50u64)
        .map(|i| cold_node(i, i, ts((i as i64) * 1_000), "Person"))
        .collect();
    let edges: Vec<_> = (1..=20u64)
        .map(|i| cold_edge(1_000 + i, 1_000 + i, ts((i as i64) * 1_500), "KNOWS"))
        .collect();
    let (_dir, tiered) = attach_cold_with_max(&db, &nodes, &edges, 1_000_000);

    // Force the streaming seed scan to fail over the populated store BEFORE any changefeed use.
    tiered
        .cold_storage()
        .as_redb()
        .set_fail_change_cursor_scan(true);

    // First changefeed use attempts the seed, which fails -> directory latches Degraded.
    let (from, to) = all();
    let q = query(from, to, 1_000);
    let page = db.list_changes(&q).unwrap();

    // (b) The degrade path was taken: the seed did not succeed, and the directory is permanently
    // degraded (never trusted) rather than left empty-but-"seeded".
    assert!(
        !tiered.cold_change_directory().is_seeded(),
        "a failed seed must not mark the directory seeded"
    );
    assert!(
        tiered.cold_change_directory().is_degraded(),
        "a failed seed latches the permanent Degraded state"
    );

    // (a) No cold rows dropped: the full correct set is served via the degrade (full-scan) path,
    // byte-identical to the independent reference oracle.
    assert_eq!(
        page.changes.len(),
        nodes.len() + edges.len(),
        "all {} cold rows served despite the failed seed (none dropped)",
        nodes.len() + edges.len()
    );
    assert_parity(&db, &q);
    // A narrow recent window that *would* be directory-eligible if seeded still degrades cleanly.
    assert_parity(&db, &query(ts(48_500), ts(51_000), 10));
}

// D11 -------------------------------------------------------------------------------------
/// FIX 2 (Issue #3677): the directory is seeded **lazily** — not at `TieredStorage::new`, but on
/// the first changefeed use — then serves the fast path (small decode count) with parity on
/// subsequent queries.
#[test]
fn cold_directory_lazy_seed_builds_once() {
    let db = AletheiaDB::new().unwrap();
    let nodes: Vec<_> = (1..=30u64)
        .map(|i| cold_node(i, i, ts((i as i64) * 1_000), "Person"))
        .collect();
    let (_dir, tiered) = attach_cold_with_max(&db, &nodes, &[], 1_000_000);

    // Not seeded until the first changefeed use — a pure key-value cold user pays no seed cost.
    assert!(
        !tiered.cold_change_directory().is_seeded(),
        "directory must be unseeded before the first list_changes"
    );
    assert_eq!(
        tiered.cold_change_directory().len(),
        0,
        "no directory entries exist before the lazy seed"
    );

    // First list_changes triggers the one-time streaming seed.
    let q = query(ts(25_500), ts(31_000), 5); // recent window matching i in {26..=30}
    let page1 = db.list_changes(&q).unwrap();
    assert!(
        tiered.cold_change_directory().is_seeded(),
        "directory is seeded after the first list_changes"
    );
    assert_eq!(
        tiered.cold_change_directory().len(),
        30,
        "seeded from every cold version"
    );
    assert_eq!(page1.changes.len(), 5);

    // Subsequent query serves the fast path: only the window candidates are point-read.
    crate::storage::redb_cold_storage::reset_cold_decode_counter();
    let page2 = db.list_changes(&q).unwrap();
    let decoded = crate::storage::redb_cold_storage::cold_decode_count();
    assert_eq!(page2.changes.len(), 5);
    assert!(
        decoded <= 20,
        "seeded fast path decodes only window candidates, decoded {decoded} of 30"
    );
    assert_parity(&db, &q);
}

/// Bench-adjacent (honest): print the candidate working-set size and wall time of the
/// optimized path vs the unbounded reference oracle for a bounded/limited query over a large
/// hot history. Ignored by default; run with `--ignored --nocapture` to capture PR numbers.
#[test]
#[ignore = "bench-adjacent; run explicitly to capture numbers"]
fn bench_list_changes_pushdown() {
    use std::time::Instant;
    let db = AletheiaDB::new().unwrap();
    let n = 20_000;
    for i in 0..n {
        db.write(|tx| {
            tx.create_node("Person", props(&format!("n{i}")))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    }
    let (from, to) = all();
    let q = query(from, to, 10);

    // Warm both paths once.
    let _ = db.list_changes(&q).unwrap();
    let _ = list_changes_reference(&db, &q).unwrap();

    let iters = 50;
    let t0 = Instant::now();
    for _ in 0..iters {
        let _ = list_changes_reference(&db, &q).unwrap();
    }
    let ref_elapsed = t0.elapsed() / iters;

    let t1 = Instant::now();
    for _ in 0..iters {
        let _ = db.list_changes(&q).unwrap();
    }
    let new_elapsed = t1.elapsed() / iters;
    let candidates = LAST_LIST_CHANGES_CANDIDATES.with(|c| c.get());

    println!("=== list_changes pushdown bench ({n} hot versions, limit 10) ===");
    println!("reference (unbounded) : {ref_elapsed:?}/call");
    println!("pushed-down (new)     : {new_elapsed:?}/call");
    println!("new-path candidate working set: {candidates} rows (was {n})");
}
