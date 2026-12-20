//! The guest's whole network: a gateway (`NET_HOST_IP`) that answers ARP and ping, UDP port
//! forwards from the host's loopback to guest ports, and TCP in both directions. Needs no
//! privileges: no tap device, no raw socket, only ordinary sockets on the host.
//!
//! A datagram that arrives on `127.0.0.1:<host port>` is wrapped in Ethernet + IPv4 + UDP from
//! the gateway to the guest port. Its sender gets a gateway-side source port of its own, so
//! the guest's answer to that port finds its way back to exactly that sender.
//!
//! TCP (`TcpBridge`): the gateway is one end of every connection the guest sees and a host
//! socket is the other, with the bytes carried across. `--tcp-fwd` listens on the host and
//! opens a connection to a guest port for each client; `--tcp-out` lets the guest connect to
//! `NET_HOST_IP:<port>` and reaches `127.0.0.1:<port>` on the host, for the listed ports only.
//! The wire to the guest loses frames (a full receive queue, a full ring in the kernel), so
//! the gateway's end keeps what it sent until it is acknowledged and sends it again on a timer.

use makepad_os_core::abi::{NET_GUEST_IP, NET_GUEST_MAC, NET_HOST_IP, NET_HOST_MAC};
use makepad_os_core::net_proto::{
    auto_reply, build_tcp, build_udp, parse_frame, Endpoint, Packet, TcpHeader, ETH_MAX_FRAME, TCP_ACK, TCP_FIN, TCP_MAX_PAYLOAD, TCP_PSH, TCP_RST, TCP_SYN, UDP_MAX_PAYLOAD,
};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const FIRST_NAT_PORT: u16 = 49152;
/// Senders remembered at once. Beyond it the one silent longest is forgotten (its next
/// datagram simply gets a new port).
const NAT_ENTRIES: usize = 1024;

struct NatEntry {
    port: u16, // the gateway-side source port the guest sees and answers to
    forward: usize,
    peer: SocketAddr,
    last_used: u64,
}

struct Nat {
    entries: Vec<NatEntry>,
    next_port: u16,
    clock: u64,
    ident: u16,
    guest_mac: [u8; 6],
    dropped: u64,
}

pub struct Bridge {
    forwards: Vec<(UdpSocket, u16)>, // socket on 127.0.0.1:<host port>, guest port
    nat: Mutex<Nat>,
    tcp: TcpBridge,
}

impl Bridge {
    /// Binds every UDP `(host_port, guest_port)` forward on the loopback address and every
    /// TCP `(bind address, host port, guest port)` forward where it says; `tcp_out` are the
    /// host ports the guest may connect to.
    pub fn new(forwards: &[(u16, u16)], tcp_fwd: &[(Ipv4Addr, u16, u16)], tcp_out: &[u16]) -> Result<Self, String> {
        let mut sockets = Vec::new();
        for &(host_port, guest_port) in forwards {
            let socket = UdpSocket::bind(("127.0.0.1", host_port)).map_err(|e| format!("--udp-fwd {host_port}:{guest_port}: {e}"))?;
            // So a thread waiting here notices the end of the run.
            socket.set_read_timeout(Some(Duration::from_millis(100))).map_err(|e| format!("--udp-fwd {host_port}:{guest_port}: {e}"))?;
            sockets.push((socket, guest_port));
        }
        Ok(Self {
            forwards: sockets,
            nat: Mutex::new(Nat { entries: Vec::new(), next_port: FIRST_NAT_PORT, clock: 0, ident: 1, guest_mac: NET_GUEST_MAC, dropped: 0 }),
            tcp: TcpBridge::new(tcp_fwd, tcp_out)?,
        })
    }

    /// Whether any TCP forward or outbound port was asked for: only then is there work for
    /// `tcp_pump`.
    pub fn tcp_enabled(&self) -> bool {
        self.tcp.enabled()
    }

    /// The gateway's TCP housekeeping: new host clients, bytes from host sockets, timers.
    /// Frames for the guest are appended to `out`. True when anything moved (call again soon).
    pub fn tcp_pump(&self, out: &mut Vec<Vec<u8>>) -> bool {
        self.tcp.pump(out)
    }

    pub fn forward_count(&self) -> usize {
        self.forwards.len()
    }

    fn gateway(port: u16) -> Endpoint {
        Endpoint::new(NET_HOST_MAC, NET_HOST_IP, port)
    }

