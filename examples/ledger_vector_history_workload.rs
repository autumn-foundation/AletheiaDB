//! Ledger harness: the history of embeddings on a production-shaped fixture.
//!
//! "How did this document's meaning move?", "what did it look like last
//! quarter?", "what was close to this question back then?", "which documents
//! drifted lately?": an audit of a document store with a temporal vector
//! index. Each step goes through a public [`AletheiaDB`] method:
//! `track_drift_in`, `semantic_evolution_in`, `find_similar_as_of_in` and
//! `find_drift_in`.
//!
//! The fixture:
//!
//! - `LEDGER_NODES` `Doc` nodes with an embedding of `LEDGER_DIMS` dimensions
//!   around 12 topic centers; every 9th node has no embedding;
//! - version skew: re-embeds pick a node as `n * u^3`, so a few hub documents
//!   have hundreds of vectors and most have one;
//! - `LEDGER_COMMITS` write transactions after the load, 1 to 4 changes each:
//!   re-embeds, late first embeddings, embeddings set to `null`, new nodes,
//!   and deletions;
//! - the default `TemporalVectorConfig` (a snapshot every 10 transactions) and
//!   the default `SnapshotTierConfig` (64 recent snapshots in memory, older
//!   ones in the spill file).
//!
//! Modes (`LEDGER_MODE`):
//!
//! - `run` (default): `LEDGER_QUERY_ITERS` audit sessions inside
//!   `run_queries`, the function to profile with `--toggle-collect`.
//! - `verify`: compares `semantic_evolution_in` and `track_drift_in` with a
//!   replay of the harness's own write log, for every node and several time
//!   ranges, and prints the mismatch count.
//! - `dump`: prints a digest of every answer: both per-node reads for every
//!   node over ranges at, inside, before and after the history, plus as-of
//!   searches and drift scans. Two builds that print the same digest gave the
//!   same answers. Times are digested as snapshot numbers.
//! - `recall`: compares as-of searches with a scan of the harness's own write
//!   log. Prints recall@10, and the hits that are wrong for their time: a
//!   node with no vector then, or the score of another vector.
//!
//! `LEDGER_SET=search` replaces the audit session with as-of searches only,
//! an incident review: 5 questions, each at its own past time (`0`), and 20
//! questions about one past time (`1`). `2` is not in the mix: it asks
//! `LEDGER_REPEAT` questions about one past time, to find where a snapshot
//! has had enough searches to pay for an HNSW. `run` prints how many snapshot
//! HNSWs the searches built.
//!
//! ```text
//! cargo build --profile bench --example ledger_vector_history_workload
//! LEDGER_MODE=verify target/release/examples/ledger_vector_history_workload
//! valgrind --tool=callgrind --toggle-collect='*run_queries*' \
//!     --callgrind-out-file=/tmp/ledger.cg \
//!     target/release/examples/ledger_vector_history_workload
//! ```
//!
//! Env vars: `LEDGER_NODES` (default 2000), `LEDGER_DIMS` (default 128),
//! `LEDGER_COMMITS` (default 3000), `LEDGER_QUERY_ITERS` (default 10),
//! `LEDGER_ONLY` (`0`..`3`: run one step of the session only), `LEDGER_SET`,
//! `LEDGER_REPEAT` (default 100).
//! Baselines and results: `docs/performance/ledger/vector-history.md` and
//! `docs/performance/ledger/asof-vector-search.md`.

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::core::temporal::{TimeRange, Timestamp, time};
use aletheiadb::core::vector::cosine_similarity;
use aletheiadb::index::vector::temporal::{DriftMetric, TemporalVectorConfig};
use aletheiadb::index::vector::{DistanceMetric, HnswConfig};
use aletheiadb::prelude::*;
use std::collections::BTreeMap;
use std::sync::Arc;

const PROPERTY: &str = "embedding";
const TOPICS: u64 = 12;

/// Index of a node that has a vector from the first commit to the last, so
/// its history names every snapshot.
const WITNESS: usize = 1;

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn unit(&mut self) -> f64 {
        (self.next() % 100_000) as f64 / 100_000.0
    }
}

/// A vector near the center of `topic`.
fn embedding(rng: &mut Rng, topic: u64, dims: usize) -> Vec<f32> {
    let mut center = Rng(0x9e37_79b9_7f4a_7c15 ^ (topic + 1));
    (0..dims)
        .map(|_| (center.unit() - 0.5 + 0.4 * (rng.unit() - 0.5)) as f32)
        .collect()
}

