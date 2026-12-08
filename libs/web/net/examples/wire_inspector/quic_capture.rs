#![forbid(unsafe_code)]
//! Local QUIC v1 and HTTP/3. The QUIC implementation owns packet authentication,
//! stream flow control and loss recovery. Only Initial CRYPTO is inspected twice.

use crate::h2_capture::pseudo_request;
use crate::tls_parse::{parse_client_hello_handshake, Hello};
use crate::{fixture, invalid, Capture};
use makepad_os_net::tls13::TlsServerConfig;
use makepad_web_net::h3::{H3Connection, H3Event};
use makepad_web_net::quic::{
    crypto::{initial_keys, PacketKeys},
    wire::{Frame, Header, Kind},
    Connection,
};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Fragments {
    contiguous: Vec<u8>,
    later: BTreeMap<usize, Vec<u8>>,
}

impl Fragments {
    fn insert(&mut self, offset: u64, bytes: Vec<u8>) -> io::Result<Option<Hello>> {
        // Only the first handshake message is relevant. Its length is a uint24.
        if offset > 0xff_ffff + 4 || bytes.is_empty() {
            return Ok(None);
        }
        let offset = offset as usize;
        if self.later.get(&offset).is_none_or(|old| old.len() < bytes.len()) {
            self.later.insert(offset, bytes);
        }
        while self
            .later
            .first_key_value()
            .is_some_and(|(&off, _)| off <= self.contiguous.len())
        {
            let (off, bytes) = self.later.pop_first().unwrap();
            let overlap = (self.contiguous.len() - off).min(bytes.len());
            if self.contiguous[off..off + overlap] != bytes[..overlap] {
                return Err(invalid("inconsistent CRYPTO retransmission"));
            }
            self.contiguous.extend_from_slice(&bytes[overlap..]);
        }
        if let [kind, a, b, c, ..] = self.contiguous.as_slice() {
            if *kind != 1 {
                return Err(invalid("expected QUIC ClientHello"));
            }
            let end = 4 + u32::from_be_bytes([0, *a, *b, *c]) as usize;
            if let Some(message) = self.contiguous.get(..end) {
                return parse_client_hello_handshake(message).map(Some);
            }
        }
        Ok(None)
    }
}

struct Initial {
    key: PacketKeys,
    expected: u64,
    fragments: Fragments,
}
impl Initial {
    fn inspect(&mut self, mut datagram: &[u8]) -> io::Result<Option<Hello>> {
        while !datagram.is_empty() {
            let header = Header::parse(datagram, 8)?;
            let (packet, rest) = datagram.split_at(header.packet_len);
            datagram = rest;
            if header.kind != Kind::Initial {
                continue;
            }
            let (pn, _, plain) = self.key.open(packet, header.pn_offset, self.expected)?;
            self.expected = self.expected.max(pn + 1);
            let mut plain = plain.as_slice();
            while !plain.is_empty() {
                if let Frame::Crypto { offset, data } = Frame::decode(&mut plain)? {
                    if let Some(hello) = self.fragments.insert(offset, data)? {
                        return Ok(Some(hello));
                    }
                }
            }
        }
        Ok(None)
    }
}

struct Peer {
    conn: Connection,
    h3: H3Connection,
    initial: Option<Initial>,
    hello: Hello,
    last_received: Instant,
}
impl Peer {
    fn accept(packet: &[u8], cert: &TlsServerConfig) -> io::Result<Self> {
        let conn = Connection::accept(packet, cert.clone(), Default::default())?;
        let (key, _) = initial_keys(Header::parse(packet, 0)?.dcid);
        Ok(Self {
            conn,
            h3: H3Connection::default(),
            initial: Some(Initial {
                key,
                expected: 0,
                fragments: Fragments::default(),
            }),
            hello: Hello::default(),
            last_received: Instant::now(),
        })
    }

    fn receive(&mut self, now: u64, packet: &[u8]) -> io::Result<()> {
        self.last_received = Instant::now();
        self.conn.receive(now, packet)?;
        if let Some(initial) = &mut self.initial {
            if let Some(hello) = initial.inspect(packet)? {
                self.hello = hello;
                self.initial = None;
            }
        }
        Ok(())
    }

    fn tick(
        &mut self,
        now: u64,
        addr: SocketAddr,
        socket: &UdpSocket,
        record: &mut impl FnMut(Capture) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.conn.connected() {
            self.h3.start(&mut self.conn)?;
            self.h3.poll(&mut self.conn)?;
            while let Some(event) = self.h3.next_event() {
                if let H3Event::Headers { id, fields } = event {
                    let (method, path) = pseudo_request(&fields)?;
                    let res = fixture(&method, &path, None);
                    let mut capture = Capture::from_hello("h3", &self.hello, method, path, fields);
                    capture.h3_settings = self.h3.peer_settings.clone();
                    record(capture)?;
                    self.h3.send_response(&mut self.conn, id, &res)?;
                }
            }
        }
        while let Some(packet) = self.conn.transmit(now)? {
            socket.send_to(&packet, addr)?;
        }
        Ok(())
    }
}

pub struct Server {
    socket: UdpSocket,
    cert: TlsServerConfig,
    peers: HashMap<SocketAddr, Peer>,
    start: Instant,
}

impl Server {
    pub fn new(socket: UdpSocket, cert: TlsServerConfig) -> Self {
        Self {
            socket,
            cert,
            peers: HashMap::new(),
            start: Instant::now(),
        }
    }

    pub fn step(&mut self, mut record: impl FnMut(Capture) -> io::Result<()>) -> io::Result<()> {
        // With active peers wake loss recovery even when the network is quiet.
        let timeout = (!self.peers.is_empty()).then_some(Duration::from_millis(5));
        self.socket.set_read_timeout(timeout)?;
        let mut bytes = [0; 65535];
        let packet = match self.socket.recv_from(&mut bytes) {
            Ok((n, addr)) if addr.ip().is_loopback() => Some((addr, &bytes[..n])),
            Ok(_) => None,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                None
            }
            Err(e) => return Err(e),
        };
        let now = self.start.elapsed().as_millis() as u64;
        if let Some((addr, packet)) = packet {
            if let std::collections::hash_map::Entry::Vacant(slot) = self.peers.entry(addr) {
                if let Ok(peer) = Peer::accept(packet, &self.cert) {
                    slot.insert(peer);
                }
            }
            if let Some(peer) = self.peers.get_mut(&addr) {
                if let Err(e) = peer.receive(now, packet) {
                    eprintln!("QUIC receive: {e}");
                    self.peers.remove(&addr);
                }
            }
        }
        self.peers.retain(|&addr, peer| {
            if peer.last_received.elapsed() > Duration::from_secs(30) {
                let _ = peer.conn.close(0, b"idle");
            }
            match peer.tick(now, addr, &self.socket, &mut record) {
                Ok(()) => !peer.conn.closed(),
                Err(e) => {
                    eprintln!("QUIC connection: {e}");
                    false
                }
            }
        });
        Ok(())
    }
}
