//! Deterministic workload for history in the cold tier (ADR-0089), for
//! instruction-count and allocation-count profiling.
//!
//! The database is a code graph with cold storage on. Files hold symbols, and
//! each symbol calls two others. Every revision changes the body of a third of
//! the symbols, the line count of their files, and some call edges. After the
//! last revision the history moves to disk, as the background worker does it.
//! Then a session asks about the past.
//!
//! Three phases run in functions of their own, so that a profile can select one:
//!
//! - `flush_phase`: `flush_history` moves all old versions to disk
//! - `read_phase`: check out all symbols and calls of three old revisions, then
//!   read the full history of a tenth of the symbols
//! - `reopen_phase`: close the database, open it, and read one revision
//!
//! ```text
//! cargo build --profile bench --example bolt_cold_history_workload
//! B=target/release/examples/bolt_cold_history_workload
//! for p in flush_phase read_phase reopen_phase; do
//!     valgrind --tool=callgrind --toggle-collect="*$p*" \
//!         --callgrind-out-file=/tmp/$p.out $B
//! done
//! # Allocations: subtract a run with BOLT_STOP=<the phase before>.
//! valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out $B
//! ```
//!
//! Env vars: `BOLT_SYMBOLS` (default 600), `BOLT_REVISIONS` (default 20),
//! `BOLT_STOP` (default 3; 0 stops after the writes, 1 after the flush, 2 after
//! the reads), `BOLT_SCATTER=1` (read the symbols and calls in an order in which
//! neighbours are far apart).
//!
//! The last line has a digest of everything that the reads returned. Compare it
//! between two builds to prove that no answer changed.
//!
//! Recorded on trunk `de63a0d`, and after each thread keeps its zstd contexts
//! (`src/storage/compression.rs`). The digest is `f1497319b899c779` for both.
//!
//! | Phase | Counter | Before | After |
//! |-------|---------|-------:|------:|
//! | flush | callgrind `Ir` | 13,634,817,720 | 1,204,443,840 |
//! | flush | DHAT bytes | 57,642,842,255 | 59,115,576 |
//! | read | callgrind `Ir` | 392,423,258 | 263,227,680 |
//! | read | DHAT bytes | 29,478,027,404 | 20,336,653 |
//! | reopen | callgrind `Ir` | 644,567,695 | 539,176,497 |
//! | reopen | DHAT bytes | 23,987,801,545 | 73,614,795 |
//!
//! Recorded again on trunk `6190d91`, after the cold tier moved from Redb to
//! sorted files (ADR-0094). The digest is the same, and `b0972a0bef0e9d95` with
//! `BOLT_SYMBOLS=6000`.
//!
//! "After" keeps the blocks that reads opened last
//! (`src/storage/sorted_files/cache.rs`).
//!
//! | Phase | Counter | Before | After |
//! |-------|---------|-------:|------:|
//! | flush | callgrind `Ir` | 523,506,905 | 509,165,391 |
//! | read | callgrind `Ir` | 749,408,192 | 191,169,683 |
//! | read | DHAT bytes | 69,779,919 | 20,535,666 |
//! | reopen | callgrind `Ir` | 944,403,101 | 481,070,276 |
//! | reopen | DHAT bytes | 103,558,167 | 63,203,770 |
//! | read, 6,000 symbols | callgrind `Ir` | 15,339,788,377 | 4,290,445,345 |
//! | the same, `BOLT_SCATTER=1` | callgrind `Ir` | 15,254,783,081 | 12,704,088,720 |
//! | reopen, 6,000 symbols | callgrind `Ir` | 9,226,677,525 | 4,773,559,512 |

use aletheiadb::config::durable_config_for_data_dir;
use aletheiadb::core::graph::{Edge, Node};
use aletheiadb::core::history::EntityHistory;
use aletheiadb::prelude::*;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;

const SYMBOLS_PER_FILE: usize = 10;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn open(dir: &Path) -> AletheiaDB {
    let mut config = durable_config_for_data_dir(dir);
    config.historical.enable_cold_storage_in(dir);
    // The workload runs the flush itself, at a fixed point.
    config.historical.auto_flush = false;
    AletheiaDB::with_unified_config(config).expect("open database")
}