/// One committed transaction, as the harness saw it.
struct Commit {
    before: Timestamp,
    /// The vector each touched node has after the commit.
    vectors: Vec<(NodeId, Option<Arc<[f32]>>)>,
}

struct Fixture {
    db: AletheiaDB,
    ids: Vec<NodeId>,
    log: Vec<Commit>,
    dims: usize,
    _dir: tempfile::TempDir,
}

/// A clock reading no commit shares: it is after every earlier commit and
/// before every later one.
fn between_commits() -> Timestamp {
    let tick = |from: i64| {
        loop {
            let now = time::now();
            if now.wallclock() > from {
                return now;
            }
        }
    };
    let mark = tick(time::now().wallclock());
    tick(mark.wallclock());
    mark
}

fn doc(i: usize, vector: Option<&[f32]>) -> PropertyMap {
    let props = PropertyMapBuilder::new()
        .insert("title", format!("Doc {i}"))
        .insert("team", format!("team{}", i % 7));
    match vector {
        Some(v) => props.insert_vector(PROPERTY, v),
        None => props,
    }
    .build()
}

fn build_fixture(nodes: usize, dims: usize, commits: usize) -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("ledger-vechist-")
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
    let hnsw = HnswConfig::new(dims, DistanceMetric::Cosine);
    db.enable_vector_index(PROPERTY, hnsw.clone())
        .expect("vector index");
    db.enable_temporal_vector_index(PROPERTY, TemporalVectorConfig::default_with_hnsw(hnsw))
        .expect("temporal vector index");

    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut ids: Vec<NodeId> = Vec::with_capacity(nodes);
    let mut alive: Vec<bool> = Vec::with_capacity(nodes);
    let mut log = Vec::new();

    // Bulk load, 200 documents a transaction.
    while ids.len() < nodes {
        let end = (ids.len() + 200).min(nodes);
        let before = between_commits();
        let mut vectors = Vec::new();
        let first = ids.len();
        db.write(|tx| {
            for i in first..end {
                let v =
                    (!i.is_multiple_of(9)).then(|| embedding(&mut rng, i as u64 % TOPICS, dims));
                let id = tx.create_node("Doc", doc(i, v.as_deref()))?;
                ids.push(id);
                alive.push(true);
                vectors.push((id, v.map(Arc::from)));
            }
            Ok::<_, Error>(())
        })
        .expect("load");
        log.push(Commit { before, vectors });
    }

    for c in 0..commits {
        // Touch a node at most once in a commit.
        let mut touched: BTreeMap<usize, Option<Arc<[f32]>>> = BTreeMap::new();
        for _ in 0..=(rng.next() % 4) {
            let u = rng.unit();
            let i = ((ids.len() as f64) * u * u * u) as usize;
            if alive[i] {
                // Two topics per document over its life: real drift.
                let topic = (i as u64 + (c * 2 / commits) as u64) % TOPICS;
                let vector = (!rng.next().is_multiple_of(40))
                    .then(|| Arc::from(embedding(&mut rng, topic, dims)));
                touched.insert(i, vector);
            }
        }
        let deleted = (c % 50 == 49)
            .then(|| rng.next() as usize % ids.len())
            .filter(|i| alive[*i] && *i != WITNESS);
        let created = (c % 20 == 7).then(|| embedding(&mut rng, c as u64 % TOPICS, dims));
        let before = between_commits();
        let mut vectors = Vec::new();
        db.write(|tx| {
            for (&i, v) in &touched {
                if Some(i) == deleted {
                    continue;
                }
                if v.is_none() && i == WITNESS {
                    continue;
                }
                let props = match v {
                    Some(v) => PropertyMapBuilder::new().insert_vector(PROPERTY, v),
                    None => PropertyMapBuilder::new().insert(PROPERTY, PropertyValue::Null),
                };
                tx.update_node(ids[i], props.build())?;
                vectors.push((ids[i], v.clone()));
            }
            if let Some(i) = deleted {
                tx.delete_node(ids[i])?;
                vectors.push((ids[i], None));
            }
            if let Some(v) = &created {
                let id = tx.create_node("Doc", doc(ids.len(), Some(v)))?;
                vectors.push((id, Some(Arc::from(v.as_slice()))));
            }
            Ok::<_, Error>(())
        })
        .expect("commit");
        if let Some(i) = deleted {
            alive[i] = false;
        }
        if created.is_some() {
            ids.push(vectors.last().expect("created").0);
            alive.push(true);
        }
        log.push(Commit { before, vectors });
    }

    Fixture {
        db,
        ids,
        log,
        dims,
        _dir: dir,
    }
}

