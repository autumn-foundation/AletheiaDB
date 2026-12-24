//! Deterministic Cypher query workload for instruction-count profiling.
//!
//! No benchmark in this repository exercises `AletheiaDB::execute_cypher`'s
//! full string-in path (`benches/` has no `cypher` entry). `execute_cypher`
//! re-parses its input on every call (`src/db/query.rs` calls
//! `crate::cypher::plan_cypher(query_string)` with no prepared-statement
//! cache) -- exactly the call shape the MCP `query` tool and any AQL/Cypher
//! caller uses: an LLM agent re-issuing the same or similar statement text
//! repeatedly, never holding a parsed handle across calls.
//!
//! This is a plain binary, not a criterion benchmark: criterion's
//! iteration/warmup loop is prohibitively slow stacked under valgrind's own
//! 20-50x slowdown. Running one fixed, deterministic pass keeps instruction
//! counts reproducible run to run and keeps the profiling session tractable
//! (see `bolt_workload.rs`, `bolt_temporal_workload.rs` for the same pattern).
//!
//! ```text
//! cargo build --profile bench --features cypher --example bolt_cypher_workload
//! valgrind --tool=callgrind --callgrind-out-file=/tmp/callgrind.out \
//!     target/release/examples/bolt_cypher_workload
//! callgrind_annotate /tmp/callgrind.out | less
//!
//! valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \
//!     target/release/examples/bolt_cypher_workload
//! ```
//!
//! Env vars: `BOLT_NODES` (default 2000), `BOLT_OUT_DEGREE` (default 6),
//! `BOLT_QUERY_ITERS` (default 4000), `BOLT_FILTER` (`age` (default):
//! `WHERE n.age = <int>`; `name`: `WHERE n.name = '<string>'`).
//!
//! Baseline (2026-12-09, trunk `1cff88a`, `BOLT_QUERY_ITERS=400`, callgrind):
//! total Ir 2,208,273,826; setup only (`BOLT_QUERY_ITERS=0`) 430,250,482;
//! query phase 1,778,023,344. `MultiEval::scan_node_candidates` is 446.4M
//! inclusive, of which `sort_unstable_by_key` over every `Node` is 252.5M
//! (14.2% of the query phase). DHAT: 414,396,159 bytes in 1,108,647 blocks.
//!
//! Re-baseline (2026-12-10, trunk `24aeb3c`, after #3988, same command):
//! total Ir 1,953,906,651; setup 430,385,998; query phase 1,523,520,653.
//! `PropertyMap::get(&str)` is 313.2M inclusive (20.6% of the query phase),
//! of which the global interner's `DashMap::get` (SipHash of the key, shard
//! lock, probe) is 261.6M (17.2%): every `n.age` the pushed `WHERE`
//! conjunct reads in `MultiEval::retain_passing` (2,000 nodes per statement)
//! and every `f.name` / `f.age` in `project` / `order_rows` re-interns its
//! key. DHAT: 412,810,791 bytes in 1,108,300 blocks.
//! After resolving those keys once per statement (`ResolvedKeys` in
//! `MultiEval`): total Ir 1,693,674,001; setup 430,271,378; query phase
//! 1,263,402,623 (-17.1%). DHAT: 412,849,547 bytes in 1,109,496 blocks.
//!
//! Re-baseline (2026-12-11, trunk `18cd506`, after #4000, same command):
//! total Ir 1,691,238,090; setup 430,122,805; query phase 1,261,115,285.
//! `MultiEval::eval_predicate` is 433.5M inclusive (34.4% of the query
//! phase) for 800,000 calls -- ~540 Ir to test `n.age = <lit>` on one node.
//! Each call builds two OWNED operands: `eval_operand` clones the node's
//! stored `PropertyValue` out of its map and re-converts the literal, then
//! drops both (`drop_glue::<PropertyValue>` 52.8M, 1.6M calls).
//! DHAT: 412,839,839 bytes in 1,109,495 blocks.
//! After borrowing stored operands (`MultiEval::eval_operand` returns a
//! `Cow`): total Ir 1,624,698,680 (-3.9%); setup 430,153,059;
//! `execute_cypher` inclusive 1,219,178,938 -> 1,149,738,924 (-5.7%);
//! `eval_predicate` 433.5M -> 345.5M (-20.3%). DHAT: 414,479,827 bytes in
//! 1,110,250 blocks (flat).
//!
//! Re-baseline (2026-12-14, trunk `fa9e3d7`, same command):
//! total Ir 1,582,547,656; setup 404,145,633; `execute_cypher` inclusive
//! 1,145,999,705. `MultiEval::project` is 145.9M inclusive (12.7% of
//! `execute_cypher`) for 60,000 calls: every statement projects all ~150
//! matched rows into `QueryRow`s (formatting each `f.name` / `f.age` column
//! name, cloning each value) and then `LIMIT 10` drops 140 of them -- only
//! 4,000 rows reach the caller. DHAT: 410,422,423 bytes in 1,068,242 blocks.
//! After sorting, skipping and limiting the bindings first and projecting
//! only the returned rows: total Ir 1,324,371,323 (-16.3%); `execute_cypher`
//! inclusive 890,219,824 (-22.3%); `order_rows` 145.8M -> 80.0M (it sorts
//! bindings, not binding + row pairs); `project` runs 4,000 times. DHAT:
//! 337,761,047 bytes (-17.7%) in 901,449 blocks (-15.6%).
//!
//! Re-baseline (2026-12-22, trunk `56c4939`, same command):
//! total Ir 1,257,331,926; `execute_cypher` inclusive 832,278,278, of which
//! `MultiEval::match_env` is 706,692,006 (84.9%). It tests `n.age = <lit>` on
//! each of the 2,000 nodes a statement scans (800,000 calls). For each node it
//! clones the `Node` into the candidate list, moves it into a probe binding,
//! converts the literal again and drops the clone; 98.75% of the nodes fail
//! the test. DHAT: 315,533,291 bytes in 796,141 blocks.
//! With `BOLT_FILTER=name`: total Ir 1,161,516,142; `execute_cypher`
//! 746,311,918; `match_env` 718,335,169 (96.3%). The literal is an `Arc<str>`
//! here, so each node also costs a heap block: DHAT 283,359,681 bytes in
//! 1,253,352 blocks.
//! After testing the pushed conjuncts on the stored node during the scan and
//! converting each literal once per statement: `age` total Ir 1,163,829,011
//! (-7.4%), `execute_cypher` 747,540,774 (-10.2%), DHAT 138,095,683 bytes
//! (-56.2%) in 793,451 blocks. `name` total Ir 928,493,826 (-20.1%),
//! `execute_cypher` 514,001,264 (-31.1%), DHAT 84,078,557 bytes (-70.3%) in
//! 450,153 blocks (-64.1%).

