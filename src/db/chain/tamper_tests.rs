//! Real historical-version tamper tests (Issue #3351 finding 6, exercising
//! findings 1 & 2). Unlike the AC3 integration test (which tampers the sealed
//! `chain.log`), these mutate a **stored data version**'s content in place via
//! the test-only `tamper_*_version` storage API, then assert `verify_chain` recomputes the
//! leaf from the tampered version, finds it disagrees with the sealed leaf,
//! and localizes the break. This is the dual of AC3 and the only in-crate way
//! to reach the stored version without touching off-limits storage internals.

use std::time::Duration;

use crate::PropertyMapBuilder;
use crate::config::{AletheiaDBConfig, WalConfigBuilder};
use crate::core::interning::GLOBAL_INTERNER;
use crate::core::temporal::{BiTemporalInterval, time};
use crate::db::AletheiaDB;
use crate::provenance_chain::{ChainConfig, ChainFsyncMode};
use crate::storage::index_persistence::PersistenceConfig;
use crate::storage::wal::DurabilityMode;

fn enabled_db(dir: &std::path::Path) -> AletheiaDB {
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.join("wal"))
                .durability_mode(DurabilityMode::Synchronous)
                .build(),
        )
        .persistence(PersistenceConfig {
            enabled: true,
            data_dir: dir.join("indexes"),
            load_on_startup: true,
            ..Default::default()
        })
        .chain(ChainConfig {
            enabled: true,
            fsync: ChainFsyncMode::PerTransaction,
            dir: None,
        })
        .build();
    AletheiaDB::with_unified_config(config).unwrap()
}

fn props(name: &str) -> crate::PropertyMap {
    PropertyMapBuilder::new().insert("name", name).build()
}

fn wait_seq(db: &AletheiaDB, expected: u64) {
    for _ in 0..300 {
        if db.export_chain_head().unwrap().seq >= expected {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "chain head stuck at {}",
        db.export_chain_head().unwrap().seq
    );
}

/// Finding 1: relabeling a stored node version is caught (label is now bound
/// into the leaf).
#[test]
fn tampering_stored_node_label_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let db = enabled_db(dir.path());
    let alice = db.create_node("Person", props("Alice")).unwrap();
    wait_seq(&db, 1);
    assert!(db.verify_chain().unwrap().passed);

    // Relabel the stored version in place.
    {
        let mut hist = db.historical.write();
        let vid = hist.get_current_node_version(alice).unwrap();
        let mut v = hist.get_node_version(vid).unwrap().clone();
        v.label = GLOBAL_INTERNER.intern("Robot").unwrap();
        hist.tamper_node_version(v);
    }

    let v = db.verify_chain().unwrap();
    assert!(!v.passed, "a relabel must be detected");
    assert!(v.earliest_broken_seq.is_some(), "tamper is localized");
}

/// Finding 1: rewiring a stored edge version's target is caught (endpoints are
/// now bound into the leaf).
#[test]
fn tampering_stored_edge_endpoint_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let db = enabled_db(dir.path());
    let a = db.create_node("Person", props("Alice")).unwrap();
    let b = db.create_node("Person", props("Bob")).unwrap();
    let c = db.create_node("Person", props("Carol")).unwrap();
    let edge = db.create_edge(a, b, "KNOWS", props("")).unwrap();
    wait_seq(&db, 4);
    assert!(db.verify_chain().unwrap().passed);

    // Rewire the stored edge's target from b to c.
    {
        let mut hist = db.historical.write();
        let vid = hist.get_current_edge_version(edge).unwrap();
        let mut v = hist.get_edge_version(vid).unwrap().clone();
        v.target = c;
        hist.tamper_edge_version(v);
    }

    let v = db.verify_chain().unwrap();
    assert!(!v.passed, "an edge endpoint rewire must be detected");
    assert!(v.earliest_broken_seq.is_some());
}