    /// Waits (up to 100 ms) for a datagram on forward `index` and returns it as the Ethernet
    /// frame the guest receives. `None` when nothing came, or the datagram cannot be carried.
    pub fn recv_host(&self, index: usize) -> Option<Vec<u8>> {
        let (socket, guest_port) = &self.forwards[index];
        let mut datagram = [0u8; 65536];
        let (len, peer) = socket.recv_from(&mut datagram).ok()?;
        let mut nat = self.nat.lock().ok()?;
        if len > UDP_MAX_PAYLOAD {
            nat.dropped += 1;
            eprintln!("[makepad-kvm] udp-fwd: a {len} byte datagram from {peer} does not fit one frame ({UDP_MAX_PAYLOAD} bytes at most); dropped");
            return None;
        }
        nat.clock += 1;
        let now = nat.clock;
        let port = match nat.entries.iter_mut().find(|e| e.forward == index && e.peer == peer) {
            Some(entry) => {
                entry.last_used = now;
                entry.port
            }
            None => {
                if nat.entries.len() == NAT_ENTRIES {
                    let oldest = (0..nat.entries.len()).min_by_key(|&i| nat.entries[i].last_used).unwrap_or(0);
                    let gone = nat.entries.swap_remove(oldest);
                    eprintln!("[makepad-kvm] udp-fwd: {NAT_ENTRIES} senders known; forgot {} (silent longest)", gone.peer);
                }
                // The next port no remembered sender holds.
                let mut port = nat.next_port;
                while nat.entries.iter().any(|e| e.port == port) {
                    port = if port == u16::MAX { FIRST_NAT_PORT } else { port + 1 };
                }
                nat.next_port = if port == u16::MAX { FIRST_NAT_PORT } else { port + 1 };
                nat.entries.push(NatEntry { port, forward: index, peer, last_used: now });
                port
            }
        };
        nat.ident = nat.ident.wrapping_add(1);
        let guest = Endpoint::new(nat.guest_mac, NET_GUEST_IP, *guest_port);
        let mut frame = vec![0u8; ETH_MAX_FRAME];
        let frame_len = build_udp(&mut frame, &Self::gateway(port), &guest, nat.ident, &datagram[..len])?;
        frame.truncate(frame_len);
        Some(frame)
    }

