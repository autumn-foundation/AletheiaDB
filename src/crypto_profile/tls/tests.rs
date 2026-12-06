use std::sync::Arc;

use rustls::pki_types::ServerName;
use rustls::{ClientConnection, ServerConnection};

use super::*;

/// Run a handshake in memory. Returns the group both sides agreed on, or the
/// first error either side raised.
fn handshake(
    client: Arc<ClientConfig>,
    server: Arc<ServerConfig>,
) -> Result<KeyExchangeGroup, rustls::Error> {
    let name = ServerName::try_from("localhost").unwrap();
    let mut client = ClientConnection::new(client, name)?;
    let mut server = ServerConnection::new(server)?;
    for _ in 0..16 {
        let mut buf = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut buf).unwrap();
        }
        if !buf.is_empty() {
            server.read_tls(&mut buf.as_slice()).unwrap();
        }
        let server_result = server.process_new_packets();
        let mut back = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut back).unwrap();
        }
        server_result?;
        if !back.is_empty() {
            client.read_tls(&mut back.as_slice()).unwrap();
        }
        client.process_new_packets()?;
        if !client.is_handshaking() && !server.is_handshaking() {
            let client_group = negotiated_group(&client).unwrap();
            assert_eq!(Some(client_group), negotiated_group(&server));
            return Ok(client_group);
        }
    }
    panic!("handshake did not finish");
}

fn pair(client: CryptoProfile, server: CryptoProfile) -> (Arc<ClientConfig>, Arc<ServerConfig>) {
    let dir = tempfile::tempdir().unwrap();
    let id = TestIdentity::new(dir.path());
    let client = client_config(client, id.roots()).unwrap();
    let server = server_config(server, id.chain.clone(), id.key()).unwrap();
    (Arc::new(client), Arc::new(server))
}

/// A server with only `groups`, standing in for a peer that has not moved to
/// post-quantum, and the roots that trust it.
fn server_with_groups(groups: &[KeyExchangeGroup]) -> (RootCertStore, Arc<ServerConfig>) {
    let dir = tempfile::tempdir().unwrap();
    let id = TestIdentity::new(dir.path());
    let provider = CryptoProvider {
        kx_groups: groups.iter().map(|g| g.rustls_group()).collect(),
        ..aws_lc_rs::default_provider()
    };
    let server = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(id.chain.clone(), id.key())
        .unwrap();
    (id.roots(), Arc::new(server))
}

#[test]
fn provider_groups_follow_the_profile() {
    for profile in [CryptoProfile::Default, CryptoProfile::Cnsa2] {
        let names: Vec<_> = crypto_provider(profile)
            .unwrap()
            .kx_groups
            .iter()
            .map(|g| g.name())
            .collect();
        let expected: Vec<_> = profile
            .key_exchange_preference()
            .iter()
            .map(|g| g.rustls_group().name())
            .collect();
        assert_eq!(names, expected);
    }
}

#[test]
fn cnsa2_provider_has_only_aes_256_gcm_sha384() {
    let provider = crypto_provider(CryptoProfile::Cnsa2).unwrap();
    assert_eq!(
        provider.cipher_suites,
        vec![cipher_suite::TLS13_AES_256_GCM_SHA384]
    );
}

#[test]
fn every_group_round_trips_its_codepoint() {
    for group in SUPPORTED_GROUPS {
        assert_eq!(
            KeyExchangeGroup::from_named_group(group.rustls_group().name()),
            Some(group)
        );
    }
    assert_eq!(
        KeyExchangeGroup::from_named_group(NamedGroup::FFDHE2048),
        None
    );
}

#[test]
fn default_peers_agree_on_x25519mlkem768() {
    let (client, server) = pair(CryptoProfile::Default, CryptoProfile::Default);
    assert_eq!(
        handshake(client, server),
        Ok(KeyExchangeGroup::X25519MlKem768)
    );
}

#[test]
fn cnsa2_peers_agree_on_mlkem1024() {
    let (client, server) = pair(CryptoProfile::Cnsa2, CryptoProfile::Cnsa2);
    assert_eq!(handshake(client, server), Ok(KeyExchangeGroup::MlKem1024));
}

#[test]
fn a_default_client_reaches_a_cnsa2_server_over_mlkem1024() {
    let (client, server) = pair(CryptoProfile::Default, CryptoProfile::Cnsa2);
    assert_eq!(handshake(client, server), Ok(KeyExchangeGroup::MlKem1024));
}

#[test]
fn a_default_client_falls_back_to_classical_for_a_classical_server() {
    let (roots, server) = server_with_groups(&[KeyExchangeGroup::X25519]);
    let client = Arc::new(client_config(CryptoProfile::Default, roots).unwrap());
    assert_eq!(handshake(client, server), Ok(KeyExchangeGroup::X25519));
}

#[test]
fn a_cnsa2_client_refuses_a_server_without_mlkem1024() {
    for groups in [
        &[KeyExchangeGroup::X25519][..],
        &[KeyExchangeGroup::X25519MlKem768, KeyExchangeGroup::X25519][..],
    ] {
        let (roots, server) = server_with_groups(groups);
        let client = Arc::new(client_config(CryptoProfile::Cnsa2, roots).unwrap());
        assert!(handshake(client, server).is_err(), "groups {groups:?}");
    }
}

#[test]
fn a_default_client_does_not_trust_an_unknown_certificate() {
    let (_, server) = server_with_groups(&[KeyExchangeGroup::X25519MlKem768]);
    let client = Arc::new(client_config(CryptoProfile::Default, mozilla_roots()).unwrap());
    assert!(handshake(client, server).is_err());
}

#[test]
fn loaders_reject_missing_and_empty_files() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.pem");
    assert!(matches!(
        load_certificates(&missing),
        Err(TlsError::File { .. })
    ));
    assert!(matches!(
        load_private_key(&missing),
        Err(TlsError::File { .. })
    ));
    let empty = dir.path().join("empty.pem");
    std::fs::write(&empty, "").unwrap();
    assert!(matches!(
        load_certificates(&empty),
        Err(TlsError::File { .. })
    ));
    assert!(matches!(
        add_roots_from_file(RootCertStore::empty(), &empty),
        Err(TlsError::File { .. })
    ));
    let err: crate::core::error::Error = load_private_key(&empty).unwrap_err().into();
    assert!(err.to_string().contains("empty.pem"), "{err}");
}

#[test]
fn a_mismatched_key_is_refused() {
    let (dir_a, dir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = TestIdentity::new(dir_a.path());
    let b = TestIdentity::new(dir_b.path());
    assert!(matches!(
        server_config(CryptoProfile::Default, a.chain.clone(), b.key()),
        Err(TlsError::Rustls(_))
    ));
}

#[test]
fn mozilla_roots_are_not_empty() {
    assert!(!mozilla_roots().is_empty());
}
