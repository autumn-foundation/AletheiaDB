//! Ledger harness: AQL patterns whose `WHERE` names a node that is not the
//! first one of the pattern, on a production-shaped fixture.
//!
//! "Who works at X?" reads naturally as
//! `MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE c.name = 'X' RETURN p.name`.
//! The selective condition is on the last node, and the pattern starts at a
//! label with many nodes. Each statement goes through the public
//! [`AletheiaDB::execute_aql`] entry point (the default language of the MCP
//! `query` tool).
//!
//! The fixture is skewed on purpose:
//!
//! - 95% `Person`, 5% `Company`. `Person.email` and `Company.name` are unique
//!   and have an equality index; `Company.sector` (12 values, 20% null) has one
//!   too; `Person.status` has none;
//! - employers are skewed: a few companies employ a large part of the people,
//!   and most employ a few. 10% of the people have no employer, 10% have two;
//! - `KNOWS` follows a power law (hubs and leaves), with self-loops and
//!   parallel edges;
//! - version skew: every 50th person has 40 versions, the rest 1 to 6;
//! - deletions with their edges left behind (every 97th node), valid-time
//!   retractions (every 89th), and a second namespace (every 11th node).
//!
//! Modes (`LEDGER_MODE`):
//!
//! - `run` (default): `LEDGER_QUERY_ITERS` rounds of the six workload
//!   statements inside `run_queries`, the function to profile with
//!   `--toggle-collect`.
//! - `verify`: compares every workload statement with an oracle that walks the
//!   edges through the Rust API and prints the mismatch count.
//! - `dump`: prints a digest of the sorted rows of the workload and of
//!   edge-case statements (missing name, null, `IN`, numbers, several hops,
//!   every direction, depth ranges, self-loops, conditions on both ends,
//!   `ORDER BY ... LIMIT`, `COUNT`, `AS OF`) under three namespace scopes. Two
//!   builds that print the same digest returned the same rows.
//! - `explain` (needs `--features cypher`): `EXPLAIN` and `PROFILE` of the
//!   workload patterns through the shared planner. `RETURN` names the last node
//!   there, because Cypher plans other patterns with its own matcher.
//!
//! `LEDGER_LANG=cypher` (needs `--features cypher`) sends the same statements to
//! [`AletheiaDB::execute_cypher`]. All workload statements name two variables or
//! more, so Cypher answers them with its own matcher
//! (`src/cypher/multi_pattern.rs`), not with the plans above. That matcher
//! refuses some statements of `dump` (depth ranges, `AS OF`, one namespace): the
//! digest then holds the refusal.
//!
//! ```text
//! cargo build --profile bench --features cypher --example ledger_pattern_end_workload
//! LEDGER_MODE=verify target/release/examples/ledger_pattern_end_workload
//! taskset -c 0 valgrind --tool=callgrind --toggle-collect='*run_queries*' \
//!     --callgrind-out-file=/tmp/ledger.cg \
//!     target/release/examples/ledger_pattern_end_workload
//! ```
//!
//! Env vars: `LEDGER_NODES` (default 5000), `LEDGER_QUERY_ITERS` (default 20),
//! `LEDGER_ONLY` (`0`..`5` runs one statement; `6` to `8`, outside the mix, are
//! the worst cases: the largest employer, the most common sector, and a walk that
//! gives up).
//! Baselines and results: `docs/performance/ledger/pattern-end.md` (AQL) and
//! `docs/performance/ledger/cypher-pattern-end.md` (Cypher).

use std::collections::BTreeSet;

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::namespace::{Namespace, NamespaceScope};
use aletheiadb::core::temporal::time;
use aletheiadb::prelude::*;
use aletheiadb::query::QueryRow;
use aletheiadb::query::executor::EntityResult;

const AGENT_NS: &str = "agent_a";
/// Statements of the workload mix. Later indexes run only with `LEDGER_ONLY`.
const MIX: usize = 6;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn is_company(i: usize) -> bool {
    i.is_multiple_of(20)
}

fn is_gone(i: usize) -> bool {
    i.is_multiple_of(97) || i.is_multiple_of(89)
}

