//! PROSPECT APPARATUS (never merges): W4 semantics probe for the 2026-12-21
//! worker-pool assay. Each check runs once per arm (S = spawn, P = pool).
//! Run alone: `cargo test --features mcp-server --lib prospect_pool_w4 -- --test-threads=1`.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rmcp::model::{CallToolResult, ContentBlock};

use super::{AletheiaMcpServer, RaceOutcome, prospect_pool};
use crate::db::AletheiaDB;

const CAP: usize = 2;

fn ok() -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text("ok")])
}

fn in_flight(s: &AletheiaMcpServer) -> usize {
    s.in_flight_queries.load(Ordering::SeqCst)
}

fn probe(pool_on: bool) {
    prospect_pool::set_enabled(pool_on);
    let threads_before = prospect_pool::threads();
    let s = AletheiaMcpServer::new(Arc::new(AletheiaDB::new().expect("db")));

    // (a) a timed-out call keeps its slot until its closure finishes.
    let g = s.try_acquire_in_flight(CAP).expect("slot");
    let out = s.race_deadline(30, g, || {
        std::thread::sleep(Duration::from_millis(300));
        ok()
    });
    assert!(matches!(out, RaceOutcome::TimedOut), "(a) timed out");
    assert_eq!(in_flight(&s), 1, "(a) slot held after timeout");
    std::thread::sleep(Duration::from_millis(450));
    assert_eq!(in_flight(&s), 0, "(a) slot released when the closure ends");

    // (b) at the cap the next call is refused; after the slow ones end it is not.
    for _ in 0..CAP {
        let g = s.try_acquire_in_flight(CAP).expect("slot");
        let out = s.race_deadline(20, g, || {
            std::thread::sleep(Duration::from_millis(300));
            ok()
        });
        assert!(matches!(out, RaceOutcome::TimedOut));
    }
    assert!(s.try_acquire_in_flight(CAP).is_none(), "(b) refused at cap");
    std::thread::sleep(Duration::from_millis(450));

    // (c) new calls succeed; the pool holds no more than CAP threads.
    for _ in 0..50 {
        let g = s
            .try_acquire_in_flight(CAP)
            .expect("(c) slot after slow calls end");
        assert!(matches!(
            s.race_deadline(1_000, g, ok),
            RaceOutcome::Completed(_)
        ));
    }
    if pool_on {
        let grown = prospect_pool::threads() - threads_before;
        assert!(grown <= CAP, "(c) pool grew by {grown} > cap {CAP}");
    }

    // (d) a panic is WorkerDied, and the next call is still served.
    let g = s.try_acquire_in_flight(CAP).expect("slot");
    let out = s.race_deadline(1_000, g, || panic!("prospect probe panic"));
    assert!(
        matches!(out, RaceOutcome::WorkerDied),
        "(d) panic is WorkerDied"
    );
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(in_flight(&s), 0, "(d) panicked worker released its slot");
    let g = s.try_acquire_in_flight(CAP).expect("slot");
    assert!(matches!(
        s.race_deadline(1_000, g, ok),
        RaceOutcome::Completed(_)
    ));
    if pool_on {
        assert!(
            prospect_pool::threads() - threads_before <= CAP,
            "(d) no thread lost to the panic"
        );
    }
    prospect_pool::set_enabled(false);
}

#[test]
fn prospect_pool_w4_spawn_arm() {
    probe(false);
}

#[test]
fn prospect_pool_w4_pool_arm() {
    probe(true);
}