use aletheiadb::AletheiaDB;
use aletheiadb::core::property::PropertyMapBuilder;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn main() {
    let node_count = env_usize("BOLT_NODES", 2_000);
    let out_degree = env_usize("BOLT_OUT_DEGREE", 6);
    let query_iters = env_usize("BOLT_QUERY_ITERS", 4_000);

    let by_name = match std::env::var("BOLT_FILTER").as_deref() {
        Ok("name") => true,
        Ok("age") | Err(_) => false,
        Ok(other) => panic!("unknown BOLT_FILTER '{other}', expected 'age' or 'name'"),
    };

    let db = AletheiaDB::new().expect("create ephemeral db");

    // --- Write phase: a social-graph-shaped dataset (mirrors bolt_workload.rs) ---
    let mut node_ids = Vec::with_capacity(node_count);
    for i in 0..node_count {
        let category = format!("cat_{}", i % 10);
        let props = PropertyMapBuilder::new()
            .insert("name", format!("Person{i}"))
            .insert("age", (i % 80) as i64)
            .insert("category", category.as_str())
            .build();
        node_ids.push(db.create_node("Person", props).expect("create_node"));
    }

    for i in 0..node_count {
        for j in 0..out_degree {
            let target = node_ids[(i + j + 1) % node_count];
            let props = PropertyMapBuilder::new()
                .insert("weight", (i + j) as i64)
                .build();
            db.create_edge(node_ids[i], target, "KNOWS", props)
                .expect("create_edge");
        }
    }

    // --- Query phase: the same statement *text* re-issued repeatedly with a
    // varying literal, as an LLM caller re-typing a query template would --
    // never a held/prepared statement. Mixes a simple property-filtered
    // single-hop MATCH with a 2-hop pattern + WHERE + ORDER BY + LIMIT, the
    // shapes documented in CLAUDE.md's `query` tool guide. ---
    let mut sink: u64 = 0;
    for i in 0..query_iters {
        let filter = if by_name {
            format!("n.name = 'Person{}'", i % node_count)
        } else {
            format!("n.age = {}", i % 80)
        };
        let query = format!(
            "MATCH (n:Person)-[:KNOWS]->(f:Person) WHERE {filter} RETURN f.name, f.age \
             ORDER BY f.age DESC LIMIT 10"
        );
        let results = db
            .execute_cypher(&query)
            .and_then(|r| r.collect_all())
            .expect("execute_cypher");
        sink = sink.wrapping_add(results.len() as u64);
    }

    println!(
        "sink={sink} nodes={node_count} edges={} query_iters={query_iters}",
        node_count * out_degree
    );
}