/// Skewed sector: `sector0` has the most companies.
fn sector_of(i: usize) -> Option<String> {
    let c = i / 20;
    if c % 5 == 4 {
        return None;
    }
    let u = (c.wrapping_mul(2_654_435_761) % 10_000) as f64 / 10_000.0;
    Some(format!("sector{}", (12.0 * u * u) as usize))
}

fn status_of(i: usize, v: usize) -> &'static str {
    match (i * 7 + v * 3) % 10 {
        0..=5 => "active",
        6 | 7 => "pending",
        _ => "closed",
    }
}

struct Rng(u64);

impl Rng {
    /// A number in `0.0..1.0`.
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % 1_000_000) as f64 / 1_000_000.0
    }
}

struct Fixture {
    db: AletheiaDB,
    ids: Vec<NodeId>,
    /// After the creates and before the updates, employers and deletions.
    past: Timestamp,
    _dir: tempfile::TempDir,
}

fn build_fixture(node_count: usize) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("ledger-end-")
        .tempdir()
        .expect("tempdir");
    let wal = WalConfigBuilder::new()
        .wal_dir(dir.path().join("wal"))
        .durability_mode(DurabilityMode::Async {
            flush_interval_ms: 1_000,
        })
        .build();
    let db = AletheiaDB::with_unified_config(AletheiaDBConfig::builder().wal(wal).build())
        .expect("create db");
    db.create_namespace(AGENT_NS, None).expect("namespace");
    for (label, key) in [
        ("Person", "email"),
        ("Company", "name"),
        ("Company", "sector"),
        ("Company", "founded"),
    ] {
        db.property_index(label, key).enable().expect("index");
    }

    let mut ids = Vec::with_capacity(node_count);
    for i in 0..node_count {
        let props = if is_company(i) {
            let mut props = PropertyMapBuilder::new().insert("name", format!("C{i}"));
            if let Some(sector) = sector_of(i) {
                props = props.insert("sector", sector);
            }
            props = if i % 40 == 0 {
                props.insert("founded", (1950 + i % 70) as i64)
            } else {
                props.insert("founded", (1950 + i % 70) as f64)
            };
            props.build()
        } else {
            PropertyMapBuilder::new()
                .insert("name", format!("N{i}"))
                .insert("email", format!("u{i}@ex.org"))
                .insert("title", format!("title{}", i % 30))
                .insert("status", status_of(i, 0))
                .insert("age", (18 + i % 60) as i64)
                .build()
        };
        let label = if is_company(i) { "Company" } else { "Person" };
        let id = if i % 11 == 5 {
            db.create_node_in_namespace(label, props, AGENT_NS)
        } else {
            db.create_node(label, props)
        };
        ids.push(id.expect("create node"));
    }

    // Power-law KNOWS, and employers drawn as companies * u^4 (a few large).
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let companies = node_count.div_ceil(20);
    let mut past = time::now();
    for round in ["KNOWS", "WORKS_AT"] {
        if round == "WORKS_AT" {
            past = time::now();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        for (i, src) in ids.iter().enumerate() {
            if is_company(i) {
                continue;
            }
            let edges = match (round, i % 10) {
                ("KNOWS", _) => 4,
                (_, 1) => 0,
                (_, 2) => 2,
                _ => 1,
            };
            for _ in 0..edges {
                let u = rng.next();
                let t = if round == "KNOWS" {
                    let t = (node_count as f64 * u * u * u) as usize;
                    if is_company(t) { t + 1 } else { t }
                } else {
                    (companies as f64 * u * u * u * u) as usize * 20
                };
                let props = PropertyMapBuilder::new()
                    .insert("since", (2000 + (i + t) % 25) as i64)
                    .build();
                let Some(dst) = ids.get(t) else { continue };
                if i % 11 == 5 && t % 11 == 5 {
                    db.create_edge_in_namespace(*src, *dst, round, props, AGENT_NS)
                } else {
                    db.create_edge(*src, *dst, round, props)
                }
                .expect("create edge");
            }
        }
    }

    // Updates in rounds so version counts are skewed per node.
    for v in 1..=40 {
        for (i, id) in ids.iter().enumerate() {
            let versions = if i % 50 == 1 { 40 } else { i % 6 };
            if v > versions || is_company(i) {
                continue;
            }
            let props = PropertyMapBuilder::new()
                .insert("status", status_of(i, v))
                .insert("title", format!("title{}", (i + v) % 30))
                .build();
            db.update_node_with_valid_time(*id, props, None)
                .expect("update node");
        }
    }

    for (i, id) in ids.iter().enumerate() {
        if i.is_multiple_of(97) {
            db.delete_node_with_valid_time(*id, None)
                .expect("delete node");
        } else if i.is_multiple_of(89) {
            db.retract_node_detach(*id, time::now())
                .expect("retract node");
        }
    }

    Fixture {
        db,
        ids,
        past,
        _dir: dir,
    }
}

