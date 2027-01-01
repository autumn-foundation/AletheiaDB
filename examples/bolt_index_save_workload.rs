//! Deterministic workload for index saves while a database is in use, for
//! instruction-count and allocation-count profiling.
//!
//! The database is the memory of an agent. People and projects have facts, and
//! each fact has a sentence of text, a source and a confidence. Some facts were
//! revised. Then the agent goes on: each round writes a few new facts and
//! revises some old ones, and saves the indexes. At the end the database closes
//! and opens again.
//!
//! Two phases run in functions of their own, so that a profile can select one:
//!
//! - `save_phase`: one `persist_indexes()` after the writes of each round
//! - `open_phase`: the open after the last round
//!
//! ```text
//! cargo build --profile bench --example bolt_index_save_workload
//! B=target/release/examples/bolt_index_save_workload
//! for p in save_phase open_phase; do
//!     valgrind --tool=callgrind --toggle-collect="*$p*" \
//!         --callgrind-out-file=/tmp/$p.out $B
//! done
//! # Allocations of the saves: subtract the same run with BOLT_SAVES=0.
//! BOLT_OPEN=0 valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out $B
//! ```
//!
//! Env vars: `BOLT_FACTS` (default 4000), `BOLT_ROUNDS` (default 10),
//! `BOLT_CHANGES` (writes in a round, default 100), `BOLT_INCREMENTAL` (1 turns
//! on `PersistenceConfig::incremental_saves`), `BOLT_SAVES` (0 writes the
//! rounds and does not save), `BOLT_OPEN` (0 stops before the close).
//!
//! The last line has a digest of every node, edge and history after the open.
//! Compare it between two builds to prove that no answer changed.
//!
//! Recorded on trunk `2ac2e92`, and after a save converts each delta with no
//! property map in between (`src/storage/index_persistence/temporal.rs`). The
//! digest is `9bc9195bf33c431b` for both.
//!
//! | Phase | Counter | Before | After |
//! |-------|---------|-------:|------:|
//! | save  | callgrind `Ir` | 811,724,000 | 767,579,244 |
//! | save  | DHAT blocks | 632,258 | 457,498 |
//! | save  | DHAT bytes | 307,383,345 | 293,957,145 |
//!
//! Recorded on trunk `12340a1`, and after the text table of a file
//! (`src/storage/index_persistence/texts.rs`) hashes each text once. The digest
//! with 20,000 facts and 3 rounds is `a59fec1661235001` for both. `Ir` differs by
//! up to 0.7% between two runs of one build.
//!
//! | Phase | Counter | Before | After |
//! |-------|---------|-------:|------:|
//! | save  | callgrind `Ir` | 771,352,229 | 677,421,445 |
//! | save, in `TextTable::id_of` | callgrind `Ir` | 197,251,296 | 105,326,924 |
//! | save, 20,000 facts, 3 rounds | callgrind `Ir` | 1,068,085,106 | 943,433,402 |
//! | save, `BOLT_INCREMENTAL=1` | callgrind `Ir` | 57,906,238 | 58,012,815 |
//! | save  | DHAT blocks | 457,561 | 457,558 |
//! | save  | DHAT bytes | 292,779,251 | 289,289,271 |

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::prelude::*;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;

/// Facts that belong to one person or project.
const FACTS_PER_SUBJECT: usize = 8;
/// Writes in one transaction. A transaction must fit in the WAL ring.
const BATCH: usize = 200;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn open(dir: &Path, incremental: bool) -> AletheiaDB {
    let mut config = durable_config_for_data_dir(dir);
    // Without the open phase, the close must not add a save of its own.
    config.persistence.persist_on_shutdown = env_usize("BOLT_OPEN", 1) != 0;
    config.persistence.incremental_saves = incremental;
    AletheiaDB::with_unified_config(config).expect("open database")
}

fn subject_properties(subject: usize) -> PropertyMap {
    PropertyMapBuilder::new()
        .insert("name", format!("subject {subject}"))
        .insert("team", format!("team {}", subject % 12))
        .insert("active", !subject.is_multiple_of(5))
        .build()
}

fn fact_properties(fact: usize, revision: usize) -> PropertyMap {
    const VERBS: [&str; 5] = ["prefers", "works on", "moved to", "reviewed", "owns"];
    let verb = VERBS[(fact + revision) % VERBS.len()];
    PropertyMapBuilder::new()
        .insert(
            "text",
            format!(
                "subject {} {verb} item {} since week {revision}",
                fact / FACTS_PER_SUBJECT,
                fact * 31 % 977
            ),
        )
        .insert("source", format!("session {}", fact % 60))
        .insert("confidence", 0.5 + (fact % 50) as f64 / 100.0)
        .insert("revision", revision as i64)
        .build()
}

