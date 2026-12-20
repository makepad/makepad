use super::{Connection, Result, TlsClientConfig, TlsServerConfig, TransportParams};
use std::io::{self, ErrorKind};
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

/// An owned UDP socket for one peer. A server fixes the peer after a valid Initial.
pub struct QuicEndpoint {
    socket: UdpSocket,
    peer: Option<SocketAddr>,
    conn: Option<Connection>,
    listener: Option<(TlsServerConfig, TransportParams)>,
    start: Instant,
    handshake_timeout: Duration,
    unsent: Option<Vec<u8>>,
}
impl QuicEndpoint {
    pub fn client(
        socket: UdpSocket,
        peer: SocketAddr,
        cfg: TlsClientConfig,
        params: TransportParams,
        timeout: Duration,
    ) -> Result<Self> {
        let conn = Connection::client(cfg, params)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            peer: Some(peer),
            conn: Some(conn),
            listener: None,
            start: Instant::now(),
            handshake_timeout: timeout,
            unsent: None,
        })
    }
    pub fn server(
        socket: UdpSocket,
        cfg: TlsServerConfig,
        params: TransportParams,
        timeout: Duration,
    ) -> Result<Self> {
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            peer: None,
            conn: None,
            listener: Some((cfg, params)),
            start: Instant::now(),
            handshake_timeout: timeout,
            unsent: None,
        })
    }
    pub fn connection(&mut self) -> Option<&mut Connection> {
        self.conn.as_mut()
    }
    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.socket.local_addr()
    }

    pub(crate) fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer
    }
    pub fn poll(&mut self) -> Result<()> {
        if self.conn.as_ref().is_some_and(|c| !c.connected() && !c.closed())
            && self.start.elapsed() >= self.handshake_timeout
        {
            return Err(io::Error::new(ErrorKind::TimedOut, "QUIC handshake timed out"));
        }
        let mut now = self.start.elapsed().as_millis() as u64;
        let mut result = Ok(());
        let mut buf = [0; 65535];
        loop {
            let (n, peer) = match self.socket.recv_from(&mut buf) {
                Ok(p) => p,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if self.peer.is_some_and(|p| p != peer) {
                continue;
            }
            if let Some((cfg, p)) = &self.listener {
                let Ok(c) = Connection::accept(&buf[..n], cfg.clone(), p.clone()) else { continue };
                self.conn = Some(c);
                self.peer = Some(peer);
                self.listener = None;
                self.start = Instant::now();
                now = 0;
            }
            if let Some(c) = &mut self.conn {
                if let Err(e) = c.receive(now, &buf[..n]) {
                    result = Err(e);
                    break;
                }
            }
        }
        if let (Some(peer), Some(c)) = (self.peer, &mut self.conn) {
            loop {
                let packet = if let Some(p) = self.unsent.take() {
                    p
                } else if let Some(p) = c.transmit(now)? {
                    p
                } else {
                    break;
                };
                match self.socket.send_to(&packet, peer) {
                    Ok(n) if n == packet.len() => {}
                    Ok(_) => return Err(ErrorKind::WriteZero.into()),
                    Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                        self.unsent = Some(packet);
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        result
    }
}
/// A virtual path using reproducible drops, delays and duplicates. step never sleeps.
pub struct QuicPair {
    pub client: Connection,
    pub server: Option<Connection>,
    cfg: TlsServerConfig,
    params: TransportParams,
    now: u64,
    random: u32,
    drop_percent: u8,
    max_delay: u64,
    duplicate_percent: u8,
    pipe: Vec<(u64, bool, Vec<u8>)>,
    pub dropped: u64,
    pub duplicated: u64,
}
impl QuicPair {
    pub fn new(client: TlsClientConfig, server: TlsServerConfig, params: TransportParams) -> Result<Self> {
        Ok(Self {
            client: Connection::client(client, params.clone())?,
            server: None,
            cfg: server,
            params,
            now: 0,
            random: 1,
            drop_percent: 0,
            max_delay: 0,
            duplicate_percent: 0,
            pipe: Vec::new(),
            dropped: 0,
            duplicated: 0,
        })
    }
    pub fn impair(&mut self, drop_percent: u8, reorder_ms: u32, duplicate_percent: u8, seed: u32) {
        self.drop_percent = drop_percent;
        self.max_delay = u64::from(reorder_ms);
        self.duplicate_percent = duplicate_percent;
        self.random = seed;
    }
    fn random(&mut self) -> u64 {
        self.random = self.random.wrapping_mul(1664525).wrapping_add(1013904223);
        u64::from(self.random >> 8)
    }
    fn route(&mut self, server: bool, p: Vec<u8>) {
        if self.random() % 100 < u64::from(self.drop_percent) {
            self.dropped += 1;
            return;
        }
        let when = self.now + self.random() % (self.max_delay + 1);
        if self.random() % 100 < u64::from(self.duplicate_percent) {
            self.duplicated += 1;
            self.pipe.push((when + 1, server, p.clone()));
        }
        self.pipe.push((when, server, p));
    }
    pub fn step(&mut self, ms: u64) -> Result<()> {
        self.now = self.now.saturating_add(ms);
        while let Some(p) = self.client.transmit(self.now)? {
            self.route(true, p);
        }
        loop {
            let p = match &mut self.server {
                Some(s) => s.transmit(self.now)?,
                None => None,
            };
            let Some(p) = p else { break };
            self.route(false, p);
        }
        let mut i = 0;
        while i < self.pipe.len() {
            if self.pipe[i].0 > self.now {
                i += 1;
                continue;
            }
            let (_, to_server, p) = self.pipe.swap_remove(i);
            if to_server {
                if self.server.is_none() {
                    if let Ok(c) = Connection::accept(&p, self.cfg.clone(), self.params.clone()) {
                        self.server = Some(c);
                    }
                }
                if let Some(s) = &mut self.server {
                    s.receive(self.now, &p)?;
                }
            } else {
                self.client.receive(self.now, &p)?;
            }
        }
        Ok(())
    }
}