/// Whether `LEDGER_LANG` asks for Cypher.
fn use_cypher() -> bool {
    std::env::var("LEDGER_LANG").is_ok_and(|lang| lang == "cypher")
}

/// Run one statement in the language of `LEDGER_LANG`.
fn execute(
    db: &AletheiaDB,
    cypher: bool,
    statement: &str,
    scope: Option<&NamespaceScope>,
) -> aletheiadb::Result<Vec<QueryRow>> {
    #[cfg(feature = "cypher")]
    if cypher {
        return match scope {
            None => db.execute_cypher(statement),
            Some(scope) => db.execute_cypher_scoped(statement, scope.clone()),
        }
        .and_then(|rows| rows.collect_all());
    }
    assert!(!cypher, "LEDGER_LANG=cypher needs --features cypher");
    match scope {
        None => db.execute_aql(statement),
        Some(scope) => db.execute_aql_scoped(statement, scope.clone()),
    }
    .and_then(|rows| rows.collect_all())
}

/// A company that exists, spread over the whole size range.
fn company_at(probe: usize, node_count: usize) -> usize {
    let companies = node_count.div_ceil(20);
    let mut c = probe * 7 % companies;
    while is_gone(c * 20) {
        c = (c + 1) % companies;
    }
    c * 20
}

/// A person that exists.
fn person_at(probe: usize, node_count: usize) -> usize {
    let mut p = (probe * 37 + 3) % node_count;
    while is_gone(p) || is_company(p) {
        p = (p + 1) % node_count;
    }
    p
}

/// The workload: what a caller asks about people and employers.
///
/// 0. who works at company C;
/// 1. where person P works;
/// 2. who knows somebody at company C (two hops);
/// 3. whom person P knows;
/// 4. the first ten active people at company C, by name;
/// 5. the people who know person P, and since when;
/// 6. (outside the mix) who works at the largest employer;
/// 7. (outside the mix) who works in the most common sector;
/// 8. (outside the mix) who knows someone in that sector: too many edges for a
///    walk from the companies, so the walk gives up.
fn statements(probe: usize, node_count: usize) -> [String; 9] {
    let c = company_at(probe, node_count);
    let p = person_at(probe, node_count);
    [
        format!(
            "MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE c.name = 'C{c}' \
             RETURN p.name, p.title"
        ),
        format!(
            "MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE p.email = 'u{p}@ex.org' \
             RETURN c.name"
        ),
        format!(
            "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:WORKS_AT]->(c:Company) \
             WHERE c.name = 'C{c}' RETURN a.name, b.name"
        ),
        format!(
            "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.email = 'u{p}@ex.org' \
             RETURN b.name, b.title"
        ),
        format!(
            "MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE p.status = 'active' \
             AND c.name = 'C{c}' RETURN p.name ORDER BY p.name LIMIT 10"
        ),
        format!(
            "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE b.email = 'u{p}@ex.org' \
             RETURN a.name, r.since"
        ),
        "MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE c.name = 'C20' RETURN p.name".to_owned(),
        "MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE c.sector = 'sector0' RETURN p.name"
            .to_owned(),
        "MATCH (a:Person)-[:KNOWS]->(b:Person)-[:WORKS_AT]->(c:Company) \
         WHERE c.sector = 'sector0' RETURN a.name, b.name"
            .to_owned(),
    ]
}

