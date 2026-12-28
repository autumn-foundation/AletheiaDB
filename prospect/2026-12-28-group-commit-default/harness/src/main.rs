//! NON-PRODUCTION assay apparatus for the group commit default. Never merges.
//!
//! cell <arm> <writers> <seconds> <latency-file> [rate]   one measured cell, prints a TSV row
//! acks <arm> <writers> <dir>                             commit forever, print each acked key
//! idle <arm> <databases> <seconds>                       CPU share of idle open databases
//! keys <dir>                                             reopen and print every key found
use aletheiadb::api::WriteOps;
use aletheiadb::config::{WalConfigBuilder, durable_config_for_data_dir};
use aletheiadb::storage::wal::DurabilityMode;
use aletheiadb::{AletheiaDB, PropertyMapBuilder};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn mode(arm: &str) -> DurabilityMode {
    let gc = |d, b| DurabilityMode::group_commit_validated(d, b).unwrap();
    match arm {
        "A" => gc(10, 200),
        "E" => gc(10, 1),
        "B" => gc(1, 200),
        "S" => DurabilityMode::Synchronous,
        "ASYNC" => DurabilityMode::Async { flush_interval_ms: 100 },
        _ => panic!("unknown arm {arm}"),
    }
}

/// The shipped config with only the durability mode replaced.
fn open(dir: &Path, arm: &str) -> AletheiaDB {
    let mut config = durable_config_for_data_dir(dir);
    config.wal = WalConfigBuilder::new()
        .wal_dir(dir.join("wal"))
        .durability_mode(mode(arm))
        .build();
    AletheiaDB::with_unified_config(config).expect("open")
}

fn commit(db: &AletheiaDB, thread: usize, i: usize) {
    let props = PropertyMapBuilder::new()
        .insert("thread", thread as i64)
        .insert("i", i as i64)
        .build();
    db.write(|tx| tx.create_node("Assay", props)).expect("commit");
}

/// Count of WAL fsyncs, exported by the preloaded shim.
fn fsyncs() -> u64 {
    // SAFETY: the symbol is looked up by a NUL-terminated name, and the shim
    // defines it as `uint64_t prospect_wal_syncs(void)`.
    unsafe {
        let sym = libc::dlsym(libc::RTLD_DEFAULT, c"prospect_wal_syncs".as_ptr());
        assert!(!sym.is_null(), "run with LD_PRELOAD=shim.so");
        std::mem::transmute::<*mut libc::c_void, extern "C" fn() -> u64>(sym)()
    }
}

fn cpu_seconds() -> f64 {
    // SAFETY: getrusage fills the zeroed struct it is given.
    unsafe {
        let mut u: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut u);
        let t = |v: libc::timeval| v.tv_sec as f64 + v.tv_usec as f64 / 1e6;
        t(u.ru_utime) + t(u.ru_stime)
    }
}

