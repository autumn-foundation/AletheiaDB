//! AQL front-end workload: lex, parse, convert and plan (Issue #4046).
//!
//! Every AQL statement pays this cost before it reads any data. No plan is
//! cached, so on a point lookup it is most of the work.
//!
//! ```text
//! cargo build --profile bench --example bolt_aql_front_end_workload
//! B=target/release/examples/bolt_aql_front_end_workload
//! # Print every plan. Compare two builds to prove that plans did not change.
//! BOLT_MODE=dump $B > plans.txt
//! # Instructions for one statement class (see CLASSES), or for the whole mix.
//! BOLT_CLASS=point valgrind --tool=callgrind --toggle-collect='*measured_front_end*' $B
//! # The same statements run end to end against a small graph.
//! BOLT_CLASS=point valgrind --tool=callgrind --toggle-collect='*measured_execute*' $B
//! ```
//!
//! Recorded callgrind `Ir` per statement, trunk `363b698` against the change
//! that made the planner rules return without copying a plan they do not
//! change, and the lexer match keywords without a heap allocation. The `dump`
//! output of both builds is identical.
//!
//! | Class | Front end | End to end |
//! |-------|----------:|-----------:|
//! | `point` | 18,156 → 13,181 (-27.4%) | 22,507 → 17,628 (-21.7%) |
//! | `one_hop` | 26,568 → 19,410 (-26.9%) | 37,718 → 31,363 (-16.8%) |
//! | `asof_one_hop` | 28,658 → 23,864 (-16.7%) | not run |
//! | `two_hop` | 34,829 → 26,025 (-25.3%) | 56,279 → 48,482 (-13.9%) |
//! | `filter_limit` | 34,554 → 22,495 (-34.9%) | 54,892 → 43,360 (-21.0%) |
//! | `filter_sort` | 62,430 → 42,649 (-31.7%) | 144,605 → 122,053 (-15.6%) |

use std::hint::black_box;
use std::sync::Arc;

use aletheiadb::AletheiaDB;
use aletheiadb::PropertyMapBuilder;
use aletheiadb::query::parse_query;
use aletheiadb::query::planner::{QueryPlanner, Statistics};
use aletheiadb::storage::CurrentStorage;

type AnyError = Box<dyn std::error::Error>;

const ITERATIONS: usize = 200;

/// The class whose plan holds the current time. The small graph has no facts
/// at its `AS OF` time, so only the front end runs it.
const ASOF: &str = "asof_one_hop";

/// Statement classes. `{id}` is replaced.
const CLASSES: [(&str, &str); 6] = [
    ("point", "MATCH (n {id: {id}}) RETURN n.name"),
    (
        "one_hop",
        "MATCH (n {id: {id}})-[:KNOWS]->(f) RETURN f.name",
    ),
    (
        ASOF,
        "AS OF '1577923200000000' MATCH (n {id: {id}})-[:KNOWS]->(f) RETURN f.name",
    ),
    (
        "two_hop",
        "MATCH (n {id: {id}})-[:KNOWS]->(m)-[:KNOWS]->(f) RETURN f.name",
    ),
    (
        "filter_limit",
        "MATCH (n:Person) WHERE n.age = {id} RETURN n.name LIMIT 10",
    ),
    (
        "filter_sort",
        "MATCH (n:Person) WHERE n.age > {id} AND n.city = 'Oslo' RETURN n.name ORDER BY n.age DESC LIMIT 5",
    ),
];

