//! The replication feed over post-quantum TLS (ADR-0073).

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;

use crate::config::{AletheiaDBConfig, ReplicationConfig, ReplicationTlsConfig, WalConfigBuilder};
use crate::core::error::Error;
use crate::crypto_profile::tls::{self, TestIdentity};
use crate::crypto_profile::{CryptoProfile, KeyExchangeGroup};
use crate::storage::replication::{
    FetchOutcome, ReplicationOptions, ReplicationServer, ReplicationSource, TcpSource,
};
use crate::{AletheiaDB, PropertyMapBuilder};

const LABEL: &str = "TlsProbe";
const TOKEN: &str = "tls-test-token";
const CATCH_UP: Duration = Duration::from_secs(10);

fn durable(dir: &Path) -> AletheiaDBConfig {
    AletheiaDBConfig::builder()
        .wal(WalConfigBuilder::new().wal_dir(dir.join("wal")).build())
        .build()
}

fn primary_with_data(dir: &Path) -> Arc<AletheiaDB> {
    let db = AletheiaDB::with_unified_config(durable(dir)).unwrap();
    for i in 0..3_i64 {
        db.create_node(LABEL, PropertyMapBuilder::new().insert("i", i).build())
            .unwrap();
    }
    Arc::new(db)
}

fn server_tls(id: &TestIdentity, profile: CryptoProfile) -> Arc<rustls::ServerConfig> {
    Arc::new(tls::server_config(profile, id.chain.clone(), id.key()).unwrap())
}

fn client_tls(id: &TestIdentity, profile: CryptoProfile) -> super::tcp::ClientTls {
    let config = tls::client_config(profile, id.roots()).unwrap();
    (Arc::new(config), ServerName::try_from("localhost").unwrap())
}

fn fetch_first(source: &mut TcpSource) -> crate::core::error::Result<usize> {
    match source.fetch_entries(1, 100)? {
        FetchOutcome::Entries { entries, .. } => Ok(entries.len()),
        FetchOutcome::ResyncRequired { .. } => panic!("unexpected resync"),
    }
}

fn wait_for_nodes(db: &AletheiaDB, n: usize) {
    let started = Instant::now();
    while db.get_nodes_by_label(LABEL).len() < n {
        assert!(started.elapsed() < CATCH_UP, "the replica did not catch up");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_tls_replica_reads_from_a_tls_primary_over_ml_kem() {
    for (profile, group) in [
        (CryptoProfile::Default, KeyExchangeGroup::X25519MlKem768),
        (CryptoProfile::Cnsa2, KeyExchangeGroup::MlKem1024),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let id = TestIdentity::new(dir.path());
        let primary = primary_with_data(dir.path());
        let server = ReplicationServer::start_with_tls(
            Arc::clone(&primary),
            "127.0.0.1:0",
            TOKEN.into(),
            server_tls(&id, profile),
        )
        .unwrap();

        let mut source = TcpSource::with_tls(
            server.local_addr().to_string(),
            TOKEN,
            client_tls(&id, profile),
        );
        assert!(fetch_first(&mut source).unwrap() > 0);
        assert_eq!(source.negotiated_group(), Some(group), "{profile}");
    }
}

#[test]
fn a_tls_replica_applies_the_whole_feed() {
    let dir = tempfile::tempdir().unwrap();
    let id = TestIdentity::new(dir.path());
    let primary = primary_with_data(dir.path());
    let server = ReplicationServer::start_with_tls(
        Arc::clone(&primary),
        "127.0.0.1:0",
        TOKEN.into(),
        server_tls(&id, CryptoProfile::Default),
    )
    .unwrap();
    let source = TcpSource::with_tls(
        server.local_addr().to_string(),
        TOKEN,
        client_tls(&id, CryptoProfile::Default),
    );
    let replica = AletheiaDB::new().unwrap();
    replica
        .start_replication(
            Box::new(source),
            ReplicationOptions {
                poll_interval: Duration::from_millis(10),
                ..ReplicationOptions::default()
            },
        )
        .unwrap();
    wait_for_nodes(&replica, 3);
}

#[test]
fn a_plaintext_replica_cannot_read_from_a_tls_primary() {
    let dir = tempfile::tempdir().unwrap();
    let id = TestIdentity::new(dir.path());
    let primary = primary_with_data(dir.path());
    let server = ReplicationServer::start_with_tls(
        primary,
        "127.0.0.1:0",
        TOKEN.into(),
        server_tls(&id, CryptoProfile::Default),
    )
    .unwrap();
    let mut source = TcpSource::new(server.local_addr().to_string(), TOKEN);
    assert!(fetch_first(&mut source).is_err());
}

#[test]
fn a_tls_replica_refuses_a_plaintext_primary() {
    let dir = tempfile::tempdir().unwrap();
    let id = TestIdentity::new(dir.path());
    let primary = primary_with_data(dir.path());
    let server = ReplicationServer::start(primary, "127.0.0.1:0", TOKEN.into()).unwrap();
    let mut source = TcpSource::with_tls(
        server.local_addr().to_string(),
        TOKEN,
        client_tls(&id, CryptoProfile::Default),
    );
    assert!(fetch_first(&mut source).is_err());
    assert_eq!(source.negotiated_group(), None);
}

#[test]
fn a_tls_replica_refuses_an_untrusted_primary_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let other_dir = tempfile::tempdir().unwrap();
    let id = TestIdentity::new(dir.path());
    let other = TestIdentity::new(other_dir.path());
    let primary = primary_with_data(dir.path());
    let server = ReplicationServer::start_with_tls(
        primary,
        "127.0.0.1:0",
        TOKEN.into(),
        server_tls(&id, CryptoProfile::Default),
    )
    .unwrap();
    let mut source = TcpSource::with_tls(
        server.local_addr().to_string(),
        TOKEN,
        client_tls(&other, CryptoProfile::Default),
    );
    assert!(fetch_first(&mut source).is_err());
}

#[test]
fn a_cnsa2_primary_refuses_a_classical_only_replica() {
    let dir = tempfile::tempdir().unwrap();
    let id = TestIdentity::new(dir.path());
    let primary = primary_with_data(dir.path());
    let server = ReplicationServer::start_with_tls(
        primary,
        "127.0.0.1:0",
        TOKEN.into(),
        server_tls(&id, CryptoProfile::Cnsa2),
    )
    .unwrap();
    let classical = rustls::crypto::CryptoProvider {
        kx_groups: vec![KeyExchangeGroup::X25519.rustls_group()],
        ..rustls::crypto::aws_lc_rs::default_provider()
    };
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(classical))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(id.roots())
        .with_no_client_auth();
    let mut source = TcpSource::with_tls(
        server.local_addr().to_string(),
        TOKEN,
        (Arc::new(config), ServerName::try_from("localhost").unwrap()),
    );
    assert!(fetch_first(&mut source).is_err());
}

