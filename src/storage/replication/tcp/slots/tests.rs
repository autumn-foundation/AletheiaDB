use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use super::super::{MAX_CONCURRENT_CONNECTIONS, MAX_PENDING_HANDSHAKES};
use super::ConnectionTable;

/// A connected pair: the server end (to register) and the client end (to
/// observe whether the server end was shut down).
fn pair(listener: &TcpListener) -> (TcpStream, TcpStream) {
    let client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
    let (server, _) = listener.accept().expect("accept");
    client
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("timeout");
    (server, client)
}

/// Whether the server end of this pair was shut down (the client reads EOF
/// instead of timing out).
fn was_closed(client: &mut TcpStream) -> bool {
    let mut buf = [0u8; 1];
    matches!(client.read(&mut buf), Ok(0))
}

#[test]
fn a_full_pending_set_evicts_the_oldest_pending_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let table = ConnectionTable::default();
    let mut clients = Vec::new();
    let mut ids = Vec::new();
    for _ in 0..MAX_PENDING_HANDSHAKES {
        let (server, client) = pair(&listener);
        ids.push(table.admit(server));
        clients.push(client);
    }

    let (server, _newest) = pair(&listener);
    let newest = table.admit(server);

    assert!(
        was_closed(&mut clients[0]),
        "the oldest pending socket is shut down"
    );
    assert!(
        !table.authenticate(ids[0]),
        "an evicted connection cannot authenticate"
    );
    assert!(
        table.authenticate(ids[1]),
        "the next oldest is still pending"
    );
    assert!(
        table.authenticate(newest),
        "the newcomer got a pending slot"
    );
}

#[test]
fn authenticated_sessions_are_never_evicted_by_pending_connections() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let table = ConnectionTable::default();
    let (server, mut session_client) = pair(&listener);
    let session = table.admit(server);
    assert!(table.authenticate(session));

    let mut keep = Vec::new();
    for _ in 0..MAX_PENDING_HANDSHAKES * 3 {
        let (server, client) = pair(&listener);
        table.admit(server);
        keep.push(client);
    }

    assert!(
        !was_closed(&mut session_client),
        "the session survives the flood"
    );
}

#[test]
fn the_session_cap_still_binds() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let table = ConnectionTable::default();
    let mut keep = Vec::new();
    for _ in 0..MAX_CONCURRENT_CONNECTIONS {
        let (server, client) = pair(&listener);
        let id = table.admit(server);
        assert!(table.authenticate(id));
        keep.push(client);
    }
    let (server, _client) = pair(&listener);
    let extra = table.admit(server);
    assert!(
        !table.authenticate(extra),
        "one session past the cap is refused"
    );

    // A finished session frees its slot.
    table.remove(0);
    let (server, _client2) = pair(&listener);
    let next = table.admit(server);
    assert!(table.authenticate(next));
}

#[test]
fn close_all_shuts_every_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let table = ConnectionTable::default();
    let (server, mut pending_client) = pair(&listener);
    table.admit(server);
    let (server, mut session_client) = pair(&listener);
    let id = table.admit(server);
    assert!(table.authenticate(id));

    table.close_all();

    assert!(was_closed(&mut pending_client));
    assert!(was_closed(&mut session_client));
}
