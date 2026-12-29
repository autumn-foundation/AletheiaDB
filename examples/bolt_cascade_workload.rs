//! Deterministic workload for `delete_node_cascade` on hub nodes, for
//! instruction-count profiling under callgrind.
//!
//! Builds hubs of `BOLT_DEGREE` edges (half outgoing, half incoming) and
//! removes each with `delete_node_cascade`. `BOLT_DELETE=0` runs only the
//! build phase, so the cost of the delete phase is the difference between
//! the two runs.
//!
//! ```text
//! cargo build --release --example bolt_cascade_workload
//! BOLT_DELETE=1 valgrind --tool=callgrind --callgrind-out-file=/tmp/cg.out \
//!     target/release/examples/bolt_cascade_workload
//! ```
//!
//! Env vars: `BOLT_HUBS` (default 20), `BOLT_DEGREE` (default 500),
//! `BOLT_DELETE` (default 1).

use aletheiadb::AletheiaDB;
use aletheiadb::api::transaction::WriteOps;
use aletheiadb::core::PropertyMapBuilder;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let hubs = env_usize("BOLT_HUBS", 20);
    let degree = env_usize("BOLT_DEGREE", 500);
    let delete = env_usize("BOLT_DELETE", 1) != 0;

    let db = AletheiaDB::new().expect("create ephemeral db");
    let mut hub_ids = Vec::with_capacity(hubs);
    for h in 0..hubs {
        let hub = db
            .create_node(
                "Hub",
                PropertyMapBuilder::new()
                    .insert("name", format!("hub{h}"))
                    .build(),
            )
            .expect("hub");
        for i in 0..degree {
            let leaf = db
                .create_node(
                    "Leaf",
                    PropertyMapBuilder::new().insert("i", i as i64).build(),
                )
                .expect("leaf");
            let (s, t) = if i % 2 == 0 { (hub, leaf) } else { (leaf, hub) };
            db.create_edge(
                s,
                t,
                "LINK",
                PropertyMapBuilder::new().insert("w", i as i64).build(),
            )
            .expect("edge");
        }
        hub_ids.push(hub);
    }
    let mut removed = 0usize;
    if delete {
        for hub in hub_ids {
            removed += db.count_connected_edges(hub).expect("count");
            db.write(|tx| tx.delete_node_cascade(hub)).expect("cascade");
        }
    }
    println!("edges removed: {removed}");
}