fn cell(arm: &str, writers: usize, secs: f64, lat_file: &str, rate: Option<f64>) {
    let dir = tempfile_dir();
    let db = Arc::new(open(&dir, arm));
    for i in 0..5 {
        commit(&db, usize::MAX >> 1, i); // warm up: open the segment, intern the keys
    }
    let barrier = Arc::new(Barrier::new(writers + 1));
    let stop = Arc::new(AtomicBool::new(false));
    let handles: Vec<_> = (0..writers)
        .map(|t| {
            let (db, barrier, stop) = (db.clone(), barrier.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut lat = Vec::with_capacity(1 << 16);
                barrier.wait();
                let begin = Instant::now();
                let gap = rate.map(|r| Duration::from_secs_f64(writers as f64 / r));
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    // Paced load: latency counts from the scheduled time.
                    let start = gap.map_or_else(Instant::now, |g| {
                        let due = begin + g.mul_f64(i as f64 + t as f64 / writers as f64);
                        std::thread::sleep(due.saturating_duration_since(Instant::now()));
                        due
                    });
                    commit(&db, t, i);
                    lat.push(start.elapsed().as_nanos() as u64);
                    i += 1;
                }
                lat
            })
        })
        .collect();
    let (sync0, cpu0) = (fsyncs(), cpu_seconds());
    barrier.wait();
    let start = Instant::now();
    std::thread::sleep(Duration::from_secs_f64(secs));
    stop.store(true, Ordering::Relaxed);
    let mut lat: Vec<u64> = handles.into_iter().flat_map(|h| h.join().unwrap()).collect();
    let elapsed = start.elapsed().as_secs_f64();
    let (syncs, cpu) = (fsyncs() - sync0, cpu_seconds() - cpu0);
    lat.sort_unstable();
    let bytes: Vec<u8> = lat.iter().flat_map(|v| v.to_le_bytes()).collect();
    std::fs::write(lat_file, bytes).unwrap();
    let q = |p: f64| lat[((lat.len() - 1) as f64 * p) as usize] as f64 / 1000.0;
    println!(
        "{}\t{:.3}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{}\t{:.3}",
        lat.len(), elapsed, lat.len() as f64 / elapsed, q(0.5), q(0.99), q(1.0), syncs, cpu
    );
    std::io::stdout().flush().unwrap();
    std::fs::remove_dir_all(&dir).ok();
    std::process::exit(0); // skip the shutdown persist, which is not under test
}

fn tempfile_dir() -> std::path::PathBuf {
    let root = std::env::var("PROSPECT_TMP").unwrap_or_else(|_| "/tmp".into());
    let dir = Path::new(&root).join(format!("prospect-gc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn acks(arm: &str, writers: usize, dir: &str) {
    let db = Arc::new(open(Path::new(dir), arm));
    let handles: Vec<_> = (0..writers)
        .map(|t| {
            let db = db.clone();
            std::thread::spawn(move || {
                for i in 0.. {
                    commit(&db, t, i);
                    let line = format!("{t} {i}\n");
                    // One write call per ack, so a kill cannot cut a line.
                    // SAFETY: the buffer outlives the call and the length is its own.
                    unsafe { libc::write(1, line.as_ptr().cast(), line.len()) };
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
}

fn keys(dir: &str) {
    let db = open(Path::new(dir), "S");
    let mut out = String::new();
    for node in db.get_nodes_by_label("Assay") {
        let get = |k: &str| node.properties.get(k).and_then(|v| v.as_int()).unwrap();
        out.push_str(&format!("{} {}\n", get("thread"), get("i")));
    }
    print!("{out}");
    std::io::stdout().flush().unwrap();
    std::process::exit(0);
}

fn idle(arm: &str, count: usize, secs: f64) {
    let dir = tempfile_dir();
    let dbs: Vec<_> = (0..count).map(|n| open(&dir.join(n.to_string()), arm)).collect();
    for db in &dbs {
        commit(db, 0, 0);
    }
    std::thread::sleep(Duration::from_secs(1)); // let open-time work finish
    let (cpu, start) = (cpu_seconds(), Instant::now());
    std::thread::sleep(Duration::from_secs_f64(secs));
    println!("{:.3}", 100.0 * (cpu_seconds() - cpu) / start.elapsed().as_secs_f64());
    std::io::stdout().flush().unwrap();
    std::fs::remove_dir_all(&dir).ok();
    std::process::exit(0);
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    match a[0].as_str() {
        "cell" => cell(
            &a[1],
            a[2].parse().unwrap(),
            a[3].parse().unwrap(),
            &a[4],
            a.get(5).map(|r| r.parse().unwrap()),
        ),
        "acks" => acks(&a[1], a[2].parse().unwrap(), &a[3]),
        "idle" => idle(&a[1], a[2].parse().unwrap(), a[3].parse().unwrap()),
        "keys" => keys(&a[1]),
        other => panic!("unknown mode {other}"),
    }
}
