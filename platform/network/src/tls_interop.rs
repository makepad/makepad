//! A rolling upgrade can put the platform engine and MakepadOS TLS on opposite ends.

use super::{engine::tests::identity, TlsEngine, TlsIdentity};
use makepad_os_net::tls13::{NegotiatedVersion, TlsConn, TlsServerConfig};

fn pump(platform: &mut TlsEngine, rust: &mut TlsConn) {
    let mut wire = Vec::new();
    loop {
        platform.take_ciphertext(&mut wire).unwrap();
        let sent = !wire.is_empty();
        for part in wire.chunks(31) { rust.feed_wire(part).unwrap(); }
        wire.clear();
        rust.take_wire(&mut wire);
        if !sent && wire.is_empty() { break; }
        for part in wire.chunks(17) { platform.feed_ciphertext(part).unwrap(); }
        wire.clear();
    }
}

fn round_trip(platform: &mut TlsEngine, rust: &mut TlsConn) {
    pump(platform, rust);
    assert!(platform.handshake_done() && rust.handshake_done(), "handshake stalled");
    assert_eq!(platform.native.is_tls12().unwrap(), rust.version() == Some(NegotiatedVersion::Tls12Compat));
    #[cfg(target_os = "linux")]
    assert_eq!(rust.cipher_suite_id(), Some(platform.native.negotiated_cipher_suite()));

    let mut buf = [0; 8];
    assert_eq!(platform.write_plaintext(b"ping").unwrap(), 4);
    pump(platform, rust);
    let n = rust.read_app(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"ping");
    assert_eq!(rust.write_app(b"pong").unwrap(), 4);
    pump(platform, rust);
    let n = platform.read_plaintext(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"pong");
}

fn rust_server(mut client: TlsEngine, id: TlsIdentity) -> TlsConn {
    let cfg = TlsServerConfig { key_x963: id.key, cert_der: id.cert_der.clone() };
    let mut server = TlsConn::new_server(cfg, [1; 32], [2; 32], [3; 32]).unwrap();
    round_trip(&mut client, &mut server);
    assert_eq!(client.server_certificate_der(), Some(id.cert_der.as_slice()));
    server
}

#[test]
fn platform_client_to_rust_server() {
    let id = identity();
    let client = TlsEngine::client(identity(), Some(id.fingerprint)).unwrap();
    let server = rust_server(client, id);
    #[cfg(target_os = "macos")]
    assert_eq!(server.version(), Some(NegotiatedVersion::Tls12Compat));
    #[cfg(target_os = "linux")]
    assert_eq!(server.version(), Some(NegotiatedVersion::Tls13));
    #[cfg(target_os = "windows")]
    assert!(matches!(server.version(), Some(NegotiatedVersion::Tls12Compat | NegotiatedVersion::Tls13)));
}

#[cfg(target_os = "linux")]
#[test]
fn openssl_clients_with_p256_and_tls12() {
    use crate::backend::linux::socket_stream::{p256_client, tls12_client};
    let server = rust_server(p256_client(), identity());
    assert_eq!(server.version(), Some(NegotiatedVersion::Tls13));
    assert_eq!(server.negotiated_group(), Some(0x0017));
    let server = rust_server(tls12_client(None), identity());
    assert_eq!(server.version(), Some(NegotiatedVersion::Tls12Compat));
    assert_eq!(server.negotiated_group(), Some(0x001d));
}

#[test]
fn pinned_rust_client_to_platform_tls12_only_server() {
    use makepad_os_net::tls13::{TlsClientConfig, TlsHelloProfile};
    let id = identity();
    let mut cfg = TlsClientConfig::pinned(None, id.fingerprint);
    cfg.hello_profile = TlsHelloProfile::Chromium;
    let mut client = TlsConn::new_client(cfg, [4; 32], [5; 32], [6; 32]).unwrap();
    let mut server = super::engine::tests::tls12_server(id);
    round_trip(&mut server, &mut client);
    assert_eq!(client.version(), Some(NegotiatedVersion::Tls12Compat));
    assert_eq!(client.peer_cert_der(), server.server_certificate_der());
    assert!(!client.resumed());
}

#[cfg(target_os = "linux")]
#[test]
fn pinned_rust_client_to_openssl_server() {
    let id = identity();
    let cfg = makepad_os_net::tls13::TlsClientConfig::pinned(None, id.fingerprint);
    let mut client = TlsConn::new_client(cfg, [4; 32], [5; 32], [6; 32]).unwrap();
    let mut server = TlsEngine::server(id).unwrap();
    round_trip(&mut server, &mut client);
    assert_eq!(client.version(), Some(NegotiatedVersion::Tls13));
    assert_eq!(client.negotiated_group(), Some(0x001d));
    assert_eq!(client.peer_cert_der(), server.server_certificate_der());
}

#[cfg(target_os = "linux")]
#[test]
fn rust_client_resumes_an_openssl_ticket() {
    use makepad_os_net::tls13::{TlsClientConfig, TlsHelloProfile};
    let server = super::TlsServer::new(identity()).unwrap();
    let mut ticket = None;
    for round in 0..2 {
        let mut cfg = TlsClientConfig::pinned(Some("localhost".into()), server.fingerprint());
        cfg.hello_profile = TlsHelloProfile::Chromium;
        cfg.resumption_ticket = ticket.take();
        let mut client = TlsConn::new_client(cfg, [7 + round; 32], [9 + round; 32], [11 + round; 32]).unwrap();
        let native = server.config.engine(false).unwrap();
        let mut peer = TlsEngine::start(native, None, false, None).unwrap();
        round_trip(&mut peer, &mut client);
        assert_eq!(client.version(), Some(NegotiatedVersion::Tls13));
        assert_eq!(client.resumed(), round == 1);
        if round == 0 {
            assert_eq!(client.peer_cert_der(), Some(server.leaf_der()));
            ticket = Some(client.take_session_tickets().pop().expect("OpenSSL ticket"));
        } else {
            assert!(client.peer_cert_der().is_none());
        }
    }
}
