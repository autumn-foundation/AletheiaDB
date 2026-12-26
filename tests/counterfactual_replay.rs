#![cfg(feature = "semantic-temporal")]
//! Behavioral test suite for counterfactual exclusion replay
//! (Issue #3357) — *"the world without source X"*.
//!
//! These tests drive the real DB write path (with genuine `#3224` write-time
//! provenance and real bi-temporal coordinates) to seed histories, then exercise
//! [`AletheiaDB::counterfactual_replay`] and the resulting [`CounterfactualView`].
//!
//! The materialization is implemented, so every test here asserts a real
//! behavioral contract (the suite is green). Each test encodes an
//! acceptance-criterion contract from
//! `docs/plans/2026-07-19-counterfactual-replay.md`.

use aletheiadb::AletheiaDB;
use aletheiadb::PropertyMapBuilder;
use aletheiadb::WriteOps;
use aletheiadb::api::transaction::WriteRequestOptions;
use aletheiadb::core::id::{EdgeId, EntityId, NodeId};
use aletheiadb::core::property::PropertyMap;
use aletheiadb::core::provenance::Provenance;
use aletheiadb::core::temporal::{Timestamp, time};
use aletheiadb::experimental::temporal::counterfactual::{
    CounterfactualConfig, CounterfactualError, CounterfactualView, ExclusionPredicate,
};
use proptest::prelude::*;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A minimal source-only provenance bundle (the exclusion-predicate target).
fn prov(source: &str) -> Provenance {
    Provenance::builder()
        .source(source)
        .build()
        .expect("valid provenance")
}

/// A single-string-property map.
fn props(key: &str, value: &str) -> PropertyMap {
    PropertyMapBuilder::new().insert(key, value).build()
}

/// Create an attributed node via the genuine write path, returning its id.
fn create_node_by(db: &AletheiaDB, label: &str, properties: PropertyMap, source: &str) -> NodeId {
    db.create_node_with_options(
        label,
        properties,
        WriteRequestOptions::new().with_provenance(prov(source)),
    )
    .expect("create node")
}

/// Update an attributed node (PATCH) via the genuine write path.
fn update_node_by(db: &AletheiaDB, id: NodeId, properties: PropertyMap, source: &str) {
    db.update_node_with_options(
        id,
        properties,
        WriteRequestOptions::new().with_provenance(prov(source)),
    )
    .expect("update node");
}