impl Fixture {
    /// The clock at `num / den` of the write history.
    fn at(&self, num: usize, den: usize) -> Timestamp {
        self.log[(self.log.len() - 1) * num / den].before
    }

    fn range(&self, from: usize, to: usize, den: usize) -> TimeRange {
        TimeRange::new(self.at(from, den), self.at(to, den)).expect("range")
    }

    fn all_time() -> TimeRange {
        TimeRange::new(0.into(), i64::MAX.into()).expect("range")
    }

    /// The fixture's query vector for `probe`.
    fn question(&self, probe: usize) -> Vec<f32> {
        embedding(
            &mut Rng(probe as u64 * 7_919 + 13),
            probe as u64 % TOPICS,
            self.dims,
        )
    }
}

/// Steps in an audit session.
const STEPS: usize = 4;

// Not inlined, so `--toggle-collect='*run_queries*'` always finds it.
#[inline(never)]
fn run_queries(fx: &Fixture, iters: usize, only: Option<usize>) -> usize {
    let mut rows = 0;
    for i in 0..iters {
        let probe = i * 37 + 3;
        // Audits follow the writes: busy documents are asked about most.
        let u = (probe * 61 % 100) as f64 / 100.0;
        let node = fx.ids[((fx.ids.len() as f64) * u * u * u) as usize];
        let question = fx.question(probe);
        for step in (0..STEPS).filter(|s| only.is_none_or(|o| o == *s)) {
            rows += match step {
                // How did this document move, compared to the question?
                0 => fx
                    .db
                    .track_drift_in(PROPERTY, node, &question, Fixture::all_time())
                    .expect("track_drift_in")
                    .len(),
                // Its vectors in the last quarter of the history.
                1 => fx
                    .db
                    .semantic_evolution_in(PROPERTY, node, fx.range(3, 4, 4))
                    .expect("semantic_evolution_in")
                    .len(),
                // What was close to the question back then?
                2 => fx
                    .db
                    .find_similar_as_of_in(PROPERTY, &question, 10, fx.at(1 + probe % 9, 10))
                    .expect("find_similar_as_of_in")
                    .len(),
                // Which documents drifted lately?
                _ => fx
                    .db
                    .find_drift_in(PROPERTY, 0.3, fx.range(9, 10, 10), DriftMetric::Cosine)
                    .expect("find_drift_in")
                    .len(),
            };
        }
    }
    rows
}

/// Searches at different past times, and searches at one past time.
const REVIEW_MOMENTS: usize = 5;
const REVIEW_QUESTIONS: usize = 20;

/// The `LEDGER_SET=search` session. Not inlined, and named so that
/// `--toggle-collect='*run_queries*'` finds it too.
#[inline(never)]
fn run_queries_as_of(fx: &Fixture, iters: usize, only: Option<usize>, repeat: usize) -> usize {
    let search = |probe: usize, at: Timestamp| {
        fx.db
            .find_similar_as_of_in(PROPERTY, &fx.question(probe), 10, at)
            .expect("find_similar_as_of_in")
            .len()
    };
    let mut rows = 0;
    for i in 0..iters {
        // What did we know at each of these moments?
        if only.is_none_or(|o| o == 0) {
            for m in 0..REVIEW_MOMENTS {
                rows += search(i * 37 + m, fx.at(2 * m + 1, 2 * REVIEW_MOMENTS));
            }
        }
        // Many questions about the moment of the incident.
        if only.is_none_or(|o| o == 1) {
            for q in 0..REVIEW_QUESTIONS {
                rows += search(i * 41 + q, fx.at(3, 4));
            }
        }
        if only == Some(2) {
            for q in 0..repeat {
                rows += search(i * 43 + q, fx.at(3, 4));
            }
        }
    }
    rows
}