/// The body of a symbol: some lines of code that differ between revisions.
fn body(symbol: usize, revision: usize) -> String {
    use std::fmt::Write;
    let mut text = format!("pub fn symbol_{symbol}(input: &Request) -> Result<Reply> {{\n");
    for line in 0..4 + symbol % 9 {
        let edited = if (line + revision).is_multiple_of(3) {
            revision
        } else {
            0
        };
        let _ = writeln!(
            text,
            "    let step_{line} = helper_{}(input, {})?;",
            (symbol * 7 + line * 3 + edited) % 97,
            edited * 31 + line
        );
    }
    text.push_str("    Ok(Reply::from(step_0))\n}\n");
    text
}

fn symbol_properties(symbol: usize, revision: usize) -> PropertyMap {
    PropertyMapBuilder::new()
        .insert("name", format!("symbol_{symbol}"))
        .insert("kind", "function")
        .insert("line", (symbol % 200 * 12 + revision) as i64)
        .insert("body", body(symbol, revision))
        .build()
}

fn file_properties(file: usize, revision: usize) -> PropertyMap {
    PropertyMapBuilder::new()
        .insert("path", format!("src/module_{}/file_{file}.rs", file % 8))
        .insert("lines", (400 + file + revision * 3) as i64)
        .build()
}

fn call_properties(call: usize, revision: usize) -> PropertyMap {
    PropertyMapBuilder::new()
        .insert("sites", (call % 5 + revision) as i64)
        .build()
}

struct Repository {
    symbols: Vec<NodeId>,
    calls: Vec<EdgeId>,
    /// A time after each revision.
    commits: Vec<Timestamp>,
}

fn write_history(db: &AletheiaDB, symbols: usize, revisions: usize) -> Repository {
    let files = symbols.div_ceil(SYMBOLS_PER_FILE);
    let write = |f: &mut dyn FnMut(&mut _) -> Result<()>| db.write(|tx| f(tx)).expect("commit");

    let (mut file_ids, mut symbol_ids, mut calls) = (Vec::new(), Vec::new(), Vec::new());
    write(&mut |tx: &mut WriteTransaction| {
        for file in 0..files {
            file_ids.push(tx.create_node("File", file_properties(file, 0))?);
        }
        Ok(())
    });
    // One transaction must fit in the WAL ring, so write in batches.
    for start in (0..symbols).step_by(100) {
        write(&mut |tx: &mut WriteTransaction| {
            for symbol in start..(start + 100).min(symbols) {
                let id = tx.create_node("Symbol", symbol_properties(symbol, 0))?;
                tx.create_edge(
                    file_ids[symbol / SYMBOLS_PER_FILE],
                    id,
                    "CONTAINS",
                    PropertyMap::new(),
                )?;
                symbol_ids.push(id);
            }
            Ok(())
        });
    }
    for start in (0..symbols).step_by(100) {
        write(&mut |tx: &mut WriteTransaction| {
            for symbol in start..(start + 100).min(symbols) {
                for step in [1, 17] {
                    let callee = symbol_ids[(symbol + step) % symbols];
                    let properties = call_properties(calls.len(), 0);
                    calls.push(tx.create_edge(symbol_ids[symbol], callee, "CALLS", properties)?);
                }
            }
            Ok(())
        });
    }

    let mut commits = vec![time::now()];
    for revision in 1..revisions {
        write(&mut |tx: &mut WriteTransaction| {
            for symbol in (revision % 3..symbols).step_by(3) {
                tx.update_node(symbol_ids[symbol], symbol_properties(symbol, revision))?;
            }
            for (file, id) in file_ids.iter().enumerate() {
                tx.update_node(*id, file_properties(file, revision))?;
            }
            for call in (revision % 8..calls.len()).step_by(8) {
                tx.update_edge(calls[call], call_properties(call, revision))?;
            }
            Ok(())
        });
        commits.push(time::now());
    }
    if env_usize("BOLT_SCATTER", 0) == 1 {
        scatter(&mut symbol_ids);
        scatter(&mut calls);
    }
    Repository {
        symbols: symbol_ids,
        calls,
        commits,
    }
}

