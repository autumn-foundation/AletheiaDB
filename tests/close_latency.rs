//! Dropping a durable database does not wait out the persistence worker's
//! one-second poll.
//!
//! The worker slept a full second between policy checks and only looked at
//! the shutdown flag after it woke, so every `drop` of a database opened with
//! `AletheiaDB::open` blocked for up to a second (every CLI run, every
//! reopen in a test).

use aletheiadb::AletheiaDB;
use aletheiadb::core::property::PropertyMapBuilder;
use std::time::{Duration, Instant};

#[test]
fn dropping_a_durable_database_is_prompt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut slowest = Duration::ZERO;
    for round in 0..3 {
        let db = AletheiaDB::open(dir.path()).expect("open");
        db.create_node(
            "N",
            PropertyMapBuilder::new().insert("round", round).build(),
        )
        .expect("create");
        let started = Instant::now();
        drop(db);
        slowest = slowest.max(started.elapsed());
    }
    // The old behavior took ~1s per drop. Leave plenty of room for the
    // final index persist on a slow runner.
    assert!(
        slowest < Duration::from_millis(700),
        "drop took {slowest:?}"
    );
    let db = AletheiaDB::open(dir.path()).expect("reopen");
    assert_eq!(db.node_count(), 3, "the final persist still ran");
}
