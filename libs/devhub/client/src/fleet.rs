// SPDX-License-Identifier: MIT OR Apache-2.0
//! DevHub's certificate-bound fleet proof over TLS, before the remote HELLO.
//! A control connection must terminate on the credential's bound administrator.
//! A node connection must terminate on a worker or paired hub.
#![forbid(unsafe_code)]

use makepad_network::{fleet::id, SocketStream};
use makepad_remote::carrier::{tcp::carrier, Carrier};
use makepad_remote::conn::Hooks;
use makepad_remote::link::TcpCredentials;
use std::io::{self, Read, Write};
use std::time::Duration;

pub const PROTOCOL: &str = "devhub/1";
pub const POLL: Duration = Duration::from_millis(20);
pub const HANDSHAKE: Duration = Duration::from_secs(10);
const MAX_LINE: usize = 2048;

pub fn read_line<S: Read>(s: &mut S) -> io::Result<String> {
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match s.read(&mut b) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the peer closed the connection")),
            Ok(_) if b[0] == b'\n' => break,
            Ok(_) => {
                line.push(b[0]);
                if line.len() > MAX_LINE {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "handshake line too long"));
                }
            }
            Err(e) => return Err(e),
        }
    }
    String::from_utf8(line).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "handshake line is not UTF-8"))
}

pub fn denied(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, msg)
}

/// The resource being dialled determines the server privilege required.
#[derive(Clone, Copy)]
pub enum Server {
    Hub,
    Master,
}

/// Authenticate a fleet connection returned by id::connect. Never send
/// the proof to an otherwise valid fleet peer with the wrong role.
pub fn authenticate(
    connection: (SocketStream, id::Peer, String), server: Server, caller: &str,
) -> io::Result<Carrier> {
    let (mut stream, peer, proof) = connection;
    let check = (|| {
        match server {
            Server::Master => {
                id::require(&peer, id::Need::Admin).map_err(denied)?;
            }
            Server::Hub => {
                if !matches!(peer.role, id::Role::Node | id::Role::Paired) {
                    return Err(denied(format!("{} ({}) is not a node or paired device", peer.name, peer.role.as_str())));
                }
            }
        }
        if !makepad_devhub_conf::valid_name(caller) { return Err(denied("invalid DevHub identity".into())); }
        stream.set_read_timeout(Some(HANDSHAKE))?;
        stream.set_write_timeout(Some(HANDSHAKE))?;
        writeln!(stream, "{PROTOCOL} {caller} {proof}")?;
        stream.flush()?;
        let answer = read_line(&mut stream)?;
        match answer.split_once(' ').map_or((answer.as_str(), ""), |(a, b)| (a, b)) {
            ("ok", _) => Ok(()),
            ("no", why) => Err(denied(format!("DevHub refused: {why}"))),
            _ => Err(denied("not a DevHub listener".into())),
        }
    })();
    if let Err(e) = check {
        stream.shutdown();
        return Err(e);
    }
    stream.set_read_timeout(Some(POLL))?;
    stream.set_write_timeout(Some(POLL))?;
    Ok(carrier(stream, Hooks::default(), |c: &mut SocketStream| c.shutdown()))
}

pub fn dial(addr: &str, server: Server, caller: &str) -> io::Result<Carrier> {
    let (host, port) = addr.rsplit_once(':')
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected host:port"))?;
    authenticate(id::connect(host, port)?, server, caller)
}

/// Every dial, including a reconnect, verifies the server and signs a fresh proof.
pub(crate) struct Control;

impl TcpCredentials for Control {
    fn dial(&self, addr: &str) -> io::Result<Carrier> {
        let me = id::me().ok_or_else(|| denied(id::why_no_identity()))?;
        dial(addr, Server::Master, &me.cred.name)
    }
}