/// Finding 2: extending a retraction version's `valid_to` (re-validating an
/// ended fact) is caught — the born-closed terminal `valid_to` is bound.
#[test]
fn tampering_retraction_valid_to_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let db = enabled_db(dir.path());
    let alice = db.create_node("Person", props("Alice")).unwrap();
    // Retract at "now": closes valid time. Seals as a second transaction.
    db.retract_node(alice, time::now()).unwrap();
    wait_seq(&db, 2);
    assert!(db.verify_chain().unwrap().passed);

    // Extend the stored retraction's valid_to far into the future.
    {
        let mut hist = db.historical.write();
        let vid = hist.get_current_node_version(alice).unwrap();
        let mut v = hist.get_node_version(vid).unwrap().clone();
        let vf = v.temporal.valid_time().start();
        let extended =
            crate::core::hlc::HybridTimestamp::new_unchecked(vf.wallclock() + 10_000_000_000, 0);
        v.temporal = v.temporal.close_valid_time(extended).unwrap();
        hist.tamper_node_version(v);
    }

    let v = db.verify_chain().unwrap();
    assert!(
        !v.passed,
        "extending a retraction valid_to must be detected"
    );
    assert!(v.earliest_broken_seq.is_some());
}

/// Finding 2: re-opening a delete tombstone's interval (un-deleting) is caught
/// — the tombstone flag is bound into the leaf.
#[test]
fn tampering_tombstone_reopen_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let db = enabled_db(dir.path());
    let alice = db.create_node("Person", props("Alice")).unwrap();
    // Delete (no connected edges): creates a tombstone, sealed as tx 2.
    db.delete_node_with_valid_time(alice, None).unwrap();
    wait_seq(&db, 2);
    assert!(db.verify_chain().unwrap().passed);

    // Re-open the tombstone's empty valid interval into an open one.
    {
        let mut hist = db.historical.write();
        let vid = hist.get_current_node_version(alice).unwrap();
        let mut v = hist.get_node_version(vid).unwrap().clone();
        let vf = v.temporal.valid_time().start();
        let tx_from = v.temporal.transaction_time().start();
        v.temporal = BiTemporalInterval::with_valid_time(vf, tx_from); // open valid
        hist.tamper_node_version(v);
    }

    let v = db.verify_chain().unwrap();
    assert!(!v.passed, "re-opening a tombstone must be detected");
    assert!(v.earliest_broken_seq.is_some());
}

/// The database version source reports a version's stored interval ends (the
/// values the leaf normalization drops) for the timeline-consistency check,
/// through both the per-call and the single-lock (`scoped`) paths.
#[test]
fn version_source_reports_stored_interval_ends() {
    use crate::db::chain_source::DbVersionSource;
    use crate::provenance_chain::{EntityKind, StoredIntervalEnds, VersionSource};

    let dir = tempfile::tempdir().unwrap();
    let db = enabled_db(dir.path());
    let a = db.create_node("Person", props("Alice")).unwrap();
    let b = db.create_node("Person", props("Bob")).unwrap();
    let edge = db.create_edge(a, b, "KNOWS", props("")).unwrap();
    let first = db.historical.read().get_current_node_version(a).unwrap();
    db.update_node_with_valid_time(a, props("Alicia"), None)
        .unwrap();
    let second = db.historical.read().get_current_node_version(a).unwrap();
    let edge_vid = db.historical.read().get_current_edge_version(edge).unwrap();

    let src = DbVersionSource::new(
        std::sync::Arc::clone(&db.historical),
        std::sync::Arc::clone(&db.current),
    );
    let first_ends = src
        .fetch_stored_ends(EntityKind::Node, a.as_u64(), first.as_u64())
        .expect("superseded node version");
    let second_from = src
        .fetch(EntityKind::Node, a.as_u64(), second.as_u64())
        .expect("current node version")
        .transaction_from;
    assert_eq!(
        first_ends.valid_to, None,
        "#3504: valid interval stays open"
    );
    assert_eq!(
        first_ends.transaction_to, second_from,
        "a superseded version's transaction end is its successor's start"
    );
    assert_eq!(
        src.fetch_stored_ends(EntityKind::Edge, edge.as_u64(), edge_vid.as_u64()),
        Some(StoredIntervalEnds::default()),
        "a live edge version has open ends"
    );
    assert_eq!(
        src.fetch_stored_ends(EntityKind::Node, a.as_u64(), u64::MAX),
        None,
        "an invalid version id has no stored ends"
    );

    // The single-lock view answers the same.
    let mut seen = None;
    src.scoped(&mut |view| {
        seen = view.fetch_stored_ends(EntityKind::Edge, edge.as_u64(), edge_vid.as_u64());
    });
    assert_eq!(seen, Some(StoredIntervalEnds::default()));
}

