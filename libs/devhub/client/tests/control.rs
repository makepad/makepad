// SPDX-License-Identifier: MIT OR Apache-2.0
//! A separate test executable owns the client identity and configuration.
//! All credentials are ephemeral and the only listener is loopback.
#![forbid(unsafe_code)]
#![cfg(not(target_arch = "wasm32"))]

use makepad_devhub_client::{ask, fleet};
use makepad_network::{fleet::id, tls::{to_hex, TlsServer, TlsStream, X963_KEY_LEN}};
use makepad_remote::{carrier::tcp::carrier, lines, Endpoint};
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener};
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::Arc;

struct FleetDir(PathBuf);

impl Drop for FleetDir {
    fn drop(&mut self) {
        let removed = fs::remove_dir_all(&self.0);
        if !std::thread::panicking() { removed.unwrap(); }
    }
}

fn issue(root: &id::Root, name: &str, role: id::Role, from: Option<IpAddr>) -> ([u8; X963_KEY_LEN], id::Credential) {
    let key = id::generate_key().unwrap();
    let cred = root.issue(name, role, id::now_secs() + 3600, from, &id::point_of(&key)).unwrap();
    (key, cred)
}

#[test]
fn configured_client_reauthenticates_on_redial_and_checks_the_master_first() {
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = tcp.local_addr().unwrap();
    let root = id::Root::generate().unwrap();
    let peers = id::Fleet::new(root.point(), Default::default());
    let (key, console) = issue(&root, "console", id::Role::Node, None);
    let path = std::env::temp_dir().join(format!("devhub-control-{}", to_hex(&console.point)));
    #[cfg(unix)]
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    #[cfg(not(unix))]
    fs::create_dir(&path).unwrap();
    let dir = FleetDir(path);
    id::write_root_pub(&dir.0, &root.point()).unwrap();
    fs::write(dir.0.join(id::ID_CRED), console.text()).unwrap();
    std::env::set_var("MAKEPAD_FLEET_DIR", &dir.0);
    std::env::set_var(ask::MASTER_ENV, addr.to_string());

    let key_path = dir.0.join(id::ID_KEY);
    let error = ask::control_named("panel").err().unwrap();
    assert!(error.contains(&key_path.display().to_string()), "{error}");
    id::write_key(&key_path, &key).unwrap();

    let server = std::thread::spawn(move || {
        let ep = Endpoint::new("control");
        ep.register("nodes", 1, lines::service("nodes", Arc::new(|line, out| {
            assert_eq!(line, "nodes");
            out.push("x".repeat(makepad_remote::frame::MAX_FRAME + 1));
        })));
        // A restarted master can have a new certificate. A different
        // fleet worker on the same socket must get no client proof.
        for role in [id::Role::Device, id::Role::Device, id::Role::Node] {
            let (key, cred) = issue(&root, "server", role, (role == id::Role::Device).then_some(addr.ip()));
            let me = id::Me::new(key, cred).unwrap();
            let identity = me.tls_identity("control").unwrap();
            let verifier = id::Verifier::new(peers.clone(), identity.fingerprint, &me.cred);
            let tls = TlsServer::new(identity).unwrap();
            let (socket, peer) = tcp.accept().unwrap();
            socket.set_read_timeout(Some(fleet::HANDSHAKE)).unwrap();
            socket.set_write_timeout(Some(fleet::HANDSHAKE)).unwrap();
            let mut s = tls.accept(socket).unwrap();
            if role == id::Role::Node {
                match s.read(&mut [0u8]) {
                    Ok(0) => {}
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionAborted) => {}
                    result => panic!("expected the client to disconnect before sending its proof, got {result:?}"),
                }
                break;
            }
            let hello = fleet::read_line(&mut s).unwrap();
            let proof = hello.strip_prefix(&format!("{} console ", fleet::PROTOCOL)).unwrap();
            let client = verifier.check(proof, peer.ip(), id::now_secs()).unwrap();
            assert_eq!(client.name, "console");
            assert_eq!(client.point, console.point);
            id::require(&client, id::Need::Node).unwrap();
            s.write_all(b"ok\n").unwrap();
            s.flush().unwrap();
            s.set_read_timeout(Some(fleet::POLL)).unwrap();
            s.set_write_timeout(Some(fleet::POLL)).unwrap();
            let c = carrier(s, ep.hooks(), |s: &mut TlsStream| s.shutdown());
            ep.serve(c.reader, c.writer, c.shutdown).unwrap().wait_closed();
        }
    });
    let master = ask::control().unwrap();
    for _ in 0..2 {
        let answer = ask::ask_cancel(&master, None, "nodes", "nodes", &|| false).unwrap();
        assert_eq!(answer, ["x".repeat(makepad_remote::frame::MAX_FRAME + 1)]);
        master.close();
    }
    let error = ask::control_named("panel").err().unwrap();
    assert!(error.contains("refused control") && error.contains("admin credential"), "{error}");
    server.join().unwrap();
}
