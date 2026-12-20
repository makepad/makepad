//! Single-connection event loop. Network I/O and clocks belong to the caller.
#![forbid(unsafe_code)]
use super::space::Space;
pub use super::streams::Event;
use super::{
    crypto::{initial_keys, PacketKeys},
    invalid,
    params::TransportParams,
    recovery::Recovery,
    streams::Streams,
    tls::Tls,
    wire::{self, Frame, Header, Kind},
    Result, TlsClientConfig, TlsServerConfig,
};
use std::collections::VecDeque;

/// Chromium's datagram size until path MTU discovery, which this client does not do.
const CHROMIUM_DATAGRAM: usize = 1250;

/// A random number below `n`.
fn below(n: usize) -> Result<usize> {
    let mut draw = [0; 4];
    makepad_network::os_random(&mut draw)?;
    Ok(u32::from_ne_bytes(draw) as usize % n)
}

/// Chromium's layout of its first ClientHello, at offset zero, over two datagrams: the ends of
/// the message in one and its middle in the other, cut up, mixed with PINGs and out of order.
fn scatter(message: &[u8]) -> Result<Vec<Frame>> {
    let half = message.len().div_ceil(2);
    let head = 64 + below(32)?;
    let tail = message.len() - (half - head);
    let mut frames = Vec::new();
    for parts in [&[(0, head), (tail, message.len())][..], &[(head, tail)]] {
        let start = frames.len();
        for &(from, to) in parts {
            let mut cuts = vec![from, to];
            for _ in 0..2 + below(3)? { cuts.push(from + below(to - from)?); }
            cuts.sort_unstable();
            cuts.dedup();
            frames.extend(cuts.windows(2).map(|cut| {
                Frame::Crypto { offset: cut[0] as u64, data: message[cut[0]..cut[1]].to_vec() }
            }));
        }
        for _ in 0..3 + below(8)? { frames.push(Frame::Ping); }
        for i in (start + 1..frames.len()).rev() { frames.swap(i, start + below(i - start + 1)?); }
    }
    Ok(frames)
}

/// Pads `plain` to `size` bytes between its frames, which end at `ends`.
fn spread_padding(plain: &[u8], ends: &[usize], size: usize) -> Result<Vec<u8>> {
    let room = size - plain.len();
    let mut cuts = [0, below(room + 1)?, below(room + 1)?, room];
    cuts.sort_unstable();
    let mut runs = vec![0; ends.len() + 1];
    for cut in cuts.windows(2) { runs[below(ends.len() + 1)?] += cut[1] - cut[0]; }
    let mut out = vec![0; runs[0]];
    let mut start = 0;
    for (&end, run) in ends.iter().zip(&runs[1..]) {
        out.extend_from_slice(&plain[start..end]);
        out.resize(out.len() + run, 0);
        start = end;
    }
    Ok(out)
}

pub struct Connection {
    server: bool,
    /// A client that has the shape of Chromium's on the wire.
    chromium: bool,
    original: Vec<u8>,
    local_id: Vec<u8>,
    ids: super::ids::Ids,
    retry_id: Option<Vec<u8>>,
    retry_token: Vec<u8>,
    client_hello: Vec<u8>,
    initial_chunk: usize,
    server_id_known: bool,
    spaces: [Space; 3],
    tls: Tls,
    streams: Streams,
    recovery: Recovery,
    events: VecDeque<Event>,
    datagrams: VecDeque<Vec<u8>>,
    confirmed: bool,
    closed: bool,
    validated: bool,
    received: u64,
    transmitted: u64,
    probe: Option<usize>,
    tx_phase: bool,
    rx_phase: bool,
    phase_start: u64,
    old_rx: Option<(PacketKeys, u64)>,
    tx_phase_ack: Option<u64>,
    tx_phase_start: u64,
    next_rx: Option<PacketKeys>,
    failed_opens: u64,
    close_frame: Option<(usize, Frame)>,
}
impl Connection {
    pub fn take_session_tickets(&mut self) -> Vec<makepad_os_net::tls13::TlsSessionTicket> {
        std::mem::take(&mut self.tls.received_tickets)
    }