/// `[replication.tls]` wires both ends at open.
#[test]
fn config_wires_tls_on_both_ends() {
    let dir = tempfile::tempdir().unwrap();
    let id = TestIdentity::new(dir.path());
    let mut primary_config = durable(&dir.path().join("primary"));
    primary_config.replication = ReplicationConfig::builder()
        .listen_addr("127.0.0.1:0")
        .auth_token(TOKEN)
        .tls(ReplicationTlsConfig::server(&id.cert_path, &id.key_path))
        .build();
    let primary = AletheiaDB::with_unified_config(primary_config).unwrap();
    for i in 0..3_i64 {
        primary
            .create_node(LABEL, PropertyMapBuilder::new().insert("i", i).build())
            .unwrap();
    }
    let addr = primary.replication_server_addr().unwrap();

    let mut replica_config = durable(&dir.path().join("replica"));
    replica_config.replication = ReplicationConfig::builder()
        .primary_addr(addr.to_string())
        .auth_token(TOKEN)
        .poll_interval_ms(10)
        .tls(ReplicationTlsConfig::client(&id.cert_path).with_server_name("localhost"))
        .build();
    let replica = AletheiaDB::with_unified_config(replica_config).unwrap();
    wait_for_nodes(&replica, 3);
}

#[test]
fn config_refuses_tls_without_a_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = durable(dir.path());
    let tls = ReplicationTlsConfig {
        enabled: true,
        ..ReplicationTlsConfig::default()
    };
    config.replication = ReplicationConfig::builder()
        .listen_addr("127.0.0.1:0")
        .auth_token(TOKEN)
        .tls(tls)
        .build();
    match AletheiaDB::with_unified_config(config) {
        Err(Error::Other(msg)) => assert!(msg.contains("cert_path"), "{msg}"),
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("opened a TLS listener with no certificate"),
    }
}

#[test]
fn config_refuses_a_bad_ca_file() {
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("bad.pem");
    std::fs::write(&bad, "not pem").unwrap();
    let mut config = durable(dir.path());
    config.replication = ReplicationConfig::builder()
        .primary_addr("127.0.0.1:1")
        .auth_token(TOKEN)
        .tls(ReplicationTlsConfig::client(&bad))
        .build();
    match AletheiaDB::with_unified_config(config) {
        Err(Error::Other(msg)) => assert!(msg.contains("bad.pem"), "{msg}"),
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("opened a TLS replica with a bad CA file"),
    }
}

/// A cnsa2 database with replication opens only with TLS.
#[test]
fn cnsa2_replication_needs_tls() {
    let dir = tempfile::tempdir().unwrap();
    let id = TestIdentity::new(dir.path());
    let plain = ReplicationConfig::builder()
        .listen_addr("127.0.0.1:0")
        .auth_token(TOKEN)
        .build();
    let mut config = durable(&dir.path().join("a"));
    config.crypto_profile = CryptoProfile::Cnsa2;
    config.replication = plain;
    assert!(matches!(
        AletheiaDB::with_unified_config(config),
        Err(Error::FailedPrecondition(_))
    ));

    let mut config = durable(&dir.path().join("b"));
    config.crypto_profile = CryptoProfile::Cnsa2;
    config.replication = ReplicationConfig::builder()
        .listen_addr("127.0.0.1:0")
        .auth_token(TOKEN)
        .tls(ReplicationTlsConfig::server(&id.cert_path, &id.key_path))
        .build();
    let db = AletheiaDB::with_unified_config(config).unwrap();
    assert!(db.replication_server_addr().is_some());
}