/// Store a copy of `like` as a new node that history dates to `commit`, in
/// history and in current state, so that only the chain can miss it.
fn forge_node(
    db: &AletheiaDB,
    like: crate::core::id::NodeId,
    commit: crate::core::temporal::Timestamp,
    id: u64,
) -> crate::core::id::NodeId {
    use crate::core::id::{NodeId, VersionId};

    let node_id = NodeId::new(id).unwrap();
    let version_id = VersionId::new(id).unwrap();
    let mut hist = db.historical.write();
    let vid = hist.get_current_node_version(like).unwrap();
    let mut version = hist.get_node_version(vid).unwrap().clone();
    version.id = version_id;
    version.node_id = node_id;
    version.temporal = BiTemporalInterval::with_valid_time(commit, commit);
    version.commit_timestamp = commit;
    hist.insert_restored_node_version(version).unwrap();
    hist.rebuild_version_chains();
    let mut node = db.current.get_node(like).unwrap();
    node.id = node_id;
    node.current_version = version_id;
    db.current.insert_node_direct(node, commit).unwrap();
    node_id
}

/// The startup scan seals a version up to one second older than the head, and
/// reports an older one.
#[test]
fn a_version_forged_behind_the_head_is_reported() {
    use crate::core::hlc::HybridTimestamp;
    use crate::provenance_chain::EntityKind;

    let dir = tempfile::tempdir().unwrap();
    let db = enabled_db(dir.path());
    let alice = db.create_node("Person", props("Alice")).unwrap();
    wait_seq(&db, 1);
    let chain = db.chain.as_ref().unwrap();
    let (head, _) = chain.last_sealed_commit().unwrap();
    let before = |micros: i64| HybridTimestamp::new_unchecked(head - micros, 0);

    let late = forge_node(&db, alice, before(1_000_000), 500);
    db.rebuild_chain_tail(chain);
    assert_eq!(chain.head().seq, 2, "inside the window: sealed late");
    let verdict = db.verify_chain().unwrap();
    assert!(verdict.passed, "{verdict:?}");

    let old = forge_node(&db, alice, before(1_000_001), 501);
    db.rebuild_chain_tail(chain);
    assert_eq!(chain.head().seq, 2, "outside the window: not sealed");
    let verdict = db.verify_chain().unwrap();
    assert!(!verdict.passed);
    assert!(
        verdict.reason.as_deref().unwrap().contains("never sealed"),
        "{verdict:?}"
    );
    let entity = |id: crate::core::id::NodeId| {
        db.verify_entity_chain(EntityKind::Node, id.as_u64())
            .unwrap()
            .passed
    };
    assert!(!entity(old));
    assert!(entity(late) && entity(alice), "other entities still verify");
}

/// A write that links past its carry-forward version looks like an update from
/// before ADR-0061, so only the leaf can tell that the version is gone.
#[test]
fn skipping_a_carry_forward_version_is_detected() {
    use crate::db::chain::coverage;
    use crate::provenance_chain::EntityKind;

    let dir = tempfile::tempdir().unwrap();
    let db = enabled_db(dir.path());
    let alice = db.create_node("Person", props("Alice")).unwrap();
    std::thread::sleep(Duration::from_millis(2));
    db.update_node_with_valid_time(alice, props("Alicia"), None)
        .unwrap();
    wait_seq(&db, 2);
    let verify = || {
        db.verify_entity_chain(EntityKind::Node, alice.as_u64())
            .unwrap()
    };
    assert!(verify().passed);

    {
        let mut hist = db.historical.write();
        let head = hist.get_current_node_version(alice).unwrap();
        let mut version = hist.get_node_version(head).unwrap().clone();
        let carry = version.prev_version.unwrap();
        assert!(carry.is_structural());
        version.prev_version = hist.get_node_version(carry).unwrap().prev_version;
        hist.tamper_node_version(version);
    }

    let scope = Some((EntityKind::Node, alice.as_u64()));
    assert!(
        coverage::check(&db.historical.read(), &db.current, scope).is_none(),
        "control: nothing but the leaf finds it"
    );
    let verdict = verify();
    assert!(!verdict.passed);
    assert_eq!(verdict.earliest_broken_seq, Some(2));
    assert!(!db.verify_chain().unwrap().passed);
}