/// Compares as-of searches with a scan of the write log.
fn recall(fx: &Fixture) {
    const K: usize = 10;
    const MOMENTS: usize = 12;
    const QUESTIONS: usize = 8;
    let snapshots = snapshot_times(fx);
    let mut state: BTreeMap<NodeId, Arc<[f32]>> = BTreeMap::new();
    let mut applied = 0;
    let (mut found, mut wanted, mut worst, mut wrong) = (0_usize, 0_usize, K, 0_usize);
    for m in 0..MOMENTS {
        let at = fx.at(m + 1, MOMENTS);
        // The search answers from the newest snapshot at or before `at`.
        let Some(shown) = snapshots.partition_point(|t| *t <= at).checked_sub(1) else {
            continue;
        };
        let commits = fx.log.partition_point(|c| c.before < snapshots[shown]);
        for commit in &fx.log[applied..commits] {
            for (node, vector) in &commit.vectors {
                match vector {
                    Some(v) => state.insert(*node, Arc::clone(v)),
                    None => state.remove(node),
                };
            }
        }
        applied = commits;
        for q in 0..QUESTIONS {
            let question = fx.question(m * QUESTIONS + q);
            let mut truth: Vec<(NodeId, f32)> = state
                .iter()
                .map(|(node, v)| (*node, cosine_similarity(&question, v).expect("cosine")))
                .collect();
            truth.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            truth.truncate(K);
            let hits = fx
                .db
                .find_similar_as_of_in(PROPERTY, &question, K, at)
                .expect("find_similar_as_of_in");
            let got = truth
                .iter()
                .filter(|(node, _)| hits.iter().any(|(hit, _)| hit == node))
                .count();
            found += got;
            wanted += truth.len();
            worst = worst.min(got);
            wrong += hits
                .iter()
                .filter(|(node, score)| {
                    state.get(node).is_none_or(|v| {
                        (cosine_similarity(&question, v).expect("cosine") - score).abs() > 1e-4
                    })
                })
                .count();
        }
    }
    println!(
        "recall: searches={} recall@{K}={:.4} worst={worst}/{K} wrong_hits={wrong} live={} builds={}",
        MOMENTS * QUESTIONS,
        found as f64 / wanted as f64,
        state.len(),
        hnsw_builds(fx)
    );
}

/// Snapshot HNSWs built since the database was made.
fn hnsw_builds(fx: &Fixture) -> u64 {
    fx.db
        .temporal_vector_tier_stats(PROPERTY)
        .expect("temporal vector index")
        .hnsw_builds
}

/// Time ranges that start or end on, between, before and after snapshots.
fn ranges(fx: &Fixture, snapshots: &[Timestamp]) -> Vec<TimeRange> {
    let n = snapshots.len();
    let exact = |a: usize, b: usize| TimeRange::new(snapshots[a], snapshots[b]).expect("range");
    vec![
        Fixture::all_time(),
        fx.range(3, 4, 4),
        fx.range(1, 2, 4),
        fx.range(499, 500, 1_000),
        exact(0, 1),
        exact(n / 3, n / 3 + 5),
        exact(n - 2, n - 1),
        // Crosses from the spill file into the recent window.
        exact(n - 70, n - 55),
        TimeRange::new(0.into(), fx.at(0, 1)).expect("range"),
        TimeRange::new(time::now(), i64::MAX.into()).expect("range"),
    ]
}

/// The times of every snapshot.
fn snapshot_times(fx: &Fixture) -> Vec<Timestamp> {
    fx.db
        .semantic_evolution_in(PROPERTY, fx.ids[WITNESS], Fixture::all_time())
        .expect("evolution")
        .into_iter()
        .map(|(t, _)| t)
        .collect()
}