/// Edge-case statements for the equivalence digest.
fn edge_statements(probe: usize, node_count: usize) -> Vec<String> {
    let c = company_at(probe, node_count);
    let c2 = company_at(probe + 3, node_count);
    let p = person_at(probe, node_count);
    let works = "MATCH (p:Person)-[:WORKS_AT]->(c:Company)";
    let mut out = statements(probe, node_count).to_vec();
    // Added after the recorded digests.
    out.truncate(8);
    let wheres = [
        "c.name = 'nobody'".to_owned(),
        "c.name = null".to_owned(),
        "c.name = 7".to_owned(),
        "c.sector IS NULL".to_owned(),
        format!("c.name IN ['C{c}', 'C{c2}', null]"),
        "c.name IN []".to_owned(),
        format!("c.name = 'C{c}' OR c.name = 'C{c2}'"),
        format!("NOT c.name = 'C{c}'"),
        format!("c.name = 'C{c}' AND c.sector = 'sector0'"),
        format!("c.sector = 'sector{}' AND p.age > 40", probe % 12),
        format!("c.founded = {}", 1950 + c % 70),
        format!("c.founded = {}.0", 1950 + c % 70),
        format!("c.name = 'C{c}' AND p.email = 'u{p}@ex.org'"),
        format!("c.name = 'C{c}' AND p.email IN ['u{p}@ex.org', 'u1@ex.org', 'u21@ex.org']"),
        // Deleted and retracted companies.
        "c.name = 'C0'".to_owned(),
        "c.name = 'C1940'".to_owned(),
        "c.name = 'C1780'".to_owned(),
    ];
    for w in wheres {
        out.push(format!("{works} WHERE {w} RETURN p"));
        out.push(format!("{works} WHERE {w} RETURN c"));
        out.push(format!("{works} WHERE {w} RETURN p, c.name"));
        out.push(format!("{works} WHERE {w} RETURN COUNT(*)"));
        out.push(format!("{works} WHERE {w} RETURN DISTINCT p"));
        out.push(format!(
            "{works} WHERE {w} RETURN p.name ORDER BY p.name DESC LIMIT 5"
        ));
    }
    let person = format!("{{email: 'u{p}@ex.org'}}");
    let company = format!("{{name: 'C{c}'}}");
    for pattern in [
        format!("(a:Person)-[:KNOWS]->(b:Person {person})"),
        format!("(a:Person)<-[:KNOWS]-(b:Person {person})"),
        format!("(a:Person)-[:KNOWS]-(b:Person {person})"),
        format!("(a)-[:KNOWS]->(b:Person {person})"),
        format!("(a)-[]->(b:Company {company})"),
        format!("(a:Company)-[:WORKS_AT]->(b:Company {company})"),
        format!("(a:Nope)-[:WORKS_AT]->(b:Company {company})"),
        format!("(a:Person)-[:NOPE]->(b:Company {company})"),
        format!("(a:Person)-[:KNOWS*1..2]->(b:Person {person})"),
        format!("(a:Person)-[:KNOWS*0..1]->(b:Person {person})"),
        format!("(a:Person)-[:KNOWS*2]->(b:Person {person})"),
        format!("(a:Person)-[:KNOWS]->(x:Person)-[:KNOWS]->(b:Person {person})"),
        format!("(a:Person)-[:KNOWS]-(x:Person)-[:KNOWS]-(b:Person {person})"),
        format!("(a:Company)<-[:WORKS_AT]-(x:Person)-[:KNOWS]->(b:Person {person})"),
        format!("(a:Person {person})-[:KNOWS]->(x)-[:WORKS_AT]->(b:Company)"),
        format!("(a:Person)-[:KNOWS]->(x:Person {person})-[:WORKS_AT]->(b:Company)"),
        format!("(a:Person)-[:KNOWS]->(x:Person {person})-[:KNOWS]->(b:Person)"),
    ] {
        out.push(format!("MATCH {pattern} RETURN a, b"));
        out.push(format!("MATCH {pattern} RETURN a"));
        out.push(format!("MATCH {pattern} WHERE a.age > 30 RETURN b"));
    }
    out
}

