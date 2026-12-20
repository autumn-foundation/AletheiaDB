//! Warden: a network client without the replication token must not be able to
//! lock replicas out of the primary.
//!
//! Threat model: an attacker who can open TCP connections to the primary's
//! replication port, and holds no replication token, can stop every replica
//! from connecting (so a new replica never bootstraps and a reconnecting
//! replica never catches up) through the replication listener
//! (`ReplicationServer::start`, or `[replication] listen_addr`). The operator
//! did nothing the replication guide says not to do: the port has to be
//! reachable by the replicas, and the token is what is supposed to keep
//! strangers out.
//!
//! Mechanism: the listener caps connections at `MAX_CONCURRENT_CONNECTIONS`
//! (16) and counts a connection from `accept()`, before its `Hello` has been
//! read. A connection that sends nothing keeps its slot until the 30 s read
//! timeout fires, and one that sends a byte every few seconds keeps it for as
//! long as it likes, so sixteen silent sockets fill the cap and every replica
//! connection after them is dropped on accept.
//!
//! Each test seeds a primary with one node, lets the attacker hold silent
//! connections, then requires a replica with the right token to converge.

use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aletheiadb::config::{AletheiaDBConfig, WalConfigBuilder};
use aletheiadb::{
    AletheiaDB, DurabilityMode, PropertyMapBuilder, ReplicationOptions, ReplicationServer,
    TcpSource,
};

const TOKEN: &str = "warden-replication-token-sentinel";

/// The replication listener's connection cap (`MAX_CONCURRENT_CONNECTIONS`).
const CAP: usize = 16;

fn durable_primary() -> (tempfile::TempDir, Arc<AletheiaDB>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = AletheiaDBConfig::builder()
        .wal(
            WalConfigBuilder::new()
                .wal_dir(dir.path().join("wal"))
                .durability_mode(DurabilityMode::Synchronous)
                .build(),
        )
        .build();
    let db = AletheiaDB::with_unified_config(config).expect("create primary");
    db.create_node(
        "Fact",
        PropertyMapBuilder::new()
            .insert("name", "replicated-sentinel")
            .build(),
    )
    .expect("seed node");
    (dir, Arc::new(db))
}

fn loopback(addr: SocketAddr) -> String {
    format!("127.0.0.1:{}", addr.port())
}

fn fast_opts() -> ReplicationOptions {
    ReplicationOptions {
        poll_interval: Duration::from_millis(15),
        batch_max_entries: 500,
        persist_every: Some(Duration::from_millis(100)),
        persist_every_entries: 5,
    }
}

/// Open `n` connections that never send a `Hello`, and give the accept loop
/// time to register them.
fn silent_connections(addr: &str, n: usize) -> Vec<TcpStream> {
    let conns: Vec<TcpStream> = (0..n)
        .map(|_| TcpStream::connect(addr).expect("attacker connect"))
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    conns
}

fn replica_converges(addr: String, primary: &AletheiaDB, within: Duration) -> bool {
    let replica = AletheiaDB::new().expect("create replica");
    replica
        .start_replication(Box::new(TcpSource::new(addr, TOKEN)), fast_opts())
        .expect("start replication");
    let start = Instant::now();
    while start.elapsed() < within {
        if replica.node_count() == primary.node_count() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

/// Sixteen silent sockets must not keep a replica with the right token out.
#[test]
fn silent_unauthenticated_connections_do_not_lock_out_a_replica() {
    let (_dir, primary) = durable_primary();
    let handle = ReplicationServer::start(Arc::clone(&primary), "127.0.0.1:0", TOKEN.into())
        .expect("start replication server");
    let addr = loopback(handle.local_addr());

    let _attacker = silent_connections(&addr, CAP);

    assert!(
        replica_converges(addr, &primary, Duration::from_secs(10)),
        "a replica with the right token could not replicate while {CAP} unauthenticated \
         connections sat on the replication port"
    );
}

/// An attacker who keeps opening connections (more than the cap) must not
/// keep a replica out either, and the replica must stay connected after the
/// attacker's later connections arrive.
#[test]
fn a_stream_of_unauthenticated_connections_does_not_lock_out_a_replica() {
    let (_dir, primary) = durable_primary();
    let handle = ReplicationServer::start(Arc::clone(&primary), "127.0.0.1:0", TOKEN.into())
        .expect("start replication server");
    let addr = loopback(handle.local_addr());

    let mut attacker = silent_connections(&addr, CAP * 2);
    assert!(
        replica_converges(addr.clone(), &primary, Duration::from_secs(10)),
        "a replica could not replicate while unauthenticated connections kept arriving"
    );

    // More silent connections after the replica is streaming, then a new
    // write on the primary: the replica's session must survive them.
    attacker.extend(silent_connections(&addr, CAP * 2));
    let replica = AletheiaDB::new().expect("create replica");
    replica
        .start_replication(Box::new(TcpSource::new(addr.clone(), TOKEN)), fast_opts())
        .expect("start replication");
    let start = Instant::now();
    while replica.node_count() != primary.node_count() && start.elapsed() < Duration::from_secs(10)
    {
        std::thread::sleep(Duration::from_millis(25));
    }
    attacker.extend(silent_connections(&addr, CAP * 2));
    primary
        .create_node(
            "Fact",
            PropertyMapBuilder::new()
                .insert("name", "after-flood")
                .build(),
        )
        .expect("write after flood");
    let start = Instant::now();
    while replica.node_count() != primary.node_count() && start.elapsed() < Duration::from_secs(10)
    {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        replica.node_count(),
        primary.node_count(),
        "an authenticated replica lost its session to later unauthenticated connections"
    );

    // Keep the attacker's sockets alive (and talking) until the end.
    for conn in &mut attacker {
        let _ = conn.write_all(&[0]);
    }
}