/// Reorder `ids` so that neighbours are far apart, the same way in each run.
fn scatter<T>(ids: &mut [T]) {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    for last in (1..ids.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ids.swap(last, (state % (last as u64 + 1)) as usize);
    }
}

/// What the reads returned, in one number that does not depend on the clock.
#[derive(Default)]
struct Answers {
    rows: usize,
    hasher: DefaultHasher,
}

impl Answers {
    fn add(&mut self, entity: u64, properties: &PropertyMap) {
        self.rows += 1;
        entity.hash(&mut self.hasher);
        for key in ["name", "kind", "line", "body", "sites"] {
            format!("{:?}", properties.get(key)).hash(&mut self.hasher);
        }
    }
}

fn size_of_files(dir: &Path) -> u64 {
    let files = std::fs::read_dir(dir).expect("the cold tier");
    files
        .map(|file| file.and_then(|file| file.metadata()).expect("file").len())
        .sum()
}

#[inline(never)]
fn flush_phase(db: &AletheiaDB) -> usize {
    db.flush_history().expect("flush").versions_moved()
}

/// Check out one revision: each symbol and each call as it was then.
fn check_out(db: &AletheiaDB, repository: &Repository, revision: usize) -> Checkout {
    let at = repository.commits[revision];
    let nodes = repository.symbols.iter();
    let edges = repository.calls.iter();
    (
        nodes
            .map(|id| db.get_node_at_time(*id, at, at).expect("symbol"))
            .collect(),
        edges
            .map(|id| db.get_edge_at_time(*id, at, at).expect("call"))
            .collect(),
    )
}

type Checkout = (Vec<Node>, Vec<Edge>);

#[inline(never)]
fn read_phase(db: &AletheiaDB, repository: &Repository) -> (Vec<Checkout>, Vec<EntityHistory>) {
    let last = repository.commits.len() - 1;
    let revisions = [last / 4, last / 2, last * 3 / 4];
    let checkouts = revisions
        .iter()
        .map(|revision| check_out(db, repository, *revision))
        .collect();
    let histories = repository
        .symbols
        .iter()
        .step_by(10)
        .map(|id| db.get_node_history(*id).expect("history"))
        .collect();
    (checkouts, histories)
}

#[inline(never)]
fn reopen_phase(db: AletheiaDB, dir: &Path, repository: &Repository) -> (AletheiaDB, Checkout) {
    drop(db);
    let db = open(dir);
    let checkout = check_out(&db, repository, repository.commits.len() / 2);
    (db, checkout)
}

fn main() {
    let symbols = env_usize("BOLT_SYMBOLS", 600);
    let revisions = env_usize("BOLT_REVISIONS", 20);
    let stop = env_usize("BOLT_STOP", 3);

    let dir = tempfile::tempdir().expect("temp dir");
    let db = open(dir.path());
    let repository = write_history(&db, symbols, revisions);
    if stop == 0 {
        return;
    }

    let moved = flush_phase(&db);
    let disk = size_of_files(&dir.path().join("cold.redb.sorted"));
    let cold = db.stats().cold_storage.details.expect("cold storage is on");
    println!(
        "moved={moved} disk={disk} compression_ratio={:.3}",
        cold.compression_ratio
    );
    if stop == 1 {
        return;
    }

    let (mut checkouts, histories) = read_phase(&db, &repository);
    if stop > 2 {
        let (_db, checkout) = reopen_phase(db, dir.path(), &repository);
        checkouts.push(checkout);
    }

    let mut answers = Answers::default();
    for (nodes, edges) in &checkouts {
        for node in nodes {
            answers.add(node.id.as_u64(), &node.properties);
        }
        for edge in edges {
            answers.add(edge.id.as_u64(), &edge.properties);
        }
    }
    for history in &histories {
        for version in &history.versions {
            answers.add(0, &version.properties);
        }
    }
    println!(
        "rows={} digest={:016x}",
        answers.rows,
        answers.hasher.finish()
    );
}