/// Statements 0 to 7 as sets of (first node, last node), found by walking
/// edges through the Rust API.
fn oracle(fx: &Fixture, probe: usize) -> [Vec<(u64, u64)>; 8] {
    let node_count = fx.ids.len();
    let c = fx.ids[company_at(probe, node_count)];
    let p = fx.ids[person_at(probe, node_count)];
    let db = &fx.db;
    let mut out: [Vec<(u64, u64)>; 8] = Default::default();
    let hops = |from: NodeId, label: &str| -> Vec<NodeId> {
        db.get_outgoing_edges(from)
            .into_iter()
            .map(|e| db.get_edge(e).expect("edge"))
            .filter(|e| e.has_label_str(label))
            .map(|e| e.target)
            .filter(|t| db.get_node(*t).is_ok())
            .collect()
    };
    let prop = |id: NodeId, key: &str| -> Option<String> {
        let node = db.get_node(id).ok()?;
        node.properties.get(key)?.as_str().map(str::to_owned)
    };
    let mut firsts: Vec<(String, u64, u64)> = Vec::new();
    for (i, &a) in fx.ids.iter().enumerate() {
        if is_company(i) || db.get_node(a).is_err() {
            continue;
        }
        for t in hops(a, "WORKS_AT") {
            let pair = (a.as_u64(), t.as_u64());
            if t == c {
                out[0].push(pair);
                if prop(a, "status").as_deref() == Some("active") {
                    firsts.push((format!("N{i}"), pair.0, pair.1));
                }
            }
            if a == p {
                out[1].push(pair);
            }
            if prop(t, "name").as_deref() == Some("C20") {
                out[6].push(pair);
            }
            if prop(t, "sector").as_deref() == Some("sector0") {
                out[7].push(pair);
            }
        }
        for b in hops(a, "KNOWS") {
            if a == p {
                out[3].push((a.as_u64(), b.as_u64()));
            }
            if b == p {
                out[5].push((a.as_u64(), b.as_u64()));
            }
            for t in hops(b, "WORKS_AT") {
                if t == c {
                    out[2].push((a.as_u64(), b.as_u64()));
                }
            }
        }
    }
    firsts.sort();
    out[4] = firsts.into_iter().take(10).map(|f| (f.1, f.2)).collect();
    for rows in &mut out {
        rows.sort_unstable();
    }
    out
}

/// The statements of the workload as `RETURN <first>, <last>` with whole
/// nodes, to compare with [`oracle`].
fn pair_statement(statement: &str) -> String {
    let (head, tail) = statement.split_once(" RETURN ").expect("RETURN");
    let pair = if head.contains("(a:Person)") {
        "a, b"
    } else {
        "p, c"
    };
    let order = tail.find(" ORDER BY").map_or("", |at| &tail[at..]);
    format!("{head} RETURN {pair}{order}")
}

fn verify(fx: &Fixture) {
    let cypher = use_cypher();
    let (mut checked, mut mismatched, mut rows_total) = (0, 0, 0);
    for probe in 0..12 {
        let want = oracle(fx, probe);
        for (q, want) in statements(probe, fx.ids.len()).iter().zip(&want) {
            let rows = execute(&fx.db, cypher, &pair_statement(q), None).expect("execute");
            let mut got: Vec<(u64, u64)> = rows
                .iter()
                .map(|row| {
                    let bound = row.bindings.as_deref().expect("bindings");
                    let id = |at: usize| bound[at].1.node_id().expect("node").as_u64();
                    (id(0), id(1))
                })
                .collect();
            got.sort_unstable();
            checked += 1;
            rows_total += want.len();
            if &got != want {
                mismatched += 1;
                println!("MISMATCH {q}\n  query={} oracle={}", got.len(), want.len());
            }
        }
    }
    println!("verify: queries={checked} oracle_rows={rows_total} mismatched_queries={mismatched}");
}

/// Sorted `key=value` pairs of a property map, independent of map order.
fn props_line(props: &PropertyMap) -> String {
    let kv: BTreeSet<String> = props.iter().map(|(k, v)| format!("{k:?}={v:?}")).collect();
    kv.into_iter().collect::<Vec<_>>().join(",")
}

fn entity_line(entity: &EntityResult) -> String {
    match entity {
        EntityResult::Node(n) => format!("n{} {}", n.id.as_u64(), props_line(&n.properties)),
        EntityResult::Edge(e) => format!("e{} {}", e.id.as_u64(), props_line(&e.properties)),
        other => format!("{other:?}"),
    }
}

fn row_line(r: &QueryRow) -> String {
    let bound: Vec<String> = r
        .bindings
        .iter()
        .flatten()
        .map(|(name, entity)| format!("{name}:{}", entity_line(entity)))
        .collect();
    format!("{} {bound:?} {:?}", entity_line(&r.entity), r.columns)
}

