//! Writes one compat fixture. `cargo xtask release compat-fixture <version>`
//! compiles it, with `tests/integration/release_compat/state.rs`, against the
//! published crate. It is not part of any target in this repository.
//!
//! Usage: `generator <plain|encrypted> <out dir> <key file>`

mod state;

use aletheiadb::api::transaction::WriteRequestOptions;
use aletheiadb::core::namespace::Namespace;
use aletheiadb::encryption::config::EncryptionConfig;
use aletheiadb::encryption::factory::Algorithm;
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::*;
use std::path::Path;

type R<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn props(name: &str, n: i64) -> PropertyMapBuilder {
    PropertyMapBuilder::new()
        .insert("name", name)
        .insert("n", n)
}

/// One of each kind of write. No write fails and no two run at the same time, so
/// a replay of a release that did not log version ids gives the same ids
/// (Issue #4143).
fn batch(db: &AletheiaDB, p: &str, sfx: &str) -> R<()> {
    let person = format!("Person{sfx}");
    let email = |i: i64| format!("{p}{i}@example.com");
    let all = db.create_node(
        &person,
        props(&format!("{p}-all"), 1)
            .insert("email", email(1).as_str())
            .insert("f", 1.5f64)
            .insert("neg", -0.25f64)
            .insert("b", true)
            .insert("unicode", "Zoë ✓")
            .insert("nothing", PropertyValue::Null)
            .insert("bytes", PropertyValue::Bytes(vec![0u8, 1, 255].into()))
            .insert_vector("embedding", &[1.0, 0.0, 0.0, 0.0])
            .build(),
    )?;
    let past = Timestamp::from(1_700_000_000_000_000i64);
    let old = db.create_node_with_valid_time(
        &person,
        props(&format!("{p}-backdated"), 2)
            .insert("email", email(2).as_str())
            .insert_vector("embedding", &[0.0, 1.0, 0.0, 0.0])
            .build(),
        Some(past),
    )?;
    let prov = Provenance::builder()
        .source("crm")
        .confidence(0.75)
        .note("imported")
        .correlation_id("c-1")
        .principal("alice")
        .build()?;
    let src = db.create_node_with_options(
        "Company",
        props(&format!("{p}-sourced"), 3).build(),
        WriteRequestOptions::new().with_provenance(prov),
    )?;
    let ns = db.create_node_with_options(
        "Note",
        props(&format!("{p}-scoped"), 4).build(),
        WriteRequestOptions::new().with_namespace(Namespace::new("agent-a")?),
    )?;
    let gone = db.create_node("Company", props(&format!("{p}-deleted"), 5).build())?;
    let ended = db.create_node_with_valid_time(
        "Company",
        props(&format!("{p}-retracted"), 6).build(),
        Some(past),
    )?;
    let e1 = db.create_edge(
        all,
        old,
        "KNOWS",
        PropertyMapBuilder::new().insert("since", 2015i64).build(),
    )?;
    db.create_edge(
        all,
        src,
        "WORKS_AT",
        PropertyMapBuilder::new().insert("role", "Engineer").build(),
    )?;
    let e3 = db.create_edge(
        old,
        src,
        "WORKS_AT",
        PropertyMapBuilder::new().insert("role", "Analyst").build(),
    )?;
    db.create_edge(all, all, "SELF", PropertyMap::new())?;
    let _ = ns;
    db.write(|tx| tx.update_node(all, PropertyMapBuilder::new().insert("n", 10i64).build()))?;
    db.write(|tx| tx.update_node(all, PropertyMapBuilder::new().insert("n", 11i64).build()))?;
    db.update_node_with_valid_time(
        old,
        PropertyMapBuilder::new().insert("n", 20i64).build(),
        Some(Timestamp::from(1_710_000_000_000_000i64)),
    )?;
    db.write(|tx| {
        tx.update_edge(
            e1,
            PropertyMapBuilder::new().insert("since", 2016i64).build(),
        )
    })?;
    db.write(|tx| tx.delete_edge(e3))?;
    db.write(|tx| tx.delete_node(gone))?;
    db.retract_node(ended, Timestamp::from(1_720_000_000_000_000i64))?;
    Ok(())
}

fn main() -> R<()> {
    let args: Vec<String> = std::env::args().collect();
    let dir = Path::new(&args[2]);
    let encryption = match args[1].as_str() {
        "plain" => EncryptionConfig::disabled(),
        // Not `Auto`, which depends on the CPU of the machine that runs this.
        "encrypted" => EncryptionConfig {
            algorithm: Algorithm::Aes256Gcm,
            ..EncryptionConfig::file_based(&args[3])
        },
        other => return Err(format!("unknown setup {other}").into()),
    };
    let db = state::open(dir, encryption)?;
    db.unique_constraint("Person", "email").enable()?;
    db.unique_constraint("PersonTail", "email").enable()?;
    db.enable_vector_index("embedding", HnswConfig::new(4, DistanceMetric::Cosine))?;
    batch(&db, "s", "")?;
    db.persist_indexes()?;
    // From here on only the WAL has the writes: the reader must replay them.
    batch(&db, "t", "Tail")?;
    db.backup(&dir.join("backup.albk"))?;
    std::fs::write(dir.join("expected.txt"), state::dump(&db))?;
    // Exit without `Drop`, which would save the tail to the indexes.
    std::process::exit(0)
}