fn verify(fx: &Fixture) {
    let snapshots = snapshot_times(fx);
    // Every vector write, in order, and how many came before each commit.
    let writes: Vec<&(NodeId, Option<Arc<[f32]>>)> =
        fx.log.iter().flat_map(|commit| &commit.vectors).collect();
    let mut history: BTreeMap<NodeId, Vec<usize>> = BTreeMap::new();
    for (i, (node, _)) in writes.iter().enumerate() {
        history.entry(*node).or_default().push(i);
    }
    // The vector of `node` after the first `count` writes.
    let vector_after = |node: NodeId, count: usize| {
        let own = history.get(&node)?;
        let last = own.partition_point(|i| *i < count).checked_sub(1)?;
        writes[own[last]].1.clone()
    };
    // How many writes each snapshot shows. A snapshot that a history anchor
    // triggers is taken inside its commit, before the commit's later vectors
    // are in the index. So it shows a prefix of the commit's writes, the same
    // prefix for every node.
    let mut behind = 0_usize;
    let shown: BTreeMap<Timestamp, usize> = snapshots
        .iter()
        .map(|t| {
            let commit = fx.log.partition_point(|c| c.before < *t) - 1;
            let start: usize = fx.log[..commit].iter().map(|c| c.vectors.len()).sum();
            let vectors = &fx.log[commit].vectors;
            let instant = TimeRange::new(*t, Timestamp::from(t.wallclock() + 1)).expect("range");
            let prefix = vectors
                .iter()
                .take_while(|(node, after)| {
                    let got = fx
                        .db
                        .semantic_evolution_in(PROPERTY, *node, instant)
                        .expect("evolution");
                    got.first().map(|(_, v)| v) == after.as_ref()
                })
                .count();
            behind += usize::from(prefix < vectors.len());
            (*t, start + prefix)
        })
        .collect();
    let vector_at = |node: NodeId, t: Timestamp| vector_after(node, *shown.get(&t)?);
    let (mut checked, mut rows, mut mismatched) = (0_usize, 0_usize, 0_usize);
    let question = fx.question(5);
    for range in ranges(fx, &snapshots) {
        for &node in &fx.ids {
            let want: Vec<(Timestamp, Arc<[f32]>)> = snapshots
                .iter()
                .filter(|t| **t >= range.start() && **t <= range.end())
                .filter_map(|t| Some((*t, vector_at(node, *t)?)))
                .collect();
            let want_drift: Vec<(Timestamp, f32)> = want
                .iter()
                .map(|(t, v)| (*t, cosine_similarity(&question, v).expect("cosine")))
                .collect();
            let got = fx
                .db
                .semantic_evolution_in(PROPERTY, node, range)
                .expect("semantic_evolution_in");
            let got_drift = fx
                .db
                .track_drift_in(PROPERTY, node, &question, range)
                .expect("track_drift_in");
            checked += 2;
            rows += got.len() + got_drift.len();
            mismatched += usize::from(got != want) + usize::from(got_drift != want_drift);
        }
    }
    println!(
        "verify: queries={checked} rows={rows} mismatched_queries={mismatched} snapshots={} \
         taken_inside_a_commit={behind} nodes={}",
        snapshots.len(),
        fx.ids.len()
    );
}

fn dump(fx: &Fixture) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let snapshots = snapshot_times(fx);
    let number = |t: &Timestamp| snapshots.binary_search(t).expect("a snapshot time");
    let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<u32>>();
    let mut h = DefaultHasher::new();
    let mut rows = 0_usize;
    let question = fx.question(5);
    let missing = NodeId::new(9_999_999).expect("id");
    for range in ranges(fx, &snapshots) {
        for node in fx.ids.iter().copied().chain([missing]) {
            let evolution = fx
                .db
                .semantic_evolution_in(PROPERTY, node, range)
                .expect("semantic_evolution_in");
            let drift = fx
                .db
                .track_drift_in(PROPERTY, node, &question, range)
                .expect("track_drift_in");
            rows += evolution.len() + drift.len();
            for (t, v) in &evolution {
                (node, number(t), bits(v)).hash(&mut h);
            }
            for (t, s) in &drift {
                (node, number(t), s.to_bits()).hash(&mut h);
            }
        }
        let mut drifted = fx
            .db
            .find_drift_in(PROPERTY, 0.1, range, DriftMetric::Euclidean)
            .expect("find_drift_in");
        drifted.sort_unstable_by_key(|(node, _)| *node);
        rows += drifted.len();
        for (node, s) in drifted {
            (node, s.to_bits()).hash(&mut h);
        }
    }
    for step in 0..=20 {
        let hits = fx
            .db
            .find_similar_as_of_in(PROPERTY, &question, 25, fx.at(step, 20))
            .expect("find_similar_as_of_in");
        rows += hits.len();
        for (node, s) in hits {
            (step, node, s.to_bits()).hash(&mut h);
        }
    }
    println!(
        "dump: rows={rows} snapshots={} digest={:016x}",
        snapshots.len(),
        h.finish()
    );
}

fn main() {
    let nodes = env_usize("LEDGER_NODES", 2_000);
    let dims = env_usize("LEDGER_DIMS", 128);
    let commits = env_usize("LEDGER_COMMITS", 3_000);
    let iters = env_usize("LEDGER_QUERY_ITERS", 10);
    let fx = build_fixture(nodes, dims, commits);
    match std::env::var("LEDGER_MODE").as_deref() {
        Ok("verify") => verify(&fx),
        Ok("dump") => dump(&fx),
        Ok("recall") => recall(&fx),
        _ => {
            let only = std::env::var("LEDGER_ONLY")
                .ok()
                .and_then(|s| s.parse().ok());
            let rows = if std::env::var("LEDGER_SET").as_deref() == Ok("search") {
                run_queries_as_of(&fx, iters, only, env_usize("LEDGER_REPEAT", 100))
            } else {
                run_queries(&fx, iters, only)
            };
            println!(
                "rows={rows} nodes={nodes} dims={dims} commits={commits} iters={iters} \
                 hnsw_builds={}",
                hnsw_builds(&fx)
            );
        }
    }
}