fn dump(fx: &Fixture) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    let cypher = use_cypher();
    let (mut statements_run, mut rows_total, mut errors) = (0_usize, 0_usize, 0_usize);
    let mut past_rows = 0_usize;
    let agent = Namespace::new(AGENT_NS).expect("ns");
    let scopes = [
        ("none", None),
        ("agent", Some(NamespaceScope::Single(agent))),
        ("all", Some(NamespaceScope::All)),
    ];
    let as_of = format!(" AS OF {}", fx.past.wallclock());
    for probe in 0..12 {
        for (k, q) in edge_statements(probe, fx.ids.len()).iter().enumerate() {
            for (name, scope) in &scopes {
                // Every seventh statement also at a past time.
                for past in [false, true] {
                    if past && k % 7 != 0 {
                        continue;
                    }
                    let text = if past {
                        q.replacen("MATCH", &format!("{} MATCH", as_of.trim()), 1)
                    } else {
                        q.clone()
                    };
                    let res = execute(&fx.db, cypher, &text, scope.as_ref());
                    let mut lines: Vec<String> = match res {
                        Ok(rows) => rows.iter().map(row_line).collect(),
                        Err(e) => {
                            errors += 1;
                            if errors <= 3 {
                                println!("error: {text}: {e}");
                            }
                            vec!["error".to_owned()]
                        }
                    };
                    if !q.contains("ORDER BY") {
                        lines.sort_unstable();
                    }
                    rows_total += lines.len();
                    past_rows += if past { lines.len() } else { 0 };
                    statements_run += 1;
                    (name, q, past, lines).hash(&mut h);
                }
            }
        }
    }
    println!(
        "dump: statements={statements_run} rows={rows_total} past_rows={past_rows} \
         errors={errors} digest={:016x}",
        h.finish()
    );
}

#[cfg(feature = "cypher")]
fn explain(fx: &Fixture) {
    for (k, q) in statements(3, fx.ids.len()).into_iter().enumerate() {
        // Cypher runs statements 1, 3 and 4 with its own matcher, which has no
        // plan to print: their `WHERE` names the first node.
        if matches!(k, 1 | 3 | 4) {
            continue;
        }
        let last = if q.contains("(c:Company)") { "c" } else { "b" };
        let (head, _) = q.split_once(" RETURN ").expect("RETURN");
        for prefix in ["EXPLAIN", "PROFILE"] {
            let q = format!("{prefix} {head} RETURN {last}.name");
            let rows = fx
                .db
                .execute_cypher(&q)
                .and_then(|r| r.collect_all())
                .expect("explain");
            for (_, plan) in rows.iter().filter_map(|r| r.columns.as_ref()).flatten() {
                println!("-- {q}\n{}", plan.as_str().unwrap_or_default());
            }
        }
    }
}

#[cfg(not(feature = "cypher"))]
fn explain(_fx: &Fixture) {
    println!("explain mode needs --features cypher");
}

// Not inlined, so `--toggle-collect='*run_queries*'` always finds it.
#[inline(never)]
fn run_queries(
    db: &AletheiaDB,
    node_count: usize,
    iters: usize,
    only: Option<usize>,
) -> [usize; 9] {
    let cypher = use_cypher();
    let mut rows = [0; 9];
    for i in 0..iters {
        for (k, q) in statements(i, node_count).iter().enumerate() {
            if only.map_or(k >= MIX, |o| o != k) {
                continue;
            }
            rows[k] += execute(db, cypher, q, None).expect("execute").len();
        }
    }
    rows
}

fn main() {
    let node_count = env_usize("LEDGER_NODES", 5_000);
    let iters = env_usize("LEDGER_QUERY_ITERS", 20);
    let mode = std::env::var("LEDGER_MODE").unwrap_or_else(|_| "run".to_owned());
    let fx = build_fixture(node_count);
    match mode.as_str() {
        "verify" => verify(&fx),
        "dump" => dump(&fx),
        "explain" => explain(&fx),
        _ => {
            let only = std::env::var("LEDGER_ONLY")
                .ok()
                .and_then(|s| s.parse().ok());
            let rows = run_queries(&fx.db, node_count, iters, only);
            println!("rows={rows:?} nodes={node_count} iters={iters}");
        }
    }
}