    pub fn client(cfg: TlsClientConfig, params: TransportParams) -> Result<Self> {
        let mut odcid = vec![0; 8];
        makepad_network::os_random(&mut odcid)?;
        let mut scid = Vec::new();
        if cfg.hello_profile != makepad_os_net::tls13::TlsHelloProfile::Chromium {
            scid.resize(8, 0);
            makepad_network::os_random(&mut scid)?;
        }
        let encoded = params.encode_client(&scid, cfg.hello_profile)?;
        let tls = Tls::client(cfg, encoded)?;
        Ok(Self::new(false, odcid.clone(), scid, odcid, params, tls))
    }
    /// Accept an Initial datagram on a new path. Its payload is processed by receive.
    pub fn accept(datagram: &[u8], cfg: TlsServerConfig, params: TransportParams) -> Result<Self> {
        Self::accept_initial(datagram, cfg, params, None)
    }
    /// The listener has validated the Retry token and recovered the original DCID.
    pub fn accept_after_retry(
        datagram: &[u8],
        cfg: TlsServerConfig,
        params: TransportParams,
        original: &[u8],
    ) -> Result<Self> {
        if !(8..=20).contains(&original.len()) {
            return Err(invalid("invalid original CID"));
        }
        Self::accept_initial(datagram, cfg, params, Some(original))
    }
    fn accept_initial(
        datagram: &[u8],
        cfg: TlsServerConfig,
        params: TransportParams,
        original: Option<&[u8]>,
    ) -> Result<Self> {
        let h = Header::parse(datagram, 0)?;
        if h.kind != Kind::Initial || datagram.len() < 1200 || original.is_none() && h.dcid.len() < 8 {
            return Err(invalid("invalid first Initial"));
        }
        let (client, _) = initial_keys(h.dcid);
        client.open(&datagram[..h.packet_len], h.pn_offset, 0)?;
        let mut scid = vec![0; 8];
        makepad_network::os_random(&mut scid)?;
        let tls =
            Tls::server(cfg, params.encode_server(&scid, original.unwrap_or(h.dcid), original.map(|_| h.dcid))?)?;
        let mut c = Self::new(true, h.dcid.to_vec(), scid, h.scid.to_vec(), params, tls);
        if let Some(id) = original {
            c.original = id.to_vec();
            c.retry_id = Some(h.dcid.to_vec());
            c.validated = true;
        }
        Ok(c)
    }
    fn new(
        server: bool,
        original: Vec<u8>,
        local_id: Vec<u8>,
        remote_id: Vec<u8>,
        p: TransportParams,
        tls: Tls,
    ) -> Self {
        let (c, s) = initial_keys(&original);
        let mut spaces: [Space; 3] = Default::default();
        spaces[0].keys = Some(if server { (s, c) } else { (c, s) });
        let chromium = tls.chromium();
        let mut conn = Self {
            server,
            chromium,
            original,
            ids: super::ids::Ids::new(local_id.clone(), remote_id),
            retry_id: None,
            retry_token: Vec::new(),
            client_hello: Vec::new(),
            initial_chunk: 1024,
            local_id,
            server_id_known: server,
            spaces,
            tls,
            streams: Streams::new(server, p),
            recovery: if chromium { Recovery::new(CHROMIUM_DATAGRAM, 1) } else { Recovery::default() },
            events: Default::default(),
            datagrams: Default::default(),
            confirmed: false,
            closed: false,
            validated: !server,
            received: 0,
            transmitted: 0,
            probe: None,
            tx_phase: false,
            rx_phase: false,
            phase_start: 0,
            old_rx: None,
            tx_phase_ack: None,
            tx_phase_start: 0,
            next_rx: None,
            failed_opens: 0,
            close_frame: None,
        };
        conn.sync_tls();
        conn
    }
    fn sync_tls(&mut self) {
        for (i, tx, rx) in self.tls.keys.drain(..) {
            self.spaces[i].keys = Some((tx, rx));
        }
        for (i, msg) in self.tls.writes.drain(..) {
            let first = !self.server && i == 0 && !self.server_id_known;
            if first {
                self.client_hello.extend(&msg);
            }
            let s = &mut self.spaces[i];
            // Beyond this each half might not fit its datagram, and the plain chunks do.
            if self.chromium && first && (1024..2300).contains(&msg.len()) {
                if let Ok(frames) = scatter(&msg) {
                    s.pending.extend(frames);
                    s.tx_offset += msg.len() as u64;
                    continue;
                }
            }
            let chunk = if !self.server && i == 0 { self.initial_chunk } else { 1024 };
            for data in msg.chunks(chunk) {
                s.pending.push_back(Frame::Crypto { offset: s.tx_offset, data: data.to_vec() });
                s.tx_offset += data.len() as u64;
            }
        }
        if let Some(p) = self.tls.peer.take() {
            self.recovery.max_ack_delay = p.max_ack_delay;
            self.ids.initial_token(p.reset_token);
            self.streams.peer = p;
        }
    }
    pub fn recovery(&self) -> &Recovery {
        &self.recovery
    }
    /// After exhausting transmit, wait for input, application work or this deadline.
    pub(crate) fn next_deadline(&self, now: u64) -> Option<u64> {
        let pending = self.spaces.iter().any(|s| s.keys.is_some() && !s.pending.is_empty())
            || self.connected() && (!self.datagrams.is_empty() || self.streams.has_pending());
        self.recovery.next_deadline(now, pending)
    }
    pub fn is_server(&self) -> bool {
        self.server
    }
    pub fn connected(&self) -> bool {
        self.tls.complete() && !self.closed
    }
    pub fn closed(&self) -> bool {
        self.closed
    }
    pub fn negotiated_tls_suite(&self) -> Option<u16> {
        self.tls.complete().then(|| self.tls.suite().code())
    }

    pub fn peer_max_idle_timeout_ms(&self) -> u64 { self.streams.peer.max_idle_timeout }
    pub fn local_max_idle_timeout_ms(&self) -> u64 { self.streams.local.max_idle_timeout }

    pub fn send_ping(&mut self) -> Result<()> {
        self.ready()?;
        self.spaces[2].pending.push_back(Frame::Ping);
        Ok(())
    }