/// A canonical, order-stable digest of the *entire* observable real-DB state:
/// every node's and edge's full version history (bi-temporal coordinates,
/// properties, labels, provenance). Compared before/after a view lifecycle for
/// AC4 — in an in-memory engine, byte-identity of the (private) WAL is
/// approximated by identity of all observable state + full histories, which is
/// what every read surface can actually witness.
fn structural_digest(db: &AletheiaDB, node_ids: &[NodeId], edge_ids: &[EdgeId]) -> String {
    let mut out = String::new();
    for &id in node_ids {
        out.push_str(&format!("NODE {id}\n"));
        match db.get_node_history(id) {
            Ok(h) => out.push_str(&format!("{h:#?}\n")),
            Err(e) => out.push_str(&format!("ERR {e}\n")),
        }
    }
    for &id in edge_ids {
        out.push_str(&format!("EDGE {id}\n"));
        match db.get_edge_history(id) {
            Ok(h) => out.push_str(&format!("{h:#?}\n")),
            Err(e) => out.push_str(&format!("ERR {e}\n")),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Reusable fixture
// ---------------------------------------------------------------------------

/// Named handles into the general-purpose seeded history.
struct Fixture {
    db: AletheiaDB,
    /// Node created by "X" then updated by "Y" — the orphaned-update case.
    orphan_node: NodeId,
    /// Node created by "Y", updated by "X", updated by "Y" — the subtle
    /// re-introduction (no-leak) case.
    chain_node: NodeId,
    /// Node whose whole chain is attributed to "X" (removed entirely when X is
    /// excluded).
    all_x_node: NodeId,
    /// Node written with NO provenance (unattributed — never excluded, AC7).
    unattributed_node: NodeId,
    /// Independent node from a clean source, unaffected by excluding "X".
    clean_node: NodeId,
    /// Edge created by "X" (excluded).
    x_edge: EdgeId,
    /// Edge created by a clean source (unaffected).
    clean_edge: EdgeId,
    /// All node ids created, for the structural digest.
    all_nodes: Vec<NodeId>,
    /// All edge ids created, for the structural digest.
    all_edges: Vec<EdgeId>,
}

/// Seed a small in-memory bi-temporal history containing attributed writes from
/// several sources plus one unattributed write, covering every orphan / chain /
/// removal / edge case the AC contracts touch.
fn seed_fixture() -> Fixture {
    let db = AletheiaDB::new().expect("db");

    // Orphaned-update case: X creates, Y later updates. Excluding X removes the
    // create; Y's update then targets an entity with no surviving prior version.
    let orphan_node = create_node_by(&db, "Doc", props("title", "x-created"), "X");
    update_node_by(&db, orphan_node, props("title", "y-updated"), "Y");

    // Re-introduction case: Y creates {a}, X adds {secret}, Y patches {a}.
    // Excluding X must leave a surviving Y-chain whose current state does NOT
    // contain X's `secret` property (no leak-back).
    let chain_node = create_node_by(&db, "Doc", props("a", "y1"), "Y");
    update_node_by(&db, chain_node, props("secret", "x-only"), "X");
    update_node_by(&db, chain_node, props("a", "y2"), "Y");

    // Whole chain attributed to X: removed entirely when X excluded.
    let all_x_node = create_node_by(&db, "Doc", props("title", "pure-x"), "X");
    update_node_by(&db, all_x_node, props("title", "pure-x-v2"), "X");

    // Unattributed: never excluded, but counted as encountered (AC7).
    let unattributed_node = db
        .create_node_with_options("Doc", props("title", "anon"), WriteRequestOptions::new())
        .expect("create unattributed node");

    // Clean, independent node — untouched by excluding X.
    let clean_node = create_node_by(&db, "Doc", props("title", "clean"), "clean-1");

    // Edges with provenance (edge exclusion coverage).
    let x_edge = db
        .create_edge_with_options(
            clean_node,
            orphan_node,
            "LINKS",
            props("via", "x"),
            WriteRequestOptions::new().with_provenance(prov("X")),
        )
        .expect("create x edge");
    let clean_edge = db
        .create_edge_with_options(
            clean_node,
            chain_node,
            "LINKS",
            props("via", "clean"),
            WriteRequestOptions::new().with_provenance(prov("clean-2")),
        )
        .expect("create clean edge");

    let all_nodes = vec![
        orphan_node,
        chain_node,
        all_x_node,
        unattributed_node,
        clean_node,
    ];
    let all_edges = vec![x_edge, clean_edge];

    Fixture {
        db,
        orphan_node,
        chain_node,
        all_x_node,
        unattributed_node,
        clean_node,
        x_edge,
        clean_edge,
        all_nodes,
        all_edges,
    }
}

/// Result of seeding the "1-of-5 poisoned feed" success-metric fixture.
struct PoisonedFeed {
    db: AletheiaDB,
    /// Nodes whose current state is derived from the poisoned source and must be
    /// recovered (changed or removed) by exclusion. This is the exact
    /// blast-radius the divergence report must identify with zero false
    /// negatives.
    contaminated: Vec<NodeId>,
    /// Nodes from clean sources that must be untouched by the exclusion.
    clean: Vec<NodeId>,
}

/// Seed the AC-success-metric scenario: five sources, one poisoned, several
/// current-state facts contaminated by it (either created outright by the poison
/// feed, or clean facts later overwritten by it).
fn seed_poisoned_feed() -> PoisonedFeed {
    let db = AletheiaDB::new().expect("db");
    let clean_sources = ["feed-1", "feed-2", "feed-3", "feed-4"];
    let poison = "poison";

    let mut contaminated = Vec::new();
    let mut clean = Vec::new();

    // Three facts created outright by the poisoned feed -> removed entirely.
    for i in 0..3 {
        let id = create_node_by(
            &db,
            "Fact",
            props("v", &format!("poison-created-{i}")),
            poison,
        );
        contaminated.push(id);
    }

    // Two clean facts later overwritten by the poison feed -> current state
    // changes back to the clean value when the poison write is excluded.
    for i in 0..2 {
        let src = clean_sources[i % clean_sources.len()];
        let id = create_node_by(&db, "Fact", props("v", &format!("clean-{i}")), src);
        update_node_by(
            &db,
            id,
            props("v", &format!("poison-overwrote-{i}")),
            poison,
        );
        contaminated.push(id);
    }

    // Five untouched clean facts.
    for i in 0..5 {
        let src = clean_sources[i % clean_sources.len()];
        let id = create_node_by(&db, "Fact", props("v", &format!("pristine-{i}")), src);
        clean.push(id);
    }

    PoisonedFeed {
        db,
        contaminated,
        clean,
    }
}

// ---------------------------------------------------------------------------
// AC1 — create a view by predicate; handle names the view
// ---------------------------------------------------------------------------

#[test]
fn ac1_exclude_single_source_returns_named_handle() {
    let fx = seed_fixture();
    let view = fx
        .db
        .counterfactual_replay(
            "no-x",
            ExclusionPredicate::source("X"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");
    assert_eq!(view.handle().name(), "no-x");
}

#[test]
fn ac1_exclude_source_set_any_of() {
    let fx = seed_fixture();
    let view = fx
        .db
        .counterfactual_replay(
            "no-scrapers",
            ExclusionPredicate::sources(["X".into(), "clean-2".into()]),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");
    // Both the X-edge and the clean-2 edge should be excluded -> the edge is gone.
    assert!(view.get_edge(fx.x_edge).is_err());
    assert!(view.get_edge(fx.clean_edge).is_err());
}

#[test]
fn ac1_exclude_bounded_by_transaction_time_range() {
    // Bounding the predicate to a tx-time window before any write means the
    // source matches but the tx-time gate rejects it -> nothing is excluded, so
    // the view equals the real DB.
    let fx = seed_fixture();
    let long_ago = Timestamp::new(1, 0).expect("ts");
    let also_ago = Timestamp::new(2, 0).expect("ts");
    let predicate =
        ExclusionPredicate::source("X").within_transaction_time(Some(long_ago), Some(also_ago));
    let view = fx
        .db
        .counterfactual_replay("bounded-noop", predicate, CounterfactualConfig::default())
        .expect("view materializes");
    // X's writes fall outside the [1,2) window, so they are kept: the orphan
    // node still shows X's create lineage / Y's update as in the real DB.
    assert_eq!(view.report().excluded_writes(), 0);
    assert!(view.get_node(fx.orphan_node).is_ok());
}

// ---------------------------------------------------------------------------
// AC2 — exclusion-replay semantics (orphaned update, removal, no-leak)
// ---------------------------------------------------------------------------

#[test]
fn ac2_orphaned_update_dropped_and_counted() {
    // X created the node, Y updated it. Excluding X removes the create; Y's
    // update targets an entity with no surviving prior version -> dropped and
    // counted as an orphaned update, and the node is absent from the view.
    let fx = seed_fixture();
    let view = fx
        .db
        .counterfactual_replay(
            "no-x",
            ExclusionPredicate::source("X"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");
    assert!(
        view.get_node(fx.orphan_node).is_err(),
        "orphaned node must be absent from the view"
    );
    // Exact count: only orphan_node's Y-update is orphaned (chain_node's Y-update
    // has a surviving prior, all_x's writes are all excluded not orphaned).
    assert_eq!(
        view.report().orphaned_updates(),
        1,
        "exactly one orphaned update (orphan_node's Y-update)"
    );
    assert!(
        view.report()
            .removed_entities()
            .contains(&EntityId::Node(fx.orphan_node)),
        "the orphaned node must appear in removed_entities"
    );
}

#[test]
fn ac2_entity_removed_entirely_when_all_versions_excluded() {
    let fx = seed_fixture();
    let view = fx
        .db
        .counterfactual_replay(
            "no-x",
            ExclusionPredicate::source("X"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");
    assert!(
        view.get_node(fx.all_x_node).is_err(),
        "a node whose whole chain is excluded must be removed entirely"
    );
    assert!(
        view.report()
            .removed_entities()
            .contains(&EntityId::Node(fx.all_x_node)),
        "the removed node must appear in removed_entities"
    );
}

#[test]
fn ac2_surviving_update_applies_without_leaking_excluded_properties() {
    // chain_node: Y creates {a:y1}, X adds {secret:x-only}, Y patches {a:y2}.
    // Excluding X leaves a surviving Y chain. The node must still exist with
    // a == "y2", and must NOT carry X's `secret` property — a surviving update's
    // full-state snapshot would otherwise re-introduce the excluded source's
    // untouched fields (design doc §6, R8: the no-leak-back contract).
    let fx = seed_fixture();
    let view = fx
        .db
        .counterfactual_replay(
            "no-x",
            ExclusionPredicate::source("X"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");
    let node = view
        .get_node(fx.chain_node)
        .expect("chain node survives (it has surviving Y versions)");
    assert_eq!(
        node.get_property("a").and_then(|v| v.as_str()),
        Some("y2"),
        "Y's latest value must be present"
    );
    assert!(
        node.get_property("secret").is_none(),
        "excluded source X's property must not leak back into the view"
    );
}

// ---------------------------------------------------------------------------
// AC3 — fully queryable read-only: current-state, AS OF, history
// ---------------------------------------------------------------------------

#[test]
fn ac3_current_state_reads_reflect_exclusion() {
    let fx = seed_fixture();
    let view = fx
        .db
        .counterfactual_replay(
            "no-x",
            ExclusionPredicate::source("X"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");
    // Clean node is untouched; excluded nodes are gone.
    assert!(view.get_node(fx.clean_node).is_ok());
    assert!(view.get_node(fx.all_x_node).is_err());
}

#[test]
fn ac3_as_of_and_history_reads_reflect_exclusion() {
    let fx = seed_fixture();
    let now = time::now();
    let view = fx
        .db
        .counterfactual_replay(
            "no-x",
            ExclusionPredicate::source("X"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");

    // AS OF (bi-temporal) read against the view must behave as if X never wrote:
    // the all-X node never existed at any coordinate.
    assert!(
        view.get_node_at_time(fx.all_x_node, now, now).is_err(),
        "AS OF read must not resurrect an entirely-excluded node"
    );

    // History read: the surviving chain node's view history must contain no
    // version attributed to the excluded source X.
    let history = view
        .get_node_history(fx.chain_node)
        .expect("chain node has a view history");
    assert!(
        history
            .versions
            .iter()
            .all(|v| v.provenance.as_ref().and_then(|p| p.source()) != Some("X")),
        "no surviving version may be attributed to the excluded source"
    );
    // The clean node's history is preserved verbatim (same version count as real).
    let real_clean = fx.db.get_node_history(fx.clean_node).expect("real history");
    let view_clean = view.get_node_history(fx.clean_node).expect("view history");
    assert_eq!(view_clean.version_count(), real_clean.version_count());
}

// ---------------------------------------------------------------------------
// AC4 — real DB never mutated across view lifecycle
// ---------------------------------------------------------------------------

#[test]
fn ac4_real_db_structural_digest_unchanged_across_view_lifecycle() {
    let fx = seed_fixture();
    let before = structural_digest(&fx.db, &fx.all_nodes, &fx.all_edges);

    {
        // Create + query + drop a view. In an in-memory engine, WAL byte-identity
        // is approximated by identity of all observable state + full histories.
        let view = fx
            .db
            .counterfactual_replay(
                "lifecycle",
                ExclusionPredicate::source("X"),
                CounterfactualConfig::default(),
            )
            .expect("view materializes");
        let _ = view.get_node(fx.clean_node);
        let _ = view.get_node(fx.orphan_node);
        // `view` dropped here — its shadow storage must be reclaimed and the real
        // DB must be untouched.
    }

    let after = structural_digest(&fx.db, &fx.all_nodes, &fx.all_edges);
    assert_eq!(
        before, after,
        "creating, querying, and dropping a counterfactual view must not mutate the real DB"
    );
}

// ---------------------------------------------------------------------------
// AC5 — divergence report / blast radius
// ---------------------------------------------------------------------------

#[test]
fn ac5_divergence_report_counts_changed_and_removed() {
    let fx = seed_fixture();
    let view = fx
        .db
        .counterfactual_replay(
            "no-x",
            ExclusionPredicate::source("X"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");
    let report = view.report();

    // X wrote: orphan create, chain middle-update, all_x create + update, x_edge
    // create = 5 excluded writes.
    assert_eq!(report.excluded_writes(), 5, "all X writes excluded");
    // Entities removed entirely: orphan_node (orphaned Y-update), all_x_node
    // (whole chain excluded), and x_edge (create excluded) = exactly 3.
    assert_eq!(
        report.entities_removed(),
        3,
        "orphan_node + all_x_node + x_edge removed"
    );
    for removed in [
        EntityId::Node(fx.orphan_node),
        EntityId::Node(fx.all_x_node),
        EntityId::Edge(fx.x_edge),
    ] {
        assert!(
            report.removed_entities().contains(&removed),
            "{removed:?} must be in removed_entities"
        );
    }
    // Only the chain node's current state changes (secret dropped) but it still
    // exists — exactly one changed entity.
    assert_eq!(report.entities_changed(), 1, "only chain_node changed");
    assert!(
        report
            .changed_entities()
            .contains(&EntityId::Node(fx.chain_node)),
        "the chain node's current state differs and must be reported as changed"
    );
    // Untouched clean node/edge are neither changed nor removed.
    for clean in [EntityId::Node(fx.clean_node), EntityId::Edge(fx.clean_edge)] {
        assert!(!report.changed_entities().contains(&clean));
        assert!(!report.removed_entities().contains(&clean));
    }
}

#[test]
fn ac5_poisoned_feed_blast_radius_is_exactly_contaminated_set() {
    // Success metric: on the 1-of-5 poisoned-feed fixture the divergence report
    // identifies 100% of contaminated current-state facts with zero false
    // negatives, and flags no clean fact.
    let pf = seed_poisoned_feed();
    let view = pf
        .db
        .counterfactual_replay(
            "no-poison",
            ExclusionPredicate::source("poison"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");
    let report = view.report();

    let affected: std::collections::BTreeSet<EntityId> = report
        .changed_entities()
        .iter()
        .chain(report.removed_entities().iter())
        .copied()
        .collect();

    // Every contaminated fact is recovered (zero false negatives).
    for id in &pf.contaminated {
        assert!(
            affected.contains(&EntityId::Node(*id)),
            "contaminated fact {id} must be in the blast radius"
        );
    }
    // No clean fact is falsely implicated.
    for id in &pf.clean {
        assert!(
            !affected.contains(&EntityId::Node(*id)),
            "clean fact {id} must not appear in the blast radius"
        );
    }
    // The blast radius is exactly the contaminated set.
    assert_eq!(affected.len(), pf.contaminated.len());
}

// ---------------------------------------------------------------------------
// AC6 — determinism (randomized property test)
// ---------------------------------------------------------------------------

/// A canonical, order-stable digest of everything observable through a view: for
/// each known node, its current-state property map plus its full reconstructed
/// history (bi-temporal coordinates, properties, provenance). Two replays that
/// agree on this digest are indistinguishable through every read surface.
fn view_digest(view: &CounterfactualView, nodes: &[NodeId]) -> String {
    let mut out = String::new();
    for &id in nodes {
        out.push_str(&format!(
            "N{id} cur={:?}\n",
            view.get_node(id).ok().map(|n| n.properties)
        ));
        match view.get_node_history(id) {
            Ok(h) => out.push_str(&format!("{h:#?}\n")),
            Err(e) => out.push_str(&format!("ABSENT {e}\n")),
        }
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Property: replaying the *same* database with the *same* predicate twice
    /// yields byte-identical reports AND byte-identical query answers over a
    /// randomized attributed history and a randomly chosen excluded source. Both
    /// replays run against the SAME db instance, so any HashMap-iteration-order
    /// nondeterminism in the fold or chain rebuild would surface here.
    #[test]
    fn ac6_replay_is_deterministic(
        // Each op: (is_create, selector, value, source) — u8s mapped into range.
        ops in prop::collection::vec((any::<bool>(), 0u8..8, 0u8..6, 0u8..4), 1..40),
        excl in 0u8..5,
    ) {
        let sources = ["s0", "s1", "s2", "s3"];
        let db = AletheiaDB::new().expect("db");
        let mut nodes: Vec<NodeId> = Vec::new();
        for (is_create, selector, value, source_idx) in &ops {
            let src = sources[*source_idx as usize % sources.len()];
            let val = format!("v{value}");
            if *is_create || nodes.is_empty() {
                nodes.push(create_node_by(&db, "N", props("v", &val), src));
            } else {
                let idx = *selector as usize % nodes.len();
                update_node_by(&db, nodes[idx], props("v", &val), src);
            }
        }
        // excl == 4 selects a source that wrote nothing (a no-op predicate).
        let excl_src = if excl as usize >= sources.len() {
            "s-none"
        } else {
            sources[excl as usize]
        };

        let make = || {
            db.counterfactual_replay(
                "det",
                ExclusionPredicate::source(excl_src),
                CounterfactualConfig::default(),
            )
            .expect("view materializes")
        };
        let v1 = make();
        let v2 = make();

        // Reports are byte-identical (same db => same ids, deterministic order).
        prop_assert_eq!(format!("{:?}", v1.report()), format!("{:?}", v2.report()));
        // Every read surface answer is byte-identical.
        prop_assert_eq!(view_digest(&v1, &nodes), view_digest(&v2, &nodes));
    }
}

// ---------------------------------------------------------------------------
// AC7 — unattributed writes never excluded, counted as encountered
// ---------------------------------------------------------------------------

#[test]
fn ac7_unattributed_writes_never_excluded_and_counted() {
    let fx = seed_fixture();
    let view = fx
        .db
        .counterfactual_replay(
            "no-x",
            ExclusionPredicate::source("X"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");
    // The unattributed node must survive verbatim — a source predicate never
    // matches a write with no provenance.
    assert_eq!(
        view.get_node(fx.unattributed_node).ok().and_then(|n| n
            .get_property("title")
            .and_then(|v| v.as_str())
            .map(String::from)),
        Some("anon".to_string()),
        "unattributed writes are never excluded (AC7)"
    );
    assert!(
        view.report().unattributed_writes_encountered() >= 1,
        "the divergence report must count unattributed writes encountered"
    );
    // Sanity: excluding a source that only wrote unattributed data changes nothing.
    let none_view = fx
        .db
        .counterfactual_replay(
            "no-ghost",
            ExclusionPredicate::source("ghost-source-that-never-wrote"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");
    assert_eq!(none_view.report().excluded_writes(), 0);
}

// ---------------------------------------------------------------------------
// AC8 — guardrails: over-cap error + counterfactual labeling
// ---------------------------------------------------------------------------

#[test]
fn ac8_history_too_large_returns_structured_error() {
    let fx = seed_fixture();
    // A cap of zero versions is exceeded by any recorded history.
    let result = fx.db.counterfactual_replay(
        "capped",
        ExclusionPredicate::source("X"),
        CounterfactualConfig {
            max_replay_versions: 0,
        },
    );
    match result {
        Err(CounterfactualError::HistoryTooLarge { versions, cap }) => {
            assert_eq!(cap, 0, "the error must echo the configured cap");
            assert!(
                versions > 0,
                "the error must report the offending version count"
            );
        }
        Err(other) => panic!("expected HistoryTooLarge, got error {other:?}"),
        Ok(_) => panic!("expected HistoryTooLarge, got a materialized view"),
    }
}

#[test]
fn ac8_view_is_labeled_counterfactual() {
    let fx = seed_fixture();
    let view = fx
        .db
        .counterfactual_replay(
            "labelled",
            ExclusionPredicate::source("X"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");
    assert!(
        view.is_counterfactual(),
        "every counterfactual view must be labeled counterfactual (AC8)"
    );
    assert_eq!(
        view.handle().name(),
        "labelled",
        "the view name must surface in the handle so callers cannot mistake it for real state"
    );
}

// ---------------------------------------------------------------------------
// No-op — empty / no-match predicate yields a view equal to the real DB
// ---------------------------------------------------------------------------

#[test]
fn noop_no_match_predicate_yields_view_equal_to_real() {
    let fx = seed_fixture();
    let view = fx
        .db
        .counterfactual_replay(
            "noop",
            ExclusionPredicate::source("source-that-matches-nothing"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");
    let report = view.report();
    assert_eq!(report.excluded_writes(), 0, "no writes excluded");
    assert_eq!(report.entities_changed(), 0, "zero blast radius");
    assert_eq!(report.entities_removed(), 0, "zero blast radius");

    // Every node's FULL current-state property map reads identically to the real
    // DB (not just one key — m6).
    for &id in &fx.all_nodes {
        let real = fx.db.get_node(id).ok().map(|n| n.properties);
        let via_view = view.get_node(id).ok().map(|n| n.properties);
        assert_eq!(
            real, via_view,
            "no-op view must equal the real DB for node {id}"
        );
    }
    // Every edge's current state reads identically too.
    for &id in &fx.all_edges {
        let real = fx.db.get_edge(id).ok().map(|e| e.properties);
        let via_view = view.get_edge(id).ok().map(|e| e.properties);
        assert_eq!(
            real, via_view,
            "no-op view must equal the real DB for edge {id}"
        );
    }
}

// ---------------------------------------------------------------------------
// AC3 — traversal over the view honours exclusion
// ---------------------------------------------------------------------------

#[test]
fn ac3_traversal_over_view_excludes_removed_edges() {
    // clean_node --(x_edge:X)--> orphan_node   (both edge and target excluded)
    // clean_node --(clean_edge:clean-2)--> chain_node  (survives)
    let fx = seed_fixture();
    let view = fx
        .db
        .counterfactual_replay(
            "no-x",
            ExclusionPredicate::source("X"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");

    let outgoing: Vec<EdgeId> = view
        .get_outgoing_edges(fx.clean_node)
        .iter()
        .map(|e| e.id)
        .collect();
    assert!(
        outgoing.contains(&fx.clean_edge),
        "surviving clean edge must be traversable"
    );
    assert!(
        !outgoing.contains(&fx.x_edge),
        "excluded X edge must be gone from traversal"
    );

    let incoming_chain: Vec<EdgeId> = view
        .get_incoming_edges(fx.chain_node)
        .iter()
        .map(|e| e.id)
        .collect();
    assert!(incoming_chain.contains(&fx.clean_edge));

    // orphan_node was removed entirely; the only edge into it (x_edge) is excluded.
    assert!(
        view.get_incoming_edges(fx.orphan_node).is_empty(),
        "no edges may point at an entirely-removed node in the view"
    );
}

// ---------------------------------------------------------------------------
// m1 — equal-value re-assertion by a surviving source (documented false-negative)
// ---------------------------------------------------------------------------

#[test]
fn equal_value_reassertion_by_surviving_source_is_dropped() {
    // Y create {a:y1}; X update adds {secret:s}; Y update re-asserts {secret:s}
    // (the SAME value X set). Excluding X, Y's re-assertion diffs EMPTY against its
    // real predecessor (X's version, value equal), so `secret` is dropped from the
    // view. This is the safe *no-leak* direction and a documented known limitation
    // (full-state-diff reconstruction cannot recover PATCH intent). Pinned here so
    // the direction can never silently regress into a *leak*.
    let db = AletheiaDB::new().expect("db");
    let id = create_node_by(&db, "Doc", props("a", "y1"), "Y");
    update_node_by(&db, id, props("secret", "s"), "X");
    update_node_by(&db, id, props("secret", "s"), "Y"); // Y re-asserts the same value

    let view = db
        .counterfactual_replay(
            "no-x",
            ExclusionPredicate::source("X"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");
    let node = view.get_node(id).expect("Y chain survives");
    assert_eq!(node.get_property("a").and_then(|v| v.as_str()), Some("y1"));
    assert!(
        node.get_property("secret").is_none(),
        "shared-value re-assertion is dropped (documented false-negative, never a leak)"
    );
}

// ---------------------------------------------------------------------------
// M1 — current-state reads match the real DB even for future-dated valid times
// ---------------------------------------------------------------------------

#[test]
fn noop_future_valid_time_view_equals_real_current_state() {
    // A no-op (exclude nothing) view must equal the real DB's current state even
    // when #3221 future-dated valid times are in play — the view reads through a
    // shadow CurrentStorage with the same current-state-index semantics, not a
    // bi-temporal AS-OF-now read.
    let db = AletheiaDB::new().expect("db");
    let now = time::now();
    let future = Timestamp::new(now.wallclock() + 5_000_000_000, 0).expect("future ts");

    // (A) Future valid_from create: present in the real current-state index.
    let future_node = db
        .create_node_with_options(
            "Doc",
            props("k", "future"),
            WriteRequestOptions::new()
                .with_provenance(prov("Y"))
                .with_valid_from(future),
        )
        .expect("future create");
    // (B) Future valid_to retraction: absent from the real current-state index.
    let retracted = create_node_by(&db, "Doc", props("k", "present"), "Y");
    db.retract_node(retracted, future).expect("retract");
    // (C) Present-tense control.
    let plain = create_node_by(&db, "Doc", props("k", "plain"), "Y");

    let view = db
        .counterfactual_replay(
            "noop",
            ExclusionPredicate::source("source-that-matches-nothing"),
            CounterfactualConfig::default(),
        )
        .expect("view materializes");

    // A no-op view has zero blast radius even with future-dated facts (report is
    // consistent with the read surface).
    assert_eq!(view.report().excluded_writes(), 0);
    assert_eq!(view.report().entities_changed(), 0);
    assert_eq!(view.report().entities_removed(), 0);

    for id in [future_node, retracted, plain] {
        let real = db.get_node(id).ok().map(|n| n.properties);
        let via = view.get_node(id).ok().map(|n| n.properties);
        assert_eq!(
            real, via,
            "no-op view current-state must equal the real DB for node {id}"
        );
    }
    assert!(
        view.get_node(future_node).is_ok(),
        "future valid_from node is present (matches the real current-state index)"
    );
    assert!(
        view.get_node(retracted).is_err(),
        "future valid_to retracted node is absent (matches the real current-state index)"
    );
}

// ---------------------------------------------------------------------------
// Valid-time supersession (ADR-0061, Issue #4215)
// ---------------------------------------------------------------------------

/// Microseconds between two steps of the valid-time grid below.
const STEP: i64 = 1_000_000;

/// Valid time `step` on a grid that ends well before now.
fn at(step: i64) -> Timestamp {
    let base = 1_600_000_000_000_000;
    Timestamp::new(base + step * STEP, 0).expect("grid ts")
}

fn opts(source: &str, valid_from: Timestamp) -> WriteRequestOptions {
    WriteRequestOptions::new()
        .with_provenance(prov(source))
        .with_valid_from(valid_from)
}

fn num(key: &str, value: i64) -> PropertyMap {
    PropertyMapBuilder::new().insert(key, value).build()
}

fn pop(properties: &PropertyMap) -> Option<i64> {
    properties.get("pop").and_then(|v| v.as_int())
}

fn replay_without(db: &AletheiaDB, source: &str) -> CounterfactualView {
    db.counterfactual_replay(
        "view",
        ExclusionPredicate::source(source),
        CounterfactualConfig::default(),
    )
    .expect("view materializes")
}

/// One entity of each kind, created with `pop = 1` valid from step 0.
fn node_and_edge(db: &AletheiaDB) -> (NodeId, EdgeId) {
    let node = db
        .create_node_with_options("City", num("pop", 1), opts("Y", at(0)))
        .expect("create node");
    let edge = db
        .create_edge_with_options(node, node, "ROAD", num("pop", 1), opts("Y", at(0)))
        .expect("create edge");
    (node, edge)
}

/// Write `pop = value` valid from `step` on both entities.
fn update_both(db: &AletheiaDB, ids: (NodeId, EdgeId), value: i64, step: i64, source: &str) {
    db.update_node_with_options(ids.0, num("pop", value), opts(source, at(step)))
        .expect("update node");
    db.update_edge_with_options(ids.1, num("pop", value), opts(source, at(step)))
        .expect("update edge");
}

/// Assert the current `pop` and the `pop` at each listed step, for both kinds.
fn assert_view(
    view: &CounterfactualView,
    (node, edge): (NodeId, EdgeId),
    current: Option<i64>,
    timeline: &[(i64, Option<i64>)],
) {
    let now = time::now();
    let node_pop = view.get_node(node).ok().and_then(|n| pop(&n.properties));
    let edge_pop = view.get_edge(edge).ok().and_then(|e| pop(&e.properties));
    assert_eq!((node_pop, edge_pop), (current, current), "current state");
    for &(step, expected) in timeline {
        let node_pop = view
            .get_node_at_time(node, at(step), now)
            .ok()
            .and_then(|n| pop(&n.properties));
        let edge_pop = view
            .get_edge_at_time(edge, at(step), now)
            .ok()
            .and_then(|e| pop(&e.properties));
        assert_eq!((node_pop, edge_pop), (expected, expected), "at step {step}");
    }
}

#[test]
fn noop_view_keeps_the_time_before_a_later_update() {
    let db = AletheiaDB::new().expect("db");
    let ids = node_and_edge(&db);
    update_both(&db, ids, 3, 5, "Y");

    let view = replay_without(&db, "nobody");
    assert_view(
        &view,
        ids,
        Some(3),
        &[(0, Some(1)), (3, Some(1)), (5, Some(3))],
    );
}

#[test]
fn noop_view_keeps_an_entity_with_a_backdated_update() {
    let db = AletheiaDB::new().expect("db");
    let ids = node_and_edge(&db);
    update_both(&db, ids, 3, 5, "Y");
    update_both(&db, ids, 2, 0, "Y");

    let view = replay_without(&db, "nobody");
    assert_view(
        &view,
        ids,
        Some(3),
        &[(0, Some(2)), (3, Some(2)), (5, Some(3))],
    );
    assert_eq!(view.report().entities_changed(), 0);
    assert_eq!(view.report().entities_removed(), 0);

    // A write after the backdated one still has an entity to land on.
    update_both(&db, ids, 4, 6, "Y");
    let view = replay_without(&db, "nobody");
    assert_view(
        &view,
        ids,
        Some(4),
        &[(3, Some(2)), (5, Some(3)), (6, Some(4))],
    );
    assert_eq!(view.report().orphaned_updates(), 0);
    assert_eq!(view.report().entities_removed(), 0);
}

#[test]
fn excluding_a_backdated_update_restores_the_value_it_replaced() {
    let db = AletheiaDB::new().expect("db");
    let ids = node_and_edge(&db);
    update_both(&db, ids, 3, 5, "Y");
    update_both(&db, ids, 2, 0, "X");

    let view = replay_without(&db, "X");
    assert_view(&view, ids, Some(3), &[(3, Some(1)), (5, Some(3))]);
    assert_eq!(view.report().excluded_writes(), 2);
    assert_eq!(
        view.report().entities_changed(),
        0,
        "current state is equal"
    );
}

#[test]
fn excluding_the_later_value_opens_the_backdated_one() {
    // The backdated write ends at step 5 only because X wrote there. Without X
    // nothing ends it, so it is the current state.
    let db = AletheiaDB::new().expect("db");
    let ids = node_and_edge(&db);
    update_both(&db, ids, 3, 5, "X");
    update_both(&db, ids, 2, 2, "Y");

    let view = replay_without(&db, "X");
    assert_view(
        &view,
        ids,
        Some(2),
        &[(0, Some(1)), (2, Some(2)), (9, Some(2))],
    );
    assert_eq!(view.report().entities_changed(), 2);
    assert_eq!(view.report().entities_removed(), 0);
}

#[test]
fn a_retraction_without_the_last_update_ends_the_earlier_value() {
    let db = AletheiaDB::new().expect("db");
    let ids = node_and_edge(&db);
    update_both(&db, ids, 3, 5, "X");
    db.retract_edge(ids.1, at(8)).expect("retract edge");
    db.retract_node(ids.0, at(8)).expect("retract node");

    let noop = replay_without(&db, "nobody");
    assert_view(&noop, ids, None, &[(3, Some(1)), (5, Some(3)), (8, None)]);
    let view = replay_without(&db, "X");
    assert_view(&view, ids, None, &[(3, Some(1)), (5, Some(1)), (8, None)]);
}

#[test]
fn a_retraction_at_the_last_valid_from_keeps_the_earlier_values() {
    // Its interval is empty, like that of a delete, but a delete withdraws the
    // entity at every valid time.
    let db = AletheiaDB::new().expect("db");
    let retracted = node_and_edge(&db);
    update_both(&db, retracted, 3, 5, "Y");
    db.retract_edge(retracted.1, at(5)).expect("retract edge");
    db.retract_node(retracted.0, at(5)).expect("retract node");
    let deleted = node_and_edge(&db);
    update_both(&db, deleted, 3, 5, "Y");
    db.write(|tx| tx.delete_edge(deleted.1))
        .expect("delete edge");
    db.write(|tx| tx.delete_node(deleted.0))
        .expect("delete node");

    let view = replay_without(&db, "nobody");
    assert_view(&view, retracted, None, &[(3, Some(1)), (5, None)]);
    assert_view(&view, deleted, None, &[(3, None), (5, None)]);
}

#[test]
fn two_updates_in_one_transaction_replay_as_written() {
    // The second update merges onto the first one, which is a backfill, so it
    // carries `note` although the state before the transaction did not.
    let db = AletheiaDB::new().expect("db");
    let ids = node_and_edge(&db);
    update_both(&db, ids, 3, 5, "Y");
    db.write(|tx| {
        tx.update_node_with_options(ids.0, num("note", 7), opts("Y", at(2)))?;
        tx.update_node_with_options(ids.0, num("pop", 4), opts("Y", at(6)))?;
        tx.update_edge_with_options(ids.1, num("note", 7), opts("Y", at(2)))?;
        tx.update_edge_with_options(ids.1, num("pop", 4), opts("Y", at(6)))
    })
    .expect("two updates per entity");

    let view = replay_without(&db, "nobody");
    assert_eq!(
        view.get_node(ids.0).expect("node").properties,
        db.get_node(ids.0).expect("node").properties
    );
    assert_eq!(
        view.get_edge(ids.1).expect("edge").properties,
        db.get_edge(ids.1).expect("edge").properties
    );
    assert_eq!(view.report().entities_changed(), 0);
}

/// One randomized write: `(kind, key, step, by_x)`.
type RandomWrite = (u8, u8, i64, bool);

/// Apply `writes` to a fresh node and edge. Every value is new, so a replay can
/// tell each write from the ones before it. With `skip_x`, X writes nothing.
fn seed_random(db: &AletheiaDB, writes: &[RandomWrite], skip_x: bool) -> (NodeId, EdgeId) {
    let (node, edge) = node_and_edge(db);
    for (i, &(kind, key, step, by_x)) in writes.iter().enumerate() {
        if by_x && skip_x {
            continue;
        }
        let source = if by_x { "X" } else { "Y" };
        let patch = num(["pop", "a", "b"][key as usize], 100 + i as i64);
        // The last kinds end the entity. A later write to it then fails, and a
        // retraction before the last valid start is refused: both write nothing.
        let _ = match kind {
            0..=11 => db.update_node_with_options(node, patch, opts(source, at(step))),
            12..=23 => db.update_edge_with_options(edge, patch, opts(source, at(step))),
            24 => db.retract_node(node, at(step)).map(drop),
            25 => db.retract_edge(edge, at(step)).map(drop),
            26 => db.write(|tx| tx.delete_node(node)),
            _ => db.write(|tx| tx.delete_edge(edge)),
        };
    }
    (node, edge)
}

/// Properties of both entities at `(valid, tx)` through any reader.
macro_rules! facts_at {
    ($reader:expr, $ids:expr, $valid:expr, $tx:expr) => {
        (
            $reader
                .get_node_at_time($ids.0, $valid, $tx)
                .ok()
                .map(|n| n.properties),
            $reader
                .get_edge_at_time($ids.1, $valid, $tx)
                .ok()
                .map(|e| e.properties),
        )
    };
}

/// Current properties of both entities through any reader.
macro_rules! facts_now {
    ($reader:expr, $ids:expr) => {
        (
            $reader.get_node($ids.0).ok().map(|n| n.properties),
            $reader.get_edge($ids.1).ok().map(|e| e.properties),
        )
    };
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Property: a view that excludes nothing answers every read like the real
    /// database, at every valid time and at every recorded transaction time.
    #[test]
    fn noop_view_equals_the_real_database(
        writes in prop::collection::vec((0u8..28, 0u8..3, 0i64..8, any::<bool>()), 1..24),
    ) {
        let db = AletheiaDB::new().expect("db");
        let ids = seed_random(&db, &writes, false);
        let view = replay_without(&db, "nobody");

        prop_assert_eq!(facts_now!(view, ids), facts_now!(db, ids));
        let node_history = db.get_node_history(ids.0).expect("node history");
        let edge_history = db.get_edge_history(ids.1).expect("edge history");
        prop_assert_eq!(
            format!("{:?}", view.get_node_history(ids.0).expect("history")),
            format!("{node_history:?}")
        );
        prop_assert_eq!(
            format!("{:?}", view.get_edge_history(ids.1).expect("history")),
            format!("{edge_history:?}")
        );
        let tx_times = node_history
            .versions
            .iter()
            .chain(&edge_history.versions)
            .map(|v| v.temporal.transaction_time().start())
            .chain([time::now()]);
        for tx in tx_times {
            for step in -1..9 {
                prop_assert_eq!(
                    facts_at!(view, ids, at(step), tx),
                    facts_at!(db, ids, at(step), tx),
                    "step {} tx {:?}", step, tx
                );
            }
        }
        let report = view.report();
        prop_assert_eq!(report.orphaned_updates(), 0);
        prop_assert_eq!(report.entities_changed() + report.entities_removed(), 0);
    }

    /// Property: a view without X equals a database that X never wrote to.
    #[test]
    fn view_without_a_source_equals_a_database_it_never_wrote_to(
        writes in prop::collection::vec((0u8..24, 0u8..3, 0i64..8, any::<bool>()), 1..24),
        ending in prop::option::of(24u8..28),
    ) {
        // A retraction at step 8 comes after every valid start.
        let mut writes = writes;
        writes.extend(ending.map(|kind| (kind, 0, 8, false)));

        let db = AletheiaDB::new().expect("db");
        let ids = seed_random(&db, &writes, false);
        let view = replay_without(&db, "X");
        let without_x = AletheiaDB::new().expect("db");
        let other_ids = seed_random(&without_x, &writes, true);

        prop_assert_eq!(facts_now!(view, ids), facts_now!(without_x, other_ids));
        let now = time::now();
        for step in -1..9 {
            prop_assert_eq!(
                facts_at!(view, ids, at(step), now),
                facts_at!(without_x, other_ids, at(step), now),
                "step {}", step
            );
        }
    }
}