    /// One frame the guest sent. The gateway's own answers (to an ARP request for its address,
    /// a ping of it, a TCP segment) are appended to `out` for delivery to the guest; a UDP
    /// datagram to a port a host sender was given goes out to that sender.
    pub fn from_guest(&self, frame: &[u8], out: &mut Vec<Vec<u8>>) {
        let Ok(mut nat) = self.nat.lock() else { return };
        let Ok(packet) = parse_frame(frame) else {
            nat.dropped += 1;
            eprintln!("[makepad-kvm] guest sent a malformed frame of {} bytes; dropped", frame.len());
            return;
        };
        nat.ident = nat.ident.wrapping_add(1);
        let mut reply = vec![0u8; ETH_MAX_FRAME];
        if let Some(len) = auto_reply(&Self::gateway(0), &packet, nat.ident, &mut reply) {
            reply.truncate(len);
            out.push(reply);
            return;
        }
        match packet {
            Packet::Udp { src, dst, payload } if dst.ip == NET_HOST_IP => {
                nat.guest_mac = src.mac;
                nat.clock += 1;
                let now = nat.clock;
                match nat.entries.iter_mut().find(|e| e.port == dst.port && self.forwards[e.forward].1 == src.port) {
                    Some(entry) => {
                        entry.last_used = now;
                        let _ = self.forwards[entry.forward].0.send_to(payload, entry.peer);
                    }
                    None => nat.dropped += 1, // an answer to a sender that is no longer known
                }
            }
            Packet::Tcp { src, dst, header, payload } if dst.ip == NET_HOST_IP => {
                drop(nat);
                self.tcp.from_guest(&src, &dst, &header, payload, out);
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------------------------
// TCP: the gateway's end of every connection, a host socket behind each
// ---------------------------------------------------------------------------------------------

/// Bytes kept per connection and direction: sent and not yet acknowledged, or received and
/// not yet taken by the host socket. The window the guest is told is what is free of it.
const TCP_BUF: usize = 64 << 10;
const TCP_RTO_MS: u64 = 200;
const TCP_RTO_MAX_MS: u64 = 4000;
/// Timeouts in a row without progress after which the connection is reset.
const TCP_RETRIES: u32 = 8;
/// The receive window grew by this much since the guest was last told: tell it.
const TCP_WINDOW_UPDATE: usize = 16 << 10;

fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TcpState {
    /// A host client connected: our SYN is out, the guest's SYN-ACK is awaited.
    SynSent,
    /// The guest connected out: our SYN-ACK is out, its ACK is awaited.
    SynRcvd,
    Established,
}

struct TcpConn {
    host: TcpStream,
    gw_port: u16,
    guest_port: u16,
    state: TcpState,
    // Toward the guest.
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    snd_wnd: u32,
    /// Bytes from `snd_una` on (once established): what is acknowledged leaves the front.
    out: VecDeque<u8>,
    host_eof: bool,
    fin_sent: bool,
    fin_acked: bool,
    rto_at: Option<Instant>,
    rto_ms: u64,
    retries: u32,
    dup_acks: u32,
    // From the guest.
    rcv_nxt: u32,
    /// Bytes the guest sent that the host socket has not taken yet.
    to_host: VecDeque<u8>,
    adv_wnd: usize,
    guest_fin: bool,
    host_shut: bool,
    dead: bool,
}

struct TcpInner {
    conns: Vec<TcpConn>,
    next_port: u16,
    ident: u16,
    iss_salt: u32,
    guest_mac: [u8; 6],
    scratch: Vec<u8>,
}

pub struct TcpBridge {
    listeners: Vec<(TcpListener, u16)>, // listening host socket, guest port
    out_ports: Vec<u16>,
    inner: Mutex<TcpInner>,
}

impl TcpInner {
    /// One segment from the gateway's `gw_port` to the guest's `guest_port`.
    fn frame(&mut self, gw_port: u16, guest_port: u16, header: &TcpHeader, payload: &[u8]) -> Option<Vec<u8>> {
        self.ident = self.ident.wrapping_add(1);
        let mut frame = vec![0u8; ETH_MAX_FRAME];
        let len = build_tcp(&mut frame, &Endpoint::new(NET_HOST_MAC, NET_HOST_IP, gw_port), &Endpoint::new(self.guest_mac, NET_GUEST_IP, guest_port), self.ident, header, payload)?;
        frame.truncate(len);
        Some(frame)
    }

    fn next_iss(&mut self) -> u32 {
        self.iss_salt = self.iss_salt.wrapping_mul(0x9E37_79B1).wrapping_add(0x7F4A_7C15);
        self.iss_salt
    }
}

impl TcpConn {
    fn new(host: TcpStream, gw_port: u16, guest_port: u16, state: TcpState, iss: u32, rcv_nxt: u32) -> Self {
        Self {
            host,
            gw_port,
            guest_port,
            state,
            iss,
            snd_una: iss,
            snd_nxt: iss.wrapping_add(1), // the SYN is out
            snd_wnd: TCP_MAX_PAYLOAD as u32,
            out: VecDeque::new(),
            host_eof: false,
            fin_sent: false,
            fin_acked: false,
            rto_at: Some(Instant::now() + Duration::from_millis(TCP_RTO_MS)),
            rto_ms: TCP_RTO_MS,
            retries: 0,
            dup_acks: 0,
            rcv_nxt,
            to_host: VecDeque::new(),
            adv_wnd: TCP_BUF.min(65535),
            guest_fin: false,
            host_shut: false,
            dead: false,
        }
    }

    fn window(&self) -> usize {
        (TCP_BUF - self.to_host.len().min(TCP_BUF)).min(65535)
    }

    fn segment(&mut self, inner: &mut TcpInner, flags: u8, seq: u32, payload: &[u8], out: &mut Vec<Vec<u8>>) {
        let syn = flags & TCP_SYN != 0;
        self.adv_wnd = self.window();
        let header = TcpHeader { seq, ack: if flags & TCP_ACK != 0 { self.rcv_nxt } else { 0 }, flags, window: self.adv_wnd as u16, mss: syn.then_some(TCP_MAX_PAYLOAD as u16) };
        out.extend(inner.frame(self.gw_port, self.guest_port, &header, payload));
    }

    /// Data bytes sent and not acknowledged: the sequence numbers in flight less our FIN's.
    fn data_in_flight(&self) -> usize {
        (self.snd_nxt.wrapping_sub(self.snd_una) as usize).saturating_sub(usize::from(self.fin_sent && !self.fin_acked))
    }

    fn ack(&mut self, inner: &mut TcpInner, out: &mut Vec<Vec<u8>>) {
        self.segment(inner, TCP_ACK, self.snd_nxt, &[], out);
    }

    /// Ends the connection at once, telling the guest so.
    fn reset(&mut self, inner: &mut TcpInner, out: &mut Vec<Vec<u8>>) {
        if !self.dead {
            self.segment(inner, TCP_RST | TCP_ACK, self.snd_nxt, &[], out);
            self.dead = true;
        }
    }

    /// Sends what the guest's window allows of the bytes not sent yet, then the FIN once the
    /// host has closed its side and every byte is out.
    fn transmit(&mut self, inner: &mut TcpInner, out: &mut Vec<Vec<u8>>) -> bool {
        if self.state != TcpState::Established {
            return false;
        }
        let mut sent = false;
        loop {
            let in_flight = self.data_in_flight();
            let unsent = self.out.len().saturating_sub(in_flight);
            // A closed window still lets one byte out when nothing is in flight: the probe
            // whose acknowledgement tells when the window opens again.
            let window = (self.snd_wnd as usize).max(usize::from(in_flight == 0));
            let len = unsent.min(TCP_MAX_PAYLOAD).min(window.saturating_sub(in_flight));
            if len == 0 || self.fin_sent {
                break;
            }
            inner.scratch.clear();
            inner.scratch.extend(self.out.range(in_flight..in_flight + len));
            let payload = core::mem::take(&mut inner.scratch);
            self.segment(inner, TCP_ACK | TCP_PSH, self.snd_nxt, &payload, out);
            inner.scratch = payload;
            self.snd_nxt = self.snd_nxt.wrapping_add(len as u32);
            sent = true;
        }
        if self.host_eof && !self.fin_sent && self.data_in_flight() == self.out.len() {
            self.segment(inner, TCP_FIN | TCP_ACK, self.snd_nxt, &[], out);
            self.snd_nxt = self.snd_nxt.wrapping_add(1);
            self.fin_sent = true;
            sent = true;
        }
        if sent && self.rto_at.is_none() {
            self.rto_at = Some(Instant::now() + Duration::from_millis(self.rto_ms));
        }
        sent
    }

    /// The timer ran out with something unacknowledged: say it again, from the oldest byte.
    fn retransmit(&mut self, inner: &mut TcpInner, out: &mut Vec<Vec<u8>>) {
        // A closed window is the guest's answer, not a lost one: probe for as long as it takes.
        if !(self.state == TcpState::Established && self.snd_wnd == 0) {
            self.retries += 1;
        }
        if self.retries > TCP_RETRIES {
            eprintln!("[makepad-kvm] tcp: guest port {} does not answer; connection reset", self.guest_port);
            return self.reset(inner, out);
        }
        self.rto_ms = (self.rto_ms * 2).min(TCP_RTO_MAX_MS);
        self.rto_at = Some(Instant::now() + Duration::from_millis(self.rto_ms));
        match self.state {
            TcpState::SynSent => self.segment(inner, TCP_SYN, self.iss, &[], out),
            TcpState::SynRcvd => self.segment(inner, TCP_SYN | TCP_ACK, self.iss, &[], out),
            TcpState::Established => {
                self.snd_nxt = self.snd_una;
                self.fin_sent = false;
                self.transmit(inner, out);
            }
        }
    }

    /// Hands the host socket what the guest sent. False when the socket is broken.
    fn flush_to_host(&mut self) -> bool {
        while !self.to_host.is_empty() {
            let (front, _) = self.to_host.as_slices();
            match self.host.write(front) {
                Ok(0) => return false,
                Ok(n) => {
                    self.to_host.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
        if self.guest_fin && self.to_host.is_empty() && !self.host_shut {
            let _ = self.host.shutdown(Shutdown::Write);
            self.host_shut = true;
        }
        true
    }

    /// One segment from the guest for this connection.
    fn on_segment(&mut self, inner: &mut TcpInner, header: &TcpHeader, payload: &[u8], out: &mut Vec<Vec<u8>>) {
        if header.flags & TCP_RST != 0 {
            self.dead = true;
            return;
        }
        match self.state {
            TcpState::SynSent => {
                if header.flags & (TCP_SYN | TCP_ACK) != (TCP_SYN | TCP_ACK) || header.ack != self.iss.wrapping_add(1) {
                    return; // not the answer to our SYN: the timer says it again
                }
                self.rcv_nxt = header.seq.wrapping_add(1);
                self.established(header);
                return self.ack(inner, out);
            }
            TcpState::SynRcvd => {
                if header.flags & TCP_SYN != 0 {
                    return self.segment(inner, TCP_SYN | TCP_ACK, self.iss, &[], out); // our SYN-ACK was lost
                }
                if header.flags & TCP_ACK == 0 || header.ack != self.iss.wrapping_add(1) {
                    return;
                }
                self.established(header);
            }
            TcpState::Established => {}
        }
        // What the guest acknowledges.
        if header.flags & TCP_ACK != 0 {
            let acked = header.ack.wrapping_sub(self.snd_una);
            let in_flight = self.snd_nxt.wrapping_sub(self.snd_una);
            if acked != 0 && acked <= in_flight {
                let fin = self.fin_sent && header.ack == self.snd_nxt;
                self.fin_acked |= fin;
                let data = (acked as usize - usize::from(fin)).min(self.out.len());
                self.out.drain(..data);
                self.snd_una = header.ack;
                (self.retries, self.rto_ms, self.dup_acks) = (0, TCP_RTO_MS, 0);
                self.rto_at = (self.snd_una != self.snd_nxt).then(|| Instant::now() + Duration::from_millis(TCP_RTO_MS));
            } else if acked == 0 && in_flight != 0 && payload.is_empty() && header.flags & TCP_FIN == 0 && header.window as u32 == self.snd_wnd {
                // The same acknowledgement again: a segment after the missing one arrived.
                self.dup_acks += 1;
                if self.dup_acks == 3 {
                    self.snd_nxt = self.snd_una;
                    self.fin_sent = false;
                }
            }
            self.snd_wnd = u32::from(header.window);
        }
        // What the guest sends: only what comes next in order is taken.
        let fin = header.flags & TCP_FIN != 0;
        if !payload.is_empty() || fin {
            let skip = self.rcv_nxt.wrapping_sub(header.seq) as usize;
            if !self.guest_fin && !seq_lt(self.rcv_nxt, header.seq) && skip <= payload.len() {
                let fresh = &payload[skip..];
                let take = fresh.len().min(TCP_BUF - self.to_host.len().min(TCP_BUF));
                self.to_host.extend(&fresh[..take]);
                self.rcv_nxt = self.rcv_nxt.wrapping_add(take as u32);
                if fin && take == fresh.len() {
                    self.guest_fin = true;
                    self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
                }
            }
            if !self.flush_to_host() {
                return self.reset(inner, out);
            }
            self.ack(inner, out);
        }
        self.transmit(inner, out);
    }

    fn established(&mut self, header: &TcpHeader) {
        self.state = TcpState::Established;
        self.snd_una = self.iss.wrapping_add(1);
        self.snd_nxt = self.snd_una;
        self.snd_wnd = u32::from(header.window);
        (self.rto_at, self.rto_ms, self.retries) = (None, TCP_RTO_MS, 0);
    }

    /// Housekeeping between segments. True when anything moved.
    fn pump(&mut self, inner: &mut TcpInner, out: &mut Vec<Vec<u8>>) -> bool {
        let mut busy = false;
        let before = self.to_host.len();
        if !self.flush_to_host() {
            self.reset(inner, out);
            return true;
        }
        busy |= self.to_host.len() != before;
        // The guest was told a small window and there is room again.
        if self.state == TcpState::Established && self.window() >= self.adv_wnd + TCP_WINDOW_UPDATE {
            self.ack(inner, out);
        }
        if self.state == TcpState::Established && !self.host_eof && self.out.len() < TCP_BUF {
            let mut buf = [0u8; 16 << 10];
            let room = (TCP_BUF - self.out.len()).min(buf.len());
            match self.host.read(&mut buf[..room]) {
                Ok(0) => {
                    self.host_eof = true;
                    busy = true;
                }
                Ok(n) => {
                    self.out.extend(&buf[..n]);
                    busy = true;
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(_) => {
                    self.reset(inner, out);
                    return true;
                }
            }
        }
        busy |= self.transmit(inner, out);
        if self.rto_at.is_some_and(|at| Instant::now() >= at) {
            self.retransmit(inner, out);
            busy = true;
        }
        // Both sides have said all they had and heard all of it.
        if self.fin_acked && self.guest_fin && self.host_shut {
            self.dead = true;
        }
        busy
    }
}

impl TcpBridge {
    fn new(tcp_fwd: &[(Ipv4Addr, u16, u16)], tcp_out: &[u16]) -> Result<Self, String> {
        let mut listeners = Vec::new();
        for &(bind_ip, host_port, guest_port) in tcp_fwd {
            let name = format!("--tcp-fwd {bind_ip}:{host_port}:{guest_port}");
            let listener = TcpListener::bind(SocketAddrV4::new(bind_ip, host_port)).map_err(|e| format!("{name}: {e}"))?;
            listener.set_nonblocking(true).map_err(|e| format!("{name}: {e}"))?;
            listeners.push((listener, guest_port));
        }
        let salt = std::process::id().wrapping_mul(0x85EB_CA6B) ^ std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        Ok(Self {
            listeners,
            out_ports: tcp_out.to_vec(),
            inner: Mutex::new(TcpInner { conns: Vec::new(), next_port: FIRST_NAT_PORT, ident: 0x4000, iss_salt: salt, guest_mac: NET_GUEST_MAC, scratch: Vec::new() }),
        })
    }

    fn enabled(&self) -> bool {
        !self.listeners.is_empty() || !self.out_ports.is_empty()
    }

    fn pump(&self, out: &mut Vec<Vec<u8>>) -> bool {
        let Ok(mut guard) = self.inner.lock() else { return false };
        let inner = &mut *guard;
        let mut busy = false;
        // New host clients: each gets a gateway port of its own and a SYN to the guest.
        for (listener, guest_port) in &self.listeners {
            while let Ok((host, _)) = listener.accept() {
                if host.set_nonblocking(true).is_err() {
                    continue;
                }
                let _ = host.set_nodelay(true);
                let mut port = inner.next_port;
                while self.out_ports.contains(&port) || inner.conns.iter().any(|c| c.gw_port == port && c.guest_port == *guest_port) {
                    port = if port == u16::MAX { FIRST_NAT_PORT } else { port + 1 };
                }
                inner.next_port = if port == u16::MAX { FIRST_NAT_PORT } else { port + 1 };
                let iss = inner.next_iss();
                let mut conn = TcpConn::new(host, port, *guest_port, TcpState::SynSent, iss, 0);
                conn.segment(inner, TCP_SYN, iss, &[], out);
                inner.conns.push(conn);
                busy = true;
            }
        }
        let mut conns = core::mem::take(&mut inner.conns);
        for conn in &mut conns {
            busy |= conn.pump(inner, out);
        }
        conns.retain(|conn| !conn.dead);
        inner.conns = conns;
        busy
    }

    fn from_guest(&self, src: &Endpoint, dst: &Endpoint, header: &TcpHeader, payload: &[u8], out: &mut Vec<Vec<u8>>) {
        let Ok(mut guard) = self.inner.lock() else { return };
        let inner = &mut *guard;
        inner.guest_mac = src.mac;
        let mut conns = core::mem::take(&mut inner.conns);
        if let Some(conn) = conns.iter_mut().find(|c| c.gw_port == dst.port && c.guest_port == src.port) {
            conn.on_segment(inner, header, payload, out);
        } else if header.flags & TCP_RST == 0 {
            let syn = header.flags & (TCP_SYN | TCP_ACK) == TCP_SYN;
            // The guest connects out: to a listed port a host socket is opened first, and
            // only if somebody listens there does the guest get its SYN-ACK.
            let host = (syn && self.out_ports.contains(&dst.port))
                .then(|| TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, dst.port)), Duration::from_secs(2)).ok())
                .flatten()
                .filter(|host| host.set_nonblocking(true).is_ok());
            match host {
                Some(host) => {
                    let _ = host.set_nodelay(true);
                    let iss = inner.next_iss();
                    let mut conn = TcpConn::new(host, dst.port, src.port, TcpState::SynRcvd, iss, header.seq.wrapping_add(1));
                    conn.segment(inner, TCP_SYN | TCP_ACK, iss, &[], out);
                    conns.push(conn);
                }
                None => {
                    // Nobody's connection: refused, as a closed port answers (RFC 9293 3.10.7.1).
                    let reset = if header.flags & TCP_ACK != 0 {
                        TcpHeader { seq: header.ack, ack: 0, flags: TCP_RST, window: 0, mss: None }
                    } else {
                        let len = payload.len() as u32 + u32::from(header.flags & TCP_SYN != 0) + u32::from(header.flags & TCP_FIN != 0);
                        TcpHeader { seq: 0, ack: header.seq.wrapping_add(len), flags: TCP_RST | TCP_ACK, window: 0, mss: None }
                    };
                    out.extend(inner.frame(dst.port, src.port, &reset, &[]));
                }
            }
        }
        conns.retain(|conn| !conn.dead);
        inner.conns = conns;
    }
}
