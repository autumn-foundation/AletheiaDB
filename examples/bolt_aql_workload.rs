//! Deterministic AQL query workload for instruction-count profiling.
//!
//! No benchmark in this repository exercises `AletheiaDB::execute_aql`'s full
//! string-in path (parse -> `QueryPlanner::plan` -> `QueryExecutor::execute`).
//! `bolt_cypher_workload.rs` profiles the sibling `execute_cypher` path, but
//! that routes through a *different* stack: the `cypher`-feature-gated
//! `src/cypher/multi_pattern.rs` evaluator. AQL is always available (no
//! feature flag) and is the `query` MCP tool's default/fallback language
//! (`language: "aql"`), going through `crate::query::parse_query` and the
//! cost-based `src/query/planner` + `src/query/executor` -- entirely
//! separate code, never exercised by the Cypher workload. `execute_aql`
//! re-parses its input and builds a fresh `QueryPlanner`/`QueryExecutor` on
//! every call (`src/db/query.rs`), exactly the shape an LLM caller or the
//! MCP `query` tool uses: no prepared-statement cache, no held plan handle.
//!
//! This is a plain binary, not a criterion benchmark: criterion's
//! iteration/warmup loop is prohibitively slow stacked under valgrind's own
//! 20-50x slowdown. Running one fixed, deterministic pass keeps instruction
//! counts reproducible run to run and keeps the profiling session tractable
//! (see `bolt_workload.rs`, `bolt_cypher_workload.rs` for the same pattern).
//!
//! ```text
//! cargo build --profile bench --example bolt_aql_workload
//! valgrind --tool=callgrind --callgrind-out-file=/tmp/callgrind.out \
//!     target/release/examples/bolt_aql_workload
//! callgrind_annotate /tmp/callgrind.out | less
//!
//! valgrind --tool=dhat --dhat-out-file=/tmp/dhat.out \
//!     target/release/examples/bolt_aql_workload
//! ```
//!
//! Env vars: `BOLT_NODES` (default 2000), `BOLT_OUT_DEGREE` (default 6),
//! `BOLT_QUERY_ITERS` (default 4000).
//!
//! Recorded callgrind `Ir` (`BOLT_QUERY_ITERS=1000`, other defaults):
//!
//! | Revision | Total Ir | Query phase Ir (total minus `BOLT_QUERY_ITERS=0`) |
//! |----------|---------:|---------:|
//! | baseline (trunk `5db0b74`) | 22,079,843,691 | 21,652,071,532 |
//! | `FilterIterator` resolves `WHERE` keys once per query | 19,207,882,992 (-13.0%) | 18,780,110,833 (-13.3%) |
//!
//! At the baseline, `StringInterner::get_id`'s `DashMap<Arc<str>, _>` lookup
//! (SipHash of the key, shard lock, probe) is 17.5% of all `Ir`: every
//! `FilterIterator` row resolved `WHERE` keys through `PropertyMap::get(&str)`.
//! `FilterIterator` now resolves them once, in `ResolvedKeys`.
//!
//! Re-baseline (2026-12-12, trunk `05e75f2`, `BOLT_QUERY_ITERS=200`,
//! callgrind): total Ir 4,234,086,711; setup only (`BOLT_QUERY_ITERS=0`)
//! 431,979,882; query phase 3,802,106,829. `TraversalIterator::next` is
//! 2,691.2M inclusive (63.6% of all Ir): every `Person` is expanded because
//! the `n.age` conjunct runs after the hop (Issue #3977). Of that,
//! `TraversalIterator::get_neighbors` is 1,028.7M for 400,000 expansions
//! (~2,570 Ir each for 6 edges), and 252.9M of it (6.0% of all Ir) is
//! `RawVec::reserve` growing the fresh `Vec` that each call `collect`s from a
//! `filter_map` (size hint 0, so 0 -> 4 -> 8). DHAT (`BOLT_QUERY_ITERS=200`):
//! 319,372,635 bytes in 3,750,052 blocks.
//! After `TraversalIterator` reuses one neighbor buffer across expansions:
//! total Ir 3,895,222,728 (-8.0%); setup 431,713,102; query phase
//! 3,463,509,626 (-8.9%); `TraversalIterator::next` 2,357.2M inclusive
//! (-12.4%). DHAT: 240,936,271 bytes (-24.6%) in 2,949,693 blocks (-21.3%).
//! After the converter puts the `n.age` condition before the hop (Issue #3977;
//! trunk `363b698`, `BOLT_QUERY_ITERS=200`): total Ir 3,275,752,950 ->
//! 640,199,202 (-80.5%). The statement now returns the friends of the people
//! of that age, so its rows are different from those of the runs above.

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

    let db = AletheiaDB::new().expect("create ephemeral db");

    // --- Write phase: a social-graph-shaped dataset (mirrors bolt_workload.rs
    // and bolt_cypher_workload.rs, so the three profiles are comparable). ---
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
    // never a held/prepared statement. Same pattern shape as
    // bolt_cypher_workload.rs (single-hop MATCH + WHERE + ORDER BY + LIMIT),
    // executed through `execute_aql` instead of `execute_cypher`. ---
    let mut sink: u64 = 0;
    for i in 0..query_iters {
        let age = (i % 80) as i64;
        let query = format!(
            "MATCH (n:Person)-[:KNOWS]->(f:Person) WHERE n.age = {age} RETURN f.name, f.age \
             ORDER BY f.age DESC LIMIT 10"
        );
        let results = db
            .execute_aql(&query)
            .and_then(|r| r.collect_all())
            .expect("execute_aql");
        sink = sink.wrapping_add(results.len() as u64);
    }

    println!(
        "sink={sink} nodes={node_count} edges={} query_iters={query_iters}",
        node_count * out_degree
    );
}