struct Memory {
    subjects: Vec<NodeId>,
    facts: Vec<NodeId>,
    links: Vec<EdgeId>,
}

impl Memory {
    fn add_facts(&mut self, db: &AletheiaDB, count: usize) {
        let end = self.facts.len() + count;
        while self.facts.len() < end {
            db.write(|tx| {
                for fact in self.facts.len()..end.min(self.facts.len() + BATCH) {
                    let id = tx.create_node("Fact", fact_properties(fact, 0))?;
                    let subject = self.subjects[fact / FACTS_PER_SUBJECT % self.subjects.len()];
                    let since = PropertyMapBuilder::new()
                        .insert("weight", (fact % 7) as i64)
                        .build();
                    self.links
                        .push(tx.create_edge(subject, id, "HAS_FACT", since)?);
                    self.facts.push(id);
                }
                Ok::<_, Error>(())
            })
            .expect("add facts");
        }
    }

    fn revise(&self, db: &AletheiaDB, facts: impl Iterator<Item = usize>, revision: usize) {
        let facts: Vec<usize> = facts.collect();
        for batch in facts.chunks(BATCH) {
            db.write(|tx| {
                for fact in batch {
                    tx.update_node(self.facts[*fact], fact_properties(*fact, revision))?;
                }
                Ok::<_, Error>(())
            })
            .expect("revise facts");
        }
    }
}

fn build(db: &AletheiaDB, facts: usize) -> Memory {
    let subjects = db
        .write(|tx| {
            (0..facts.div_ceil(FACTS_PER_SUBJECT))
                .map(|subject| tx.create_node("Subject", subject_properties(subject)))
                .collect::<Result<Vec<_>>>()
        })
        .expect("add subjects");
    let mut memory = Memory {
        subjects,
        facts: Vec::new(),
        links: Vec::new(),
    };
    memory.add_facts(db, facts);
    for revision in 1..4 {
        memory.revise(db, (revision..facts).step_by(3), revision);
    }
    memory
}

#[inline(never)]
fn save_phase(db: &AletheiaDB) {
    db.persist_indexes().expect("save");
}

#[inline(never)]
fn open_phase(dir: &Path, incremental: bool) -> AletheiaDB {
    open(dir, incremental)
}

/// Everything in the database, in one number that does not depend on the clock.
fn digest(db: &AletheiaDB, memory: &Memory) -> u64 {
    fn add(hasher: &mut DefaultHasher, id: u64, properties: &PropertyMap) {
        id.hash(hasher);
        for key in [
            "name",
            "team",
            "active",
            "text",
            "source",
            "confidence",
            "revision",
            "weight",
        ] {
            format!("{:?}", properties.get(key)).hash(hasher);
        }
    }
    let mut hasher = DefaultHasher::new();
    for id in memory.subjects.iter().chain(&memory.facts) {
        let node = db.get_node(*id).expect("node");
        add(&mut hasher, id.as_u64(), &node.properties);
        for version in &db.get_node_history(*id).expect("history").versions {
            add(&mut hasher, id.as_u64(), &version.properties);
        }
    }
    for id in &memory.links {
        let edge = db.get_edge(*id).expect("edge");
        (edge.source.as_u64(), edge.target.as_u64()).hash(&mut hasher);
        add(&mut hasher, id.as_u64(), &edge.properties);
    }
    hasher.finish()
}

fn main() {
    let facts = env_usize("BOLT_FACTS", 4000);
    let rounds = env_usize("BOLT_ROUNDS", 10);
    let changes = env_usize("BOLT_CHANGES", 100);
    let incremental = env_usize("BOLT_INCREMENTAL", 0) != 0;
    let saves = env_usize("BOLT_SAVES", 1) != 0;

    let dir = tempfile::tempdir().expect("temp dir");
    let db = open(dir.path(), incremental);
    let mut memory = build(&db, facts);
    // The first save writes everything in either mode.
    db.persist_indexes().expect("first save");

    for round in 0..rounds {
        // A third are new facts, and the rest are revisions.
        let new = changes / 3;
        let revised = (0..changes - new).map(|i| (round * 271 + i * 37) % facts);
        memory.add_facts(&db, new);
        memory.revise(&db, revised, 4 + round);
        if saves {
            save_phase(&db);
        }
    }
    if env_usize("BOLT_OPEN", 1) == 0 {
        return;
    }
    drop(db);
    let db = open_phase(dir.path(), incremental);
    println!(
        "nodes={} edges={} digest={:016x}",
        db.node_count(),
        db.edge_count(),
        digest(&db, &memory)
    );
}
