//! Opens a compat fixture and writes its whole state as text.
//!
//! `cargo xtask release compat-fixture` compiles this file against the
//! **published** crate to record `expected.txt`, and `release_compat` compiles
//! it against this tree to read the same directory back. So it may use only API
//! that every release since 0.2.0 has.

use aletheiadb::encryption::config::EncryptionConfig;
use aletheiadb::*;
use std::fmt::Write as _;
use std::path::Path;

pub fn open(dir: &Path, encryption: EncryptionConfig) -> Result<AletheiaDB> {
    AletheiaDB::with_unified_config(
        AletheiaDBConfig::builder()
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
            .encryption(encryption)
            .build(),
    )
}

fn val(v: &PropertyValue) -> String {
    match v {
        PropertyValue::Null => "null".into(),
        PropertyValue::Bool(b) => format!("bool {b}"),
        PropertyValue::Int(i) => format!("int {i}"),
        PropertyValue::Float(f) => format!("float {f:?}"),
        PropertyValue::String(s) => format!("str {:?}", &**s),
        PropertyValue::Bytes(b) => format!("bytes {:?}", &**b),
        PropertyValue::Array(a) => {
            format!("[{}]", a.iter().map(val).collect::<Vec<_>>().join(", "))
        }
        PropertyValue::Vector(x) => format!("vec {:?}", &**x),
        _ => "other".into(),
    }
}
fn pm(m: &PropertyMap) -> String {
    let mut v: Vec<String> = [
        "name",
        "n",
        "email",
        "f",
        "neg",
        "b",
        "unicode",
        "nothing",
        "bytes",
        "arr",
        "embedding",
        "since",
        "role",
    ]
    .iter()
    .filter_map(|k| m.get(k).map(|x| format!("{k}={}", val(x))))
    .collect();
    v.push(format!("#{}", m.len()));
    v.join("; ")
}
fn iv(b: &BiTemporalInterval) -> String {
    let t = |x: Timestamp| {
        if x.wallclock() > 4_000_000_000_000_000 {
            "open".to_string()
        } else {
            x.wallclock().to_string()
        }
    };
    let (v, x) = (b.valid_time(), b.transaction_time());
    format!(
        "valid {}..{} tx {}..{}",
        t(v.start()),
        t(v.end()),
        t(x.start()),
        t(x.end())
    )
}

/// Everything a client can read back, as text: current state, history with
/// version ids and bi-temporal intervals, `AS OF` reads at the start of each
/// version, vector search, and that the unique constraints still refuse a
/// duplicate.
pub fn dump(db: &AletheiaDB) -> String {
    let mut o = String::new();
    writeln!(o, "counts {} {}", db.node_count(), db.edge_count()).unwrap();
    let mut coords = vec![];
    for i in 0..14u64 {
        let id = NodeId::new(i).unwrap();
        match db.get_node(id) {
            Ok(n) => {
                let mut out: Vec<u64> = db
                    .get_outgoing_edges(id)
                    .iter()
                    .map(|e| e.as_u64())
                    .collect();
                out.sort_unstable();
                let mut inc: Vec<u64> = db
                    .get_incoming_edges(id)
                    .iter()
                    .map(|e| e.as_u64())
                    .collect();
                inc.sort_unstable();
                writeln!(
                    o,
                    "node {i} ns={} {} out={out:?} in={inc:?}",
                    n.namespace().as_str(),
                    pm(&n.properties)
                )
                .unwrap()
            }
            Err(_) => writeln!(o, "node {i} absent").unwrap(),
        }
        if let Ok(h) = db.get_node_history(id) {
            for v in &h.versions {
                let p = v.provenance.as_ref().map(|p| {
                    format!(
                        "{:?}/{:?}/{:?}/{:?}/{:?}",
                        p.source(),
                        p.confidence(),
                        p.note(),
                        p.correlation_id(),
                        p.principal()
                    )
                });
                writeln!(
                    o,
                    "  v{} id={} {} {} {} prov={p:?}",
                    v.version_number,
                    v.version_id.as_u64(),
                    v.label,
                    iv(&v.temporal),
                    pm(&v.properties)
                )
                .unwrap();
                coords.push((
                    v.temporal.valid_time().start(),
                    v.temporal.transaction_time().start(),
                ));
                let at = db.get_node_at_time(
                    id,
                    v.temporal.valid_time().start(),
                    v.temporal.transaction_time().start(),
                );
                writeln!(
                    o,
                    "    asof {}",
                    at.map(|n| pm(&n.properties))
                        .unwrap_or_else(|_| "ERR".into())
                )
                .unwrap();
            }
        }
    }
    for i in 0..10u64 {
        let id = EdgeId::new(i).unwrap();
        match db.get_edge(id) {
            Ok(e) => writeln!(
                o,
                "edge {i} {}->{} {}",
                e.source.as_u64(),
                e.target.as_u64(),
                pm(&e.properties)
            )
            .unwrap(),
            Err(_) => writeln!(o, "edge {i} absent").unwrap(),
        }
        if let Ok(h) = db.get_edge_history(id) {
            for v in &h.versions {
                writeln!(
                    o,
                    "  v{} id={} {} {} {}",
                    v.version_number,
                    v.version_id.as_u64(),
                    v.label,
                    iv(&v.temporal),
                    pm(&v.properties)
                )
                .unwrap();
                coords.push((
                    v.temporal.valid_time().start(),
                    v.temporal.transaction_time().start(),
                ));
            }
        }
    }
    for (k, (v, t)) in coords.iter().enumerate() {
        let mut all = vec![];
        for i in 0..14u64 {
            for e in db.get_outgoing_edges_at_time(NodeId::new(i).unwrap(), *v, *t) {
                all.push((i, e.as_u64()));
            }
        }
        all.sort_unstable();
        writeln!(o, "out@{k} {all:?}").unwrap();
    }
    match db.search_vectors_in("embedding", &[1.0, 0.1, 0.0, 0.0], 4) {
        Ok(r) => {
            let mut r: Vec<_> = r
                .iter()
                .map(|(n, s)| (n.as_u64(), format!("{s:.4}")))
                .collect();
            r.sort_unstable();
            writeln!(o, "knn {r:?}").unwrap()
        }
        Err(e) => writeln!(o, "knn ERR {e}").unwrap(),
    }
    for (l, m) in [
        ("Person", "s1@example.com"),
        ("PersonTail", "t1@example.com"),
    ] {
        let r = db.create_node(l, PropertyMapBuilder::new().insert("email", m).build());
        writeln!(o, "duplicate {l} refused={}", r.is_err()).unwrap();
    }
    o
}
