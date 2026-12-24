//! PROSPECT APPARATUS (non-production, never merges): 2026-12-21 assay of a
//! persistent worker pool for the MCP timeout race. See
//! `prospect/2026-12-21-mcp-worker-pool/PREREGISTRATION.md`.
//!
//! Arms: S = default limits, spawn per call (incumbent); P = default limits,
//! pool (`prospect_pool`); I = `QueryLimitsConfig::disabled()`, inline.
//! `PROSPECT_W` = w1 | w2 | w3. Prints one TSV line per block and a summary.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::cast_precision_loss)]

use aletheiadb::AletheiaDB;
use aletheiadb::api::transaction::WriteRequestOptions;
use aletheiadb::mcp::{AletheiaMcpServer, QueryLimitsConfig, prospect_pool};
use aletheiadb::prelude::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const ARMS: [&str; 3] = ["S", "P", "I"];

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

#[cfg(unix)]
fn cpu_us() -> u64 {
    // SAFETY: getrusage writes into a zeroed, correctly sized struct.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut ru) };
    let tv = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

/// CPU time is a secondary measure; off Unix it reads 0 (wall time is the line).
#[cfg(not(unix))]
fn cpu_us() -> u64 {
    0
}

fn build(db: &AletheiaDB) -> (Vec<u64>, String) {
    // Bolt's bolt_mcp_read_overhead_workload fixture: 800 nodes, 4 extra versions.
    let mut ids = Vec::new();
    for i in 0..800 {
        let props = PropertyMapBuilder::new()
            .insert("name", format!("Person{i}"))
            .insert("age", (i % 80) as i64)
            .insert("category", format!("cat_{}", i % 10))
            .build();
        ids.push(db.create_node("Person", props).unwrap());
    }
    for &id in &ids {
        for v in 0..4 {
            let props = PropertyMapBuilder::new()
                .insert("age", v as i64)
                .insert("visits", (v * 3) as i64)
                .build();
            db.update_node_with_options(id, props, WriteRequestOptions::default())
                .unwrap();
        }
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros();
    (ids.iter().map(|id| id.as_u64()).collect(), now.to_string())
}

fn call(server: &AletheiaMcpServer, w: &str, ids: &[u64], vt: &str, i: usize) -> usize {
    let (tool, args): (&str, Value) = if w == "w2" {
        let k = (i * 7) % ids.len();
        (
            "query",
            json!({"language": "cypher",
                   "query": format!("MATCH (n:Person {{name: 'Person{k}'}}) RETURN n.age")}),
        )
    } else {
        (
            "get_node_at_time",
            json!({"node_id": ids[i % ids.len()], "valid_time": vt}),
        )
    };
    let out = server.dispatch_tool_json(tool, args);
    assert!(!out.contains("\"error\""), "tool error: {out}");
    out.len()
}

fn pct(v: &mut [u64], p: f64) -> u64 {
    v.sort_unstable();
    v[((v.len() as f64 - 1.0) * p).round() as usize]
}

fn main() {
    let w = std::env::var("PROSPECT_W").unwrap_or_else(|_| "w1".into());
    let proc_id = env_usize("PROSPECT_PROC", 0);
    let rounds = env_usize("PROSPECT_ROUNDS", if w == "w3" { 5 } else { 20 });
    let block = env_usize("PROSPECT_BLOCK", if w == "w2" { 200 } else { 1_000 });
    let db = Arc::new(AletheiaDB::new().unwrap());
    let (ids, vt) = build(&db);
    let limited = AletheiaMcpServer::new(Arc::clone(&db));
    let inline = AletheiaMcpServer::new(db).with_query_limits(QueryLimitsConfig::disabled());
    let server = |arm: &str| {
        prospect_pool::set_enabled(arm == "P");
        if arm == "I" {
            inline.clone()
        } else {
            limited.clone()
        }
    };
    let mut sink = 0usize;
    let mut all: [Vec<u64>; 3] = Default::default();
    let mut cpu: [u64; 3] = [0; 3];
    let mut thr: [Vec<f64>; 3] = Default::default();
    for round in 0..=rounds {
        for k in 0..3 {
            let a = (k + round) % 3;
            let s = server(ARMS[a]);
            if w == "w3" {
                let per = 2_000;
                let t0 = Instant::now();
                std::thread::scope(|sc| {
                    for t in 0..4 {
                        let (s, ids, vt) = (&s, &ids, &vt);
                        sc.spawn(move || {
                            let mut n = 0;
                            for i in 0..per {
                                n += call(s, "w1", ids, vt, t * per + i);
                            }
                            n
                        });
                    }
                });
                let secs = t0.elapsed().as_secs_f64();
                let tput = (4 * per) as f64 / secs;
                println!("block\t{w}\t{proc_id}\t{round}\t{}\t{tput:.0}", ARMS[a]);
                if round > 0 {
                    thr[a].push(tput);
                }
                continue;
            }
            let mut lat = Vec::with_capacity(block);
            let c0 = cpu_us();
            for i in 0..block {
                let t0 = Instant::now();
                sink += call(&s, &w, &ids, &vt, round * block + i);
                lat.push(t0.elapsed().as_nanos() as u64);
            }
            let dc = cpu_us() - c0;
            let med = pct(&mut lat.clone(), 0.5);
            println!(
                "block\t{w}\t{proc_id}\t{round}\t{}\t{med}\t{}\t{:.2}",
                ARMS[a],
                pct(&mut lat.clone(), 0.99),
                dc as f64 / block as f64
            );
            if round > 0 {
                all[a].extend(lat);
                cpu[a] += dc;
            }
        }
    }
    prospect_pool::set_enabled(false);
    for a in 0..3 {
        if w == "w3" {
            let mut v = thr[a].clone();
            v.sort_by(f64::total_cmp);
            println!(
                "summary\t{w}\t{proc_id}\t{}\tmedian_tput\t{:.0}",
                ARMS[a],
                v[v.len() / 2]
            );
        } else {
            let n = all[a].len();
            println!(
                "summary\t{w}\t{proc_id}\t{}\tmedian_ns\t{}\tp90_ns\t{}\tp99_ns\t{}\tcpu_us_per_call\t{:.2}\tcalls\t{n}",
                ARMS[a],
                pct(&mut all[a], 0.5),
                pct(&mut all[a], 0.9),
                pct(&mut all[a], 0.99),
                cpu[a] as f64 / n as f64
            );
        }
    }
    println!("pool_threads\t{}\tsink\t{sink}", prospect_pool::threads());
}