/// More shapes, for `BOLT_MODE=dump` only.
const DUMP_ONLY: [&str; 18] = [
    "match (n:Person) return n",
    "MATCH (n:Person) WHERE n.age = 1 AND n.city = 'x' RETURN n",
    "MATCH (n:Person) WHERE n.age > 1 AND n.age < 9 AND n.city = 'x' RETURN n",
    "MATCH (n:Person) WHERE NOT n.age = 1 OR n.city IN ['a', 'b'] RETURN n",
    "MATCH (n:Person {name: 'Ann'}) RETURN n.name, n.age SKIP 3 LIMIT 4",
    "MATCH (n:Person {name: 'Ann', age: 3}) WHERE n.city = 'x' RETURN n",
    "MATCH (n:Person) RETURN DISTINCT n.city ORDER BY n.city, n.age DESC",
    "MATCH (n:Person) RETURN COUNT(*)",
    "MATCH (n:Person) WHERE n.name STARTS WITH 'A' RETURN n LIMIT 1",
    "MATCH (n:Person) WHERE n.name IS NOT NULL RETURN n",
    "MATCH (a:Person)-[:KNOWS*1..3]->(b:Person) WHERE b.age = 4 RETURN b LIMIT 7",
    "MATCH (a)<-[:KNOWS]-(b) RETURN b",
    "AS OF 1577923200000000, 1577923200000000 MATCH (n:Person) WHERE n.age = 1 RETURN n",
    "AS OF 1577923200000000, 1577923200000000 MATCH (n:Person {age: 1})-[:KNOWS]->(m) RETURN m",
    "MATCH (n {id: 1}) RETURN n -- comment",
    "MATCH (n:Unicodé) RETURN n",
    "MATCH (n:Person) WHERE n.age = -4 AND n.score >= 1.5e3 RETURN n",
    "USE ALL NAMESPACES MATCH (n:Person) RETURN n",
];

fn statement(template: &str, i: usize) -> String {
    template.replace("{id}", &(i % 50).to_string())
}

fn planner() -> QueryPlanner {
    QueryPlanner::new(
        Arc::new(Statistics::default()),
        Arc::new(CurrentStorage::new()),
    )
}

fn dump() {
    let planner = planner();
    let fixed = CLASSES
        .iter()
        .filter(|(name, _)| *name != ASOF)
        .map(|(_, template)| statement(template, 7));
    for text in fixed.chain(DUMP_ONLY.iter().map(|s| (*s).to_string())) {
        println!("{text}");
        match parse_query(&text).and_then(|query| planner.plan(query)) {
            Ok(plan) => println!("{plan:#?}\n"),
            Err(e) => println!("ERR {e}\n"),
        }
    }
}

/// What `execute_query` does before the executor runs.
#[inline(never)]
fn measured_front_end(
    stats: &Arc<Statistics>,
    storage: &Arc<CurrentStorage>,
    statements: &[String],
) -> Result<(), AnyError> {
    for text in statements {
        let query = parse_query(text)?;
        let planner = QueryPlanner::new(Arc::clone(stats), Arc::clone(storage));
        black_box(planner.plan(query)?);
    }
    Ok(())
}

#[inline(never)]
fn measured_execute(db: &AletheiaDB, statements: &[String]) -> Result<usize, AnyError> {
    let mut rows = 0;
    for text in statements {
        for row in db.execute_aql(text)? {
            black_box(row?);
            rows += 1;
        }
    }
    Ok(rows)
}

fn small_graph() -> Result<AletheiaDB, AnyError> {
    let db = AletheiaDB::new()?;
    let mut ids = Vec::new();
    for i in 0..50_i64 {
        let props = PropertyMapBuilder::new()
            .insert("name", format!("N{i}"))
            .insert("age", i)
            .insert("city", if i % 2 == 0 { "Oslo" } else { "Rome" })
            .build();
        ids.push(db.create_node("Person", props)?);
    }
    for (i, source) in ids.iter().enumerate() {
        for step in [1, 7] {
            let target = ids[(i + step) % ids.len()];
            db.create_edge(*source, target, "KNOWS", PropertyMapBuilder::new().build())?;
        }
    }
    Ok(db)
}

fn main() -> Result<(), AnyError> {
    if std::env::var("BOLT_MODE").is_ok_and(|mode| mode == "dump") {
        dump();
        return Ok(());
    }
    let class = std::env::var("BOLT_CLASS").ok();
    let statements: Vec<String> = CLASSES
        .iter()
        .filter(|(name, _)| class.as_deref().is_none_or(|class| class == *name))
        .flat_map(|(_, template)| (0..ITERATIONS).map(move |i| statement(template, i)))
        .collect();
    if statements.is_empty() {
        return Err("BOLT_CLASS names no statement class".into());
    }

    let stats = Arc::new(Statistics::default());
    let storage = Arc::new(CurrentStorage::new());
    measured_front_end(&stats, &storage, &statements)?;

    let current: Vec<String> = statements
        .iter()
        .filter(|text| !text.starts_with("AS OF"))
        .cloned()
        .collect();
    let db = small_graph()?;
    let rows = measured_execute(&db, &current)?;
    println!("statements={} rows={rows}", statements.len());
    Ok(())
}