    fn ready(&self) -> Result<()> {
        if self.connected() {
            Ok(())
        } else {
            Err(std::io::ErrorKind::NotConnected.into())
        }
    }
    pub fn open_stream(&mut self, uni: bool) -> Result<u64> {
        self.ready()?;
        let result = self.streams.open(uni);
        if result.is_err() {
            if let Some(f) = self.streams.blocked_streams(uni) {
                self.spaces[2].pending.push_back(f);
            }
        }
        result
    }
    pub fn send_stream(&mut self, id: u64, data: &[u8], fin: bool) -> Result<()> {
        self.ready()?;
        self.streams.write(id, data, fin)
    }
    pub fn reset_stream(&mut self, id: u64, code: u64) -> Result<()> {
        self.ready()?;
        if code > wire::MAX_VARINT {
            return Err(invalid("stream error code overflow"));
        }
        if let Some(f) = self.streams.reset(id, code)? {
            self.spaces[2].pending.push_back(f);
            self.consumed(id, 0, false);
        }
        Ok(())
    }
    pub fn stop_sending(&mut self, id: u64, code: u64) -> Result<()> {
        self.ready()?;
        if code > wire::MAX_VARINT {
            return Err(invalid("stream error code overflow"));
        }
        if !self.streams.stop(id)? {
            return Ok(());
        }
        self.spaces[2].pending.push_back(Frame::StopSending { id, code });
        Ok(())
    }
    pub fn send_datagram(&mut self, data: &[u8]) -> Result<()> {
        self.ready()?;
        let mut len = Vec::new();
        wire::put(&mut len, data.len() as u64)?;
        let n = 1 + len.len() + data.len();
        if n as u64 > self.streams.peer.datagram_size || n + 1 + self.ids.current_peer.len() + 4 + 16 > self.recovery.datagram {
            return Err(invalid("datagram exceeds peer or path limit"));
        }
        self.datagrams.push_back(data.to_vec());
        Ok(())
    }
    pub fn next_event(&mut self) -> Option<Event> {
        let e = self.pop_event()?;
        match &e {
            Event::Stream { id, data, fin } => self.consumed(*id, data.len() as u64, *fin),
            Event::Reset { id, .. } => self.consumed(*id, 0, true),
            _ => {}
        }
        Some(e)
    }
    pub(crate) fn pop_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }
    pub(crate) fn consumed(&mut self, id: u64, bytes: u64, fin: bool) {
        self.streams.credit(id, bytes, fin, &mut self.spaces[2].pending);
    }
    pub(crate) fn datagram_support(&self) -> (bool, bool) {
        (self.streams.local.datagram_size != 0, self.streams.peer.datagram_size != 0)
    }
    pub(crate) fn send_finished(&mut self, id: u64) -> Result<bool> {
        self.streams.send_finished(id)
    }
    pub fn update_keys(&mut self) -> Result<()> {
        if !self.confirmed || self.tx_phase_ack.is_some() {
            return Err(invalid("key update awaiting confirmation"));
        }
        self.rotate_tx()?;
        self.spaces[2].pending.push_back(Frame::Ping);
        Ok(())
    }
    fn rotate_tx(&mut self) -> Result<()> {
        let (tx, _) = self.spaces[2].keys.as_mut().ok_or_else(|| invalid("missing application keys"))?;
        *tx = tx.updated();
        self.tx_phase = !self.tx_phase;
        self.tx_phase_start = self.recovery.number(2);
        self.tx_phase_ack = Some(self.tx_phase_start);
        Ok(())
    }
    fn discard(&mut self, i: usize) {
        self.spaces[i] = Space::default();
        self.recovery.discard(i);
    }
    pub fn receive(&mut self, now: u64, datagram: &[u8]) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.received = self.received.saturating_add(datagram.len() as u64);
        let mut rest = datagram;
        let mut authenticated = false;
        while !rest.is_empty() {
            let Ok(h) = Header::parse_with_grease(rest, self.local_id.len(), self.streams.local.grease_quic_bit) else { break };
            let packet = &rest[..h.packet_len];
            rest = &rest[h.packet_len..];
            if h.kind == Kind::Retry {
                self.receive_retry(&h, packet)?;
                continue;
            }
            let i = match h.kind {
                Kind::Initial => 0,
                Kind::Handshake => 1,
                Kind::OneRtt => 2,
                _ => continue,
            };
            if self.server && i == 0 && datagram.len() < 1200
                || !self.ids.accepts(h.dcid)
                    && !(i == 0 && self.server && h.dcid == self.retry_id.as_deref().unwrap_or(&self.original))
            {
                continue;
            }
            if i < 2 && self.server_id_known && h.scid != self.ids.initial_peer {
                continue;
            }
            if i == 2 && !self.connected() {
                continue;
            }
            let space = &self.spaces[i];
            let Some((_, rx)) = &space.keys else { continue };
            let expected = space.next_expected;
            let mut advanced = false;
            let mut previous = false;
            if self.old_rx.as_ref().is_some_and(|(_, until)| now > *until) {
                self.old_rx = None;
            }
            let alternate = i == 2
                && packet.get(h.pn_offset..).is_some_and(|tail| {
                    tail.len() >= 20
                        && ((packet[0] ^ rx.mask(tail[4..20].try_into().unwrap())[0]) & 4 != 0) != self.rx_phase
                });
            let opened = if alternate {
                let older = self
                    .old_rx
                    .as_ref()
                    .and_then(|(old, _)| old.open(packet, h.pn_offset, expected).ok())
                    .filter(|(pn, _, _)| *pn < self.phase_start);
                if let Some(ok) = older {
                    previous = true;
                    Some(ok)
                } else {
                    let next = self.next_rx.get_or_insert_with(|| rx.updated());
                    let result =
                        next.open(packet, h.pn_offset, expected).ok().filter(|(pn, _, _)| *pn >= expected);
                    advanced = result.is_some();
                    result
                }
            } else {
                rx.open(packet, h.pn_offset, expected).ok()
            };
            let Some((pn, first, plain)) = opened else {
                // Conservative across the negotiated AEADs, RFC 9001 section 6.6.
                self.failed_opens += 1;
                if self.failed_opens >= 1 << 36 {
                    return self.fail(invalid("QUIC AEAD integrity limit"));
                }
                continue;
            };
            authenticated = true;
            if first & if i == 2 { 0x18 } else { 0x0c } != 0 || plain.is_empty() {
                return self.fail(invalid("invalid authenticated QUIC header or payload"));
            }
            if advanced {
                let rx = &mut self.spaces[2].keys.as_mut().unwrap().1;
                self.old_rx = Some((
                    std::mem::replace(rx, self.next_rx.take().unwrap()),
                    now.saturating_add(self.recovery.pto(2).saturating_mul(3)),
                ));
                self.rx_phase = !self.rx_phase;
                self.phase_start = pn;
                if self.rx_phase != self.tx_phase {
                    self.rotate_tx()?;
                }
            } else if i == 2 && !previous {
                self.phase_start = self.phase_start.min(pn);
            }
            if !self.server_id_known && i == 0 {
                if !self.retry_token.is_empty() {
                    self.initial_chunk = match self.initial_chunk_for(h.scid, &self.retry_token) {
                        Ok(c) => c,
                        Err(e) => return self.fail(e),
                    };
                }
                self.ids.first_peer(h.scid);
                self.client_hello.clear();
                self.server_id_known = true;
            }
            if !self.spaces[i].record(pn) {
                continue;
            }
            if self.server && i == 1 && self.spaces[0].keys.is_some() {
                self.validated = true;
                self.discard(0);
            }
            let mut bytes = plain.as_slice();
            let mut eliciting = false;
            while !bytes.is_empty() {
                let before = bytes.len();
                let f = match Frame::decode(&mut bytes) {
                    Ok(f) => f,
                    Err(e) => return self.fail(e),
                };
                if matches!(f, Frame::Datagram(_))
                    && (before - bytes.len()) as u64 > self.streams.local.datagram_size
                {
                    return self.fail(invalid("unnegotiated DATAGRAM size"));
                }
                eliciting |= f.ack_eliciting();
                if let Err(e) = self.frame(i, now, h.dcid, f) {
                    return self.fail(e);
                }
                if self.closed {
                    return Ok(());
                }
            }
            self.spaces[i].ack |= eliciting;
        }
        if !authenticated && self.ids.reset(datagram) {
            self.closed = true;
            self.events.push_back(Event::Closed { code: 0, reason: b"stateless reset".to_vec() });
        }
        Ok(())
    }
    fn initial_chunk_for(&self, dcid: &[u8], token: &[u8]) -> Result<usize> {
        let mtu = self.recovery.datagram;
        let header = wire::header(Kind::Initial, dcid, &self.local_id, token, 0, 4, mtu, false)?;
        mtu.checked_sub(header.len() + 16 + 17)
            .filter(|n| *n > 0)
            .map(|n| n.min(1024))
            .ok_or_else(|| invalid("Retry token does not fit an Initial"))
    }
    fn receive_retry(&mut self, h: &Header<'_>, packet: &[u8]) -> Result<()> {
        if self.server
            || self.server_id_known
            || self.retry_id.is_some()
            || h.dcid != self.local_id
            || h.scid == self.original
            || h.token.is_empty()
        {
            return Ok(());
        }
        let tag = super::crypto::retry_tag(&self.original, &packet[..h.pn_offset])?;
        if !makepad_os_net::crypto::constant_time_eq(&tag, &packet[h.pn_offset..]) {
            return Ok(());
        }
        let chunk = self.initial_chunk_for(h.scid, h.token)?;
        self.initial_chunk = chunk;
        self.discard(0);
        let s = &mut self.spaces[0];
        s.keys = Some(initial_keys(h.scid));
        for data in self.client_hello.chunks(chunk) {
            s.pending.push_back(Frame::Crypto { offset: s.tx_offset, data: data.to_vec() });
            s.tx_offset += data.len() as u64;
        }
        self.retry_token = h.token.to_vec();
        self.retry_id = Some(h.scid.to_vec());
        self.ids.current_peer = h.scid.to_vec();
        Ok(())
    }
    pub fn issue_connection_id(&mut self) -> Result<()> {
        self.ready()?;
        if self.local_id.is_empty() {
            return Err(invalid("cannot issue a connection ID on a zero-length CID path"));
        }
        let f = self.ids.issue(self.streams.peer.active_cid_limit, self.local_id.len())?;
        self.spaces[2].pending.push_back(f);
        Ok(())
    }
    /// Queue an application CONNECTION_CLOSE for the next transmit call.
    pub fn close(&mut self, code: u64, reason: &[u8]) -> Result<()> {
        self.ready()?;
        if reason.len() > self.recovery.datagram {
            return Err(invalid("close reason too long"));
        }
        let f = Frame::Close { code, frame: None, reason: reason.to_vec() };
        let mut bytes = Vec::new();
        f.encode(&mut bytes)?;
        if bytes.len() + 1 + self.ids.current_peer.len() + 4 + 16 > self.recovery.datagram {
            return Err(invalid("close reason too long"));
        }
        self.close_frame = Some((2, f));
        self.closed = true;
        Ok(())
    }
    fn fail<T>(&mut self, e: std::io::Error) -> Result<T> {
        let i = if self.connected() {
            2
        } else if self.spaces[1].keys.is_some() {
            1
        } else {
            0
        };
        self.close_frame = Some((i, Frame::Close { code: 0xa, frame: Some(0), reason: Vec::new() }));
        self.closed = true;
        Err(e)
    }
    fn frame(&mut self, i: usize, now: u64, packet_dcid: &[u8], f: Frame) -> Result<()> {
        use Frame::*;
        if i != 2 && !matches!(f, Padding | Ping | Ack { .. } | Crypto { .. } | Close { frame: Some(_), .. }) {
            return Err(invalid("frame in wrong packet space"));
        }
        match f {
            Ack { delay, ranges, .. } => {
                let delay = delay.saturating_mul(1 << self.streams.peer.ack_delay_exponent) / 1000;
                let retry = self.recovery.ack(i, now, &ranges, delay)?;
                if i == 2 && self.tx_phase_ack.is_some_and(|p| ranges[0].1 >= p) {
                    self.tx_phase_ack = None;
                }
                self.spaces[i].pending.extend(retry);
            }
            Crypto { offset, data } => {
                let s = &mut self.spaces[i];
                if offset.saturating_add(data.len() as u64) > s.crypto.read.saturating_add(16 * 1024 * 1024 + 4) {
                    return Err(invalid("TLS reassembly limit exceeded"));
                }
                s.crypto.insert(offset, &data)?;
                s.handshake_buf.extend(s.crypto.drain());
                loop {
                    let b = &self.spaces[i].handshake_buf;
                    if b.len() < 4 {
                        break;
                    }
                    let n = (b[1] as usize) << 16 | (b[2] as usize) << 8 | b[3] as usize;
                    if b.len() < 4 + n {
                        break;
                    }
                    let before = self.tls.complete();
                    self.tls.receive(
                        i,
                        &b[..4 + n],
                        &self.ids.initial_peer,
                        &self.original,
                        self.retry_id.as_deref(),
                    )?;
                    self.spaces[i].handshake_buf.drain(..4 + n);
                    self.sync_tls();
                    if !before && self.tls.complete() {
                        self.events.push_back(Event::Connected);
                        if self.server {
                            self.confirmed = true;
                            self.spaces[2].pending.push_back(HandshakeDone);
                            self.discard(1);
                        }
                    }
                }
            }
            Stream { id, offset, fin, data } => {
                if let Some(e) = self.streams.receive(id, offset, data, fin, None)? {
                    // A read batch can include many packets for the same
                    // byte stream. Join only adjacent, still undelivered data.
                    match (self.events.back_mut(), e) {
                        (Some(Event::Stream { id: last, data: buf, fin: done }), Event::Stream { id, data, fin }) if *last == id => {
                            buf.extend(data);
                            *done = fin;
                        }
                        (_, event) => self.events.push_back(event),
                    }
                }
            }
            ResetStream { id, code, size } => {
                if let Some(e) = self.streams.receive(id, size, Vec::new(), true, Some(code))? {
                    self.events.push_back(e);
                }
            }
            StopSending { id, code } => {
                self.streams.observe_peer_control(id)?;
                if let Some(reset) = self.streams.reset(id, code)? {
                    self.spaces[i].pending.push_back(reset);
                    self.consumed(id, 0, false);
                    self.events.push_back(Event::Stopped { id, code });
                }
            }
            MaxData(n) => self.streams.peer.max_data = self.streams.peer.max_data.max(n),
            MaxStreamData(id, n) => {
                self.streams.observe_peer_control(id)?;
                self.streams.max_stream_data(id, n)?;
            }
            DataBlocked(n) if n < self.streams.local.max_data => {
                self.spaces[i].pending.push_back(MaxData(self.streams.local.max_data))
            }
            StreamDataBlocked(id, n) => {
                let limit = self.streams.receive_limit(id)?;
                if n < limit {
                    self.spaces[i].pending.push_back(MaxStreamData(id, limit));
                }
            }
            StreamsBlocked { uni, max } => {
                let limit = if uni { self.streams.local.uni_streams } else { self.streams.local.bidi_streams };
                if max < limit {
                    self.spaces[i].pending.push_back(MaxStreams { uni, max: limit });
                }
            }
            MaxStreams { uni, max } => {
                let p = if uni { &mut self.streams.peer.uni_streams } else { &mut self.streams.peer.bidi_streams };
                *p = (*p).max(max);
            }
            NewConnectionId { seq, retire, cid, token } => self.ids.receive(
                seq,
                retire,
                cid,
                token,
                self.streams.local.active_cid_limit,
                &mut self.spaces[i].pending,
            )?,
            RetireConnectionId(seq) => {
                if self.ids.retire(seq, packet_dcid)? {
                    self.issue_connection_id()?;
                }
            }
            PathChallenge(v) => self.spaces[i].pending.push_back(PathResponse(v)),
            Datagram(v) => self.events.push_back(Event::Datagram(v)),
            HandshakeDone if self.server => return Err(invalid("client sent HANDSHAKE_DONE")),
            HandshakeDone => {
                self.confirmed = true;
                self.discard(1);
            }
            Close { code, reason, .. } => {
                self.closed = true;
                self.events.push_back(Event::Closed { code, reason });
            }
            NewToken(v) if self.server || v.is_empty() => return Err(invalid("invalid NEW_TOKEN")),
            NewToken(v) => self.events.push_back(Event::NewToken(v)),
            _ => {}
        }
        Ok(())
    }
    // MTU accounting and final encoding use the same packet space and connection IDs.
    fn tx_header(&self, space: usize, pn: u64, pn_len: usize, sealed_len: usize, phase: bool) -> Result<Vec<u8>> {
        let kind = [Kind::Initial, Kind::Handshake, Kind::OneRtt][space];
        let token = if space == 0 && !self.server { self.retry_token.as_slice() } else { &[] };
        wire::header(kind, &self.ids.current_peer, &self.local_id, token, pn, pn_len, sealed_len, phase)
    }

    /// Emit one UDP datagram. Call repeatedly until None, then on input or timer ticks.
    pub fn transmit(&mut self, now: u64) -> Result<Option<Vec<u8>>> {
        let mtu = self.recovery.datagram;
        if (self.closed && self.close_frame.is_none())
            || !self.validated && self.transmitted.saturating_add(mtu as u64) > self.received.saturating_mul(3)
        {
            return Ok(None);
        }
        if let Some((i, close)) = self.close_frame.take() {
            let pn = self.recovery.number(i);
            let mut plain = Vec::new();
            close.encode(&mut plain)?;
            if i == 0 && !self.server {
                let len = self.tx_header(i, pn, 4, mtu, false)?.len();
                plain.resize(mtu - len - 16, 0);
            }
            let h = self.tx_header(i, pn, 4, plain.len() + 16, self.tx_phase)?;
            return self.spaces[i].keys.as_ref().unwrap().0.seal(h, pn, &plain).map(Some);
        }
        // At this path MTU, 2^23 packets/key is conservative for AES-GCM.
        if self.connected() && self.recovery.number(2) - self.tx_phase_start >= (1 << 23) - 1 {
            if self.update_keys().is_err() {
                return self.fail(invalid("QUIC AEAD confidentiality limit"));
            }
        }
        if let Some((i, frames, probe)) = self.recovery.timeout(now) {
            let q = &mut self.spaces[i].pending;
            for f in frames.into_iter().rev() {
                q.push_front(f);
            }
            if probe {
                self.probe = Some(i);
            }
        }
        for i in 0..3 {
            if self.spaces[i].keys.is_none() {
                continue;
            }
            let can = self.recovery.available(now) || self.probe == Some(i);
            let pn = self.recovery.number(i);
            // One byte tells the first packet numbers apart (RFC 9000 §17.1), as Chromium has it.
            let pn_len = if self.chromium && i == 0 && pn < 128 { 1 } else { 4 };
            let header_len = self.tx_header(i, pn, pn_len, mtu, false)?.len();
            let budget = mtu - header_len - 16;
            let mut frames = Vec::new();
            let mut plain = Vec::new();
            let mut ends = Vec::new();
            if self.spaces[i].ack && !self.spaces[i].received.is_empty() {
                let ack = self.spaces[i].acknowledgment();
                ack.encode(&mut plain)?;
                ends.push(plain.len());
                self.spaces[i].ack = false;
            }
            if can {
                let pending = &mut self.spaces[i].pending;
                while let Some(f) = pending.front() {
                    if !self.streams.retransmit(f) {
                        pending.pop_front();
                        continue;
                    }
                    let n = plain.len();
                    f.encode(&mut plain)?;
                    if plain.len() > budget {
                        plain.truncate(n);
                        break;
                    }
                    ends.push(plain.len());
                    frames.push(pending.pop_front().unwrap());
                }
                if i == 2 && self.connected() && frames.is_empty() && plain.is_empty() {
                    let f = if let Some(d) = self.datagrams.pop_front() {
                        Some(Frame::Datagram(d))
                    } else {
                        self.streams.next_frame()
                    };
                    if let Some(f) = f {
                        f.encode(&mut plain)?;
                        if let Frame::Stream { id, fin: true, .. } = f {
                            self.streams.credit(id, 0, false, &mut self.spaces[2].pending);
                        }
                        frames.push(f);
                    }
                }
            }
            if plain.is_empty() {
                continue;
            }
            let pad = i == 0 && (!self.server || !frames.is_empty())
                || frames.iter().any(|f| matches!(f, Frame::PathResponse(_) | Frame::PathChallenge(_)));
            if pad && self.chromium && frames.iter().any(|f| matches!(f, Frame::Crypto { .. })) {
                plain = spread_padding(&plain, &ends, budget)?;
            } else if pad {
                plain.resize(budget, 0);
            }
            let header = self.tx_header(i, pn, pn_len, plain.len() + 16, self.tx_phase)?;
            let packet = self.spaces[i].keys.as_ref().unwrap().0.seal(header, pn, &plain)?;
            let tracked = pad || !frames.is_empty();
            self.recovery.sent(i, now, packet.len(), frames, tracked);
            if self.probe == Some(i) {
                self.probe = None;
            }
            self.transmitted = self.transmitted.saturating_add(packet.len() as u64);
            if !self.server && i == 1 && self.spaces[0].keys.is_some() {
                self.discard(0);
            }
            return Ok(Some(packet));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};

    #[test]
    fn only_adjacent_unread_bytes_share_a_stream_event() -> Result<()> {
        let config = TlsClientConfig::pinned(Some("localhost".into()), [1; 32]);
        let mut c = Connection::client(config, TransportParams::browser())?;
        let part = |id, offset, data: &[u8], fin| Frame::Stream { id, offset, data: data.to_vec(), fin };
        c.frame(2, 0, &[], part(3, 0, b"a", false))?;
        c.frame(2, 0, &[], part(3, 1, b"b", false))?;
        c.frame(2, 0, &[], part(7, 0, b"x", false))?;
        c.frame(2, 0, &[], part(3, 3, b"d", true))?;
        c.frame(2, 0, &[], part(3, 1, b"bc", false))?;
        assert_eq!(c.next_event(), Some(Event::Stream { id: 3, data: b"ab".to_vec(), fin: false }));
        assert_eq!(c.next_event(), Some(Event::Stream { id: 7, data: b"x".to_vec(), fin: false }));
        assert_eq!(c.next_event(), Some(Event::Stream { id: 3, data: b"cd".to_vec(), fin: true }));
        assert_eq!(c.next_event(), None);
        c.frame(2, 1, &[], part(7, 1, b"y", false))?;
        c.frame(2, 1, &[], part(7, 2, b"", true))?;
        assert_eq!(c.next_event(), Some(Event::Stream { id: 7, data: b"y".to_vec(), fin: true }));
        assert_eq!(c.next_event(), None);
        Ok(())
    }

    #[test]
    fn quic_tls_psk_resumption_round_trip() -> Result<()> {
        let key = p256_key_from_secret(&[7; 32]).unwrap();
        let cert = build_p256_x509_cert(&key, "localhost", None);
        let client_cfg = TlsClientConfig::pinned(Some("localhost".into()), sha256(&cert));
        let server_cfg = TlsServerConfig { key_x963: key, cert_der: cert };
        let tickets = std::sync::Arc::default();
        let mut server_ticket = None;
        for resumed in [false, true] {
            let mut cfg = client_cfg.clone();
            let (store, cache_key) = crate::tls_stream::session("localhost", 443, &mut cfg, &tickets, true).unwrap();
            assert_eq!(cfg.resumption_ticket.is_some(), resumed);
            let mut client = Connection::client(cfg, TransportParams::browser())?;
            let initial = client.transmit(0)?.unwrap();
            let mut server = Connection::accept(&initial, server_cfg.clone(), TransportParams::browser())?;
            server.tls.force_suite = Some(super::super::crypto::Suite::Aes256);
            server.tls.server_ticket = server_ticket.take();
            if resumed { server.tls.prefer_group = Some(23); }
            server.receive(0, &initial)?;
            let mut now = 1;
            let mut transfer = |client: &mut Connection, server: &mut Connection| -> Result<()> {
                assert!(now < 3000, "QUIC handshake or stream stalled");
                while let Some(packet) = server.transmit(now)? { client.receive(now, &packet)?; }
                while let Some(packet) = client.transmit(now)? { server.receive(now, &packet)?; }
                now += 1;
                Ok(())
            };
            while !client.connected() || !server.connected() { transfer(&mut client, &mut server)?; }
            assert_eq!((client.tls.resumed, server.tls.resumed), (resumed, resumed));
            if !resumed {
                server_ticket = Some(server.tls.issue_test_ticket()?);
                server.sync_tls();
                let mut client_ticket = None;
                while client_ticket.is_none() {
                    transfer(&mut client, &mut server)?;
                    client_ticket = client.take_session_tickets().pop();
                }
                let ticket = client_ticket.as_ref().unwrap();
                assert_eq!(ticket.alpn.as_deref(), Some(b"h3".as_slice()));
                assert_eq!(ticket.psk, server_ticket.as_ref().unwrap().psk);
                store.put(cache_key, client_ticket.unwrap());
                let mut tcp = client_cfg.clone();
                crate::tls_stream::session("localhost", 443, &mut tcp, &tickets, false).unwrap();
                assert!(tcp.resumption_ticket.is_none(), "TCP must not consume the QUIC ticket");
            } else {
                let id = client.open_stream(false)?;
                client.send_stream(id, b"ping", true)?;
                while !server.events.iter().any(|e| matches!(e, Event::Stream { .. })) { transfer(&mut client, &mut server)?; }
                assert!(server.events.contains(&Event::Stream { id, data: b"ping".to_vec(), fin: true }));
                server.send_stream(id, b"pong", true)?;
                while !client.events.iter().any(|e| matches!(e, Event::Stream { .. })) { transfer(&mut client, &mut server)?; }
                assert!(client.events.contains(&Event::Stream { id, data: b"pong".to_vec(), fin: true }));
            }
        }
        Ok(())
    }

    /// Chrome 158: two 1250-byte Initials at once, numbered from one, with the ClientHello in
    /// pieces between PINGs and padding. Losing one costs a probe, not one per piece.
    #[test]
    fn chromium_scatters_its_hello_over_two_datagrams() -> Result<()> {
        let key = p256_key_from_secret(&[7; 32]).unwrap();
        let cert = build_p256_x509_cert(&key, "localhost", None);
        let profile = makepad_os_net::tls13::TlsHelloProfile::Chromium;
        for lost in [None, Some(0), Some(1)] {
            let mut cfg = TlsClientConfig::pinned(Some("localhost".into()), sha256(&cert));
            cfg.hello_profile = profile;
            let mut client = Connection::client(cfg, TransportParams::browser_for_profile(profile))?;
            let mut flight = Vec::new();
            while let Some(packet) = client.transmit(0)? { flight.push(packet); }
            assert_eq!(flight.iter().map(Vec::len).collect::<Vec<_>>(), [1250, 1250]);
            let mut offsets = Vec::new();
            let mut pings = 0;
            for (i, packet) in flight.iter().enumerate() {
                let h = Header::parse(packet, 0)?;
                assert_eq!((h.dcid.len(), h.scid.len()), (8, 0));
                let (pn, first, plain) = initial_keys(h.dcid).0.open(packet, h.pn_offset, 0)?;
                assert_eq!((pn, first & 3), (i as u64 + 1, 0));
                let mut rest = plain.as_slice();
                while !rest.is_empty() {
                    match Frame::decode(&mut rest)? {
                        Frame::Crypto { offset, .. } => offsets.push(offset),
                        Frame::Ping => pings += 1,
                        f => assert_eq!(f, Frame::Padding),
                    }
                }
            }
            assert!(pings >= 6);
            assert!(offsets.len() >= 4 && !offsets.is_sorted());

            if let Some(i) = lost { flight.remove(i); }
            let server_cfg = TlsServerConfig { cert_der: cert.clone(), key_x963: key };
            let mut server = Connection::accept(&flight[0], server_cfg, TransportParams::browser())?;
            for packet in &flight { server.receive(1, packet)?; }
            let mut done = None;
            for now in 2..4000 {
                while let Some(p) = server.transmit(now)? { client.receive(now, &p)?; }
                while let Some(p) = client.transmit(now)? { server.receive(now, &p)?; }
                if client.connected() && server.connected() { done = Some(now); break; }
            }
            let done = done.expect("handshake completes");
            assert!(if lost.is_none() { done < 50 } else { done < 1500 }, "{lost:?} took {done} ms");
        }
        Ok(())
    }

    #[test]
    fn long_retry_token_leaves_room_for_both_client_hellos() -> Result<()> {
        let key = p256_key_from_secret(&[7; 32]).unwrap();
        let cert = build_p256_x509_cert(&key, "localhost", None);
        let mut client = Connection::client(TlsClientConfig::pinned(None, sha256(&cert)), TransportParams::browser())?;
        let initial = client.transmit(0)?.unwrap();
        let h = Header::parse(&initial, 0)?;
        let token = vec![1; 1080];
        let mut retry = wire::header(Kind::Retry, h.scid, b"r", &token, 0, 1, 0, false)?;
        retry.extend(super::super::crypto::retry_tag(h.dcid, &retry)?);
        client.receive(1, &retry)?;
        let first_chunk = client.initial_chunk;
        assert!(first_chunk < 256);
        let second = client.transmit(100)?.expect("paced Retry Initial");
        let cfg = TlsServerConfig { cert_der: cert, key_x963: key };
        let mut server = Connection::accept_after_retry(&second, cfg, TransportParams::browser(), h.dcid)?;
        server.tls.prefer_group = Some(23);
        server.receive(100, &second)?;
        for now in 101..3000 {
            while let Some(p) = client.transmit(now)? { server.receive(now, &p)?; }
            while let Some(p) = server.transmit(now)? { client.receive(now, &p)?; }
            if client.connected() && server.connected() { break; }
        }
        assert!(client.connected() && server.connected() && client.initial_chunk < first_chunk);
        Ok(())
    }
}
