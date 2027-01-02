#![forbid(unsafe_code)]
use super::{
    error::{self, headers_too_large, message_error, with_code, StreamAbort},
    frame::{self, *},
    headers::validate,
    qpack,
    webtransport::{self as wt, Session},
};
use crate::{
    quic::{invalid, Connection, Event, Result},
    H2Profile, Headers, NetError, NetLimits,
};
use makepad_os_net::tls13::TlsHelloProfile;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// RFC 9114 §8.1: peer rejected the request before processing any part of it;
/// safe to retry even for non-idempotent methods like POST.
pub const H3_REQUEST_REJECTED: u64 = 0x010b;

#[derive(Debug, PartialEq, Eq)]
pub enum H3Event {
    Settings,
    Headers { id: u64, fields: Headers },
    Data { id: u64, bytes: Vec<u8> },
    Finished(u64),
    Goaway(u64),
    CancelPush(u64),
    MaxPushId(u64),
    /// Local HTTP/3 message validation failure on a request stream.
    MessageError { id: u64, reason: &'static str },
    /// Received field section exceeded a local header limit.
    HeadersTooLarge(u64),
    Reset(u64, u64),
    Stopped(u64, u64),
    Closed(u64),
    SessionReady(Session),
    SessionClosed { id: u64, code: u32, reason: String },
    WebTransportStream { session: u64, id: u64, bytes: Vec<u8>, fin: bool },
    Datagram { session: u64, bytes: Vec<u8> },
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Prefix,
    Control,
    Encoder,
    Decoder,
    Request,
    SessionPrefix,
    WebTransport(u64),
    Ignore,
}
struct Incoming {
    limits: NetLimits,
    kind: Kind,
    buf: Vec<u8>,
    frame: Option<(u64, u64)>,
    body: Vec<u8>,
    headers: bool,
    trailers: bool,
    expected: Option<u64>,
    length: u64,
    withheld: u64,
    /// The reader returns the credit for body bytes as it takes them.
    paced: bool,
    /// Body bytes handed to such a reader, for which it has returned none yet.
    owed: u64,
    fin: bool,
    /// The QPACK insert count the field section in `body` waits for.
    blocked: Option<u64>,
}
impl Incoming {
    fn new(kind: Kind, limits: &NetLimits) -> Self {
        Self {
            limits: limits.clone(),
            kind,
            buf: Vec::new(),
            frame: None,
            body: Vec::new(),
            headers: false,
            trailers: false,
            expected: None,
            length: 0,
            withheld: 0,
            paced: false,
            owed: 0,
            fin: false,
            blocked: None,
        }
    }
}
/// One of our own critical streams. Its type goes out with its first bytes.
struct Critical {
    kind: u8,
    id: u64,
    typed: bool,
}
#[derive(Default)]
struct SendMessage {
    final_headers: bool,
    remaining: Option<u64>,
    done: bool,
    peer_done: bool,
}
pub struct H3Connection {
    settings: H3SettingsConfig,
    pub(super) header_profile: H2Profile,
    grease_stream_sent: bool,
    outgoing_critical: Vec<Critical>,
    fields: qpack::Decoder,
    /// The peer offered a QPACK table and waits for our choice of its capacity.
    capacity_due: bool,
    critical: [Option<u64>; 3],
    incoming: BTreeMap<u64, Incoming>,
    pub peer_settings: Option<BTreeMap<u64, u64>>,
    goaway: Option<u64>,
    max_push: Option<u64>,
    pending_sessions: BTreeSet<u64>,
    sessions: BTreeSet<u64>,
    capsules: BTreeMap<u64, Vec<u8>>,
    ended: BTreeSet<u64>,
    waiting: BTreeMap<u64, BTreeSet<u64>>,
    children: BTreeMap<u64, BTreeSet<u64>>,
    changed: Vec<u64>,
    local_datagrams: bool,
    peer_datagrams: bool,
    head_requests: BTreeSet<u64>,
    requests: BTreeMap<u64, SendMessage>,
    events: VecDeque<H3Event>,
    pub(super) limits: NetLimits,
}
impl Default for H3Connection {
    fn default() -> Self { Self::new(NetLimits::default()) }
}

impl H3Connection {
    pub fn new(limits: NetLimits) -> Self {
        let mut settings = H3SettingsConfig::webtransport();
        settings.max_field_section_size = Some(limits.max_head_bytes as u64);
        Self::with_settings(limits, settings)
    }
    pub fn browser(limits: NetLimits) -> Self {
        Self::browser_for_profile(limits, TlsHelloProfile::Safari)
    }
    pub fn browser_for_profile(limits: NetLimits, profile: TlsHelloProfile) -> Self {
        let (header_profile, mut settings) = if profile == TlsHelloProfile::Chromium {
            (H2Profile::Chromium, H3SettingsConfig::chromium())
        } else {
            (H2Profile::Safari, H3SettingsConfig::browser())
        };
        settings.max_field_section_size = Some(limits.max_head_bytes as u64);
        Self { header_profile, ..Self::with_settings(limits, settings) }
    }
    pub fn with_settings(limits: NetLimits, settings: H3SettingsConfig) -> Self {
        let table = usize::try_from(settings.qpack_max_table_capacity).unwrap_or(usize::MAX);
        Self {
            fields: qpack::Decoder::new(table),
            settings, limits, header_profile: H2Profile::Safari, grease_stream_sent: false,
            outgoing_critical: Vec::new(), capacity_due: false, critical: [None; 3],
            incoming: BTreeMap::new(), peer_settings: None, goaway: None, max_push: None,
            pending_sessions: BTreeSet::new(), sessions: BTreeSet::new(), capsules: BTreeMap::new(),
            ended: BTreeSet::new(), waiting: BTreeMap::new(), children: BTreeMap::new(), changed: Vec::new(),
            local_datagrams: false, peer_datagrams: false, head_requests: BTreeSet::new(),
            requests: BTreeMap::new(), events: VecDeque::new(),
        }
    }
    /// Call once TLS completes. Safe to resume when uni-stream credit arrives.
    pub fn start(&mut self, c: &mut Connection) -> Result<()> {
        (self.local_datagrams, self.peer_datagrams) = c.datagram_support();
        let chromium = self.header_profile == H2Profile::Chromium;
        // Chromium reserves its QPACK streams here and types them when they have instructions.
        let kinds = if chromium { [0, 3, 2] } else { [0, 2, 3] };
        while let Some(&kind) = kinds.get(self.outgoing_critical.len()) {
            let mut bytes = Vec::new();
            if kind == 0 {
                let mut effective = self.settings.clone();
                effective.enable_datagram &= self.local_datagrams;
                effective.enable_webtransport &= self.local_datagrams;
                bytes.extend(frame::settings_with_config(&effective)?);
                if chromium {
                    // RFC 9114 §7.2.8: a reserved frame follows SETTINGS on the control stream.
                    let seed = frame::random();
                    bytes.extend(frame::encode(grease_id(seed & u64::from(u32::MAX)), &seed.to_le_bytes()[7..])?);
                }
            }
            self.outgoing_critical.push(Critical { kind, id: c.open_stream(true)?, typed: false });
            if kind == 0 || !chromium { self.send_critical(c, kind, &bytes)?; }
        }
        if !chromium && !self.grease_stream_sent {
            if self.settings.grease.is_some() {
                match c.open_stream(true) {
                    Ok(id) => {
                        let seed = frame::random();
                        let mut bytes = Vec::new();
                        crate::quic::wire::put(&mut bytes, grease_id(seed & 0x0fff_ffff))?;
                        bytes.extend_from_slice(&seed.to_le_bytes()[4..]);
                        c.send_stream(id, &bytes, false)?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
            self.grease_stream_sent = true;
        }
        Ok(())
    }
    /// Sends on our critical stream of type `kind`. False while the peer gives no credit for it.
    fn send_critical(&mut self, c: &mut Connection, kind: u8, bytes: &[u8]) -> Result<bool> {
        let Some(stream) = self.outgoing_critical.iter_mut().find(|s| s.kind == kind) else { return Ok(false) };
        if !stream.typed {
            c.send_stream(stream.id, &[kind], false)?;
            stream.typed = true;
        }
        c.send_stream(stream.id, bytes, false)?;
        Ok(true)
    }
    fn send_feedback(&mut self, c: &mut Connection) -> Result<()> {
        if !c.connected() { return Ok(()); }
        if self.capacity_due { self.capacity_due = !self.send_critical(c, 2, &[0x20])?; }
        if self.fields.feedback.is_empty() { return Ok(()); }
        let bytes = std::mem::take(&mut self.fields.feedback);
        if !self.send_critical(c, 3, &bytes)? { self.fields.feedback = bytes; }
        Ok(())
    }
    pub fn next_event(&mut self) -> Option<H3Event> {
        self.events.pop_front()
    }
    /// The stream ID of the peer's last GOAWAY: it processes no request at or above it.
    pub fn goaway_id(&self) -> Option<u64> {
        self.goaway
    }
    fn wt_enabled(&self) -> bool {
        self.settings.enable_webtransport && self.settings.enable_datagram && self.settings.enable_connect
            && self.local_datagrams
            && self.peer_datagrams
            && self.peer_settings.as_ref().is_some_and(|p| {
                [ENABLE_WEBTRANSPORT, ENABLE_CONNECT_PROTOCOL, H3_DATAGRAM].iter().all(|k| p.get(k) == Some(&1))
            })
    }
    pub fn request(&mut self, c: &mut Connection, fields: &Headers, fin: bool) -> Result<u64> {
        self.request_with_limits(c, fields, fin, self.limits.clone())
    }
    pub(super) fn request_with_limits(&mut self, c: &mut Connection, fields: &Headers, fin: bool, limits: NetLimits) -> Result<u64> {
        if c.is_server() || self.goaway.is_some() {
            return Err(invalid("HTTP/3 connection cannot open requests"));
        }
        let desc = validate(fields, true, false)
            .map_err(|reason| std::io::Error::new(std::io::ErrorKind::InvalidData, NetError::InvalidHttp(reason)))?;
        if desc.wt && (!self.wt_enabled() || fin) {
            return Err(invalid("WebTransport CONNECT unavailable"));
        }
        if fin && desc.length.is_some_and(|n| n != 0) {
            return Err(invalid("incomplete request body"));
        }
        let b = self.header_frame(fields)?;
        let id = c.open_stream(false)?;
        if self.header_profile == H2Profile::Chromium {
            // RFC 9218 §7.2 uses the same Priority field value on the control stream.
            let priority = crate::http::values(fields, "priority").next().filter(|v| v.is_ascii());
            if let Some(value) = priority {
                let mut payload = Vec::new();
                crate::quic::wire::put(&mut payload, id)?;
                payload.extend_from_slice(value.as_bytes());
                self.send_critical(c, 0, &frame::encode(0xf0700, &payload)?)?;
            }
        }
        c.send_stream(id, &b, fin)?;
        self.incoming.insert(id, Incoming::new(Kind::Request, &limits));
        self.requests
            .insert(id, SendMessage { final_headers: true, remaining: desc.length, done: fin, peer_done: false });
        if desc.wt {
            self.pending_sessions.insert(id);
        }
        if fields.iter().any(|(n, v)| n == ":method" && v == "HEAD") {
            self.head_requests.insert(id);
        }
        Ok(id)
    }
    pub fn respond(
        &mut self,
        c: &mut Connection,
        id: u64,
        status: u16,
        fields: &Headers,
        fin: bool,
    ) -> Result<()> {
        if !c.is_server() || self.requests.get(&id).is_none_or(|s| s.final_headers) {
            return Err(invalid("unknown request stream"));
        }
        let mut section: Headers = vec![(":status".into(), format_args!("{status}").into())];
        section.extend(fields.iter().cloned());
        let desc = validate(&section, false, false).map_err(invalid)?;
        if status < 200 && fin {
            return Err(invalid("informational response cannot finish a stream"));
        }
        if self.pending_sessions.contains(&id)
            && (200..300).contains(&status)
            && (!self.wt_enabled() || fin || desc.length.is_some())
        {
            return Err(invalid("WebTransport response cannot establish session"));
        }
        let remaining =
            if self.head_requests.contains(&id) || matches!(status, 204 | 205 | 304) { Some(0) } else { desc.length };
        if fin && remaining.is_some_and(|n| n != 0) {
            return Err(invalid("incomplete response body"));
        }
        c.send_stream(id, &self.header_frame(&section)?, fin)?;
        if status >= 200 {
            let tx = self.requests.get_mut(&id).unwrap();
            tx.final_headers = true;
            tx.remaining = remaining;
            tx.done = fin;
        }
        if status >= 200 && self.pending_sessions.contains(&id) {
            if status < 300 {
                self.establish(id)?;
            } else {
                self.finish_session(id, 0, String::new());
            }
            self.dispatch_sessions(c)?;
        }
        self.release_request(id);
        Ok(())
    }
    fn header_frame(&self, headers: &Headers) -> Result<Vec<u8>> {
        let guard = self.header_profile != H2Profile::Chromium;
        frame::encode(HEADERS, &qpack::encode_with(headers, guard).map_err(std::io::Error::other)?)
    }
    pub fn data(&mut self, c: &mut Connection, id: u64, data: &[u8], fin: bool) -> Result<()> {
        let tx = self
            .requests
            .get_mut(&id)
            .filter(|tx| tx.final_headers && !tx.done)
            .ok_or_else(|| invalid("HTTP message send side is not open"))?;
        let n = data.len() as u64;
        if tx.remaining.is_some_and(|left| n > left || fin && n != left) {
            return Err(invalid("body does not match content-length"));
        }
        c.send_stream(id, &frame::encode(DATA, data)?, fin)?;
        tx.remaining = tx.remaining.map(|left| left - n);
        tx.done = fin;
        self.release_request(id);
        Ok(())
    }
    pub(super) fn cancel_stream(&mut self, c: &mut Connection, id: u64, code: u64) {
        let _ = c.reset_stream(id, code);
        let _ = c.stop_sending(id, code);
        self.requests.remove(&id);
        self.head_requests.remove(&id);
        let Some(s) = self.incoming.get_mut(&id).filter(|s| s.kind != Kind::Ignore) else { return };
        s.kind = Kind::Ignore;
        s.buf.clear();
        s.body.clear();
        self.fields.cancel(id);
        s.blocked = None;
        c.consumed(id, std::mem::take(&mut s.withheld) + std::mem::take(&mut s.owed), s.fin);
        if s.fin { self.incoming.remove(&id); }
        let _ = self.send_feedback(c);
    }
    /// Leaves it to the reader of stream `id` to let its body flow, with [`Self::taken`].
    pub(super) fn pace(&mut self, id: u64) {
        if let Some(s) = self.incoming.get_mut(&id) { s.paced = true; }
    }
    /// The reader of stream `id` has taken `bytes` of its body: the peer may send as much again.
    pub(super) fn taken(&mut self, c: &mut Connection, id: u64, bytes: u64) {
        let Some(s) = self.incoming.get_mut(&id) else { return };
        let bytes = bytes.min(s.owed);
        s.owed -= bytes;
        let over = s.fin && s.owed == 0 && s.blocked.is_none();
        c.consumed(id, bytes, over);
        if over { self.incoming.remove(&id); }
    }
    fn release_request(&mut self, id: u64) {
        if self.requests.get(&id).is_some_and(|r| r.done && r.peer_done) {
            self.requests.remove(&id);
            self.head_requests.remove(&id);
        }
    }
    pub fn control_id(&self, c: &mut Connection, kind: u64, id: u64) -> Result<()> {
        if !matches!(kind, GOAWAY | MAX_PUSH_ID | CANCEL_PUSH) {
            return Err(invalid("invalid control frame"));
        }
        let control = self.outgoing_critical.first().ok_or_else(|| invalid("control stream not open"))?;
        c.send_stream(control.id, &frame::id_frame(kind, id)?, false)
    }
    fn establish(&mut self, id: u64) -> Result<()> {
        self.pending_sessions.remove(&id);
        self.sessions.insert(id);
        self.changed.push(id);
        self.events.push_back(H3Event::SessionReady(Session::new(id)?));
        Ok(())
    }
    fn session(&self, id: u64) -> Result<Session> {
        if !self.sessions.contains(&id) {
            return Err(invalid("WebTransport session is not open"));
        }
        Session::new(id)
    }
    pub fn open_session_stream(&mut self, c: &mut Connection, session: u64, uni: bool) -> Result<u64> {
        let id = self.session(session)?.open(c, uni)?;
        self.children.entry(session).or_default().insert(id);
        if !uni {
            self.incoming.insert(id, Incoming::new(Kind::WebTransport(session), &self.limits));
        }
        Ok(id)
    }
    pub fn session_datagram(&self, c: &mut Connection, id: u64, bytes: &[u8]) -> Result<()> {
        self.session(id)?.datagram(c, bytes)
    }
    pub fn close_session(&mut self, c: &mut Connection, id: u64, code: u32, reason: &str) -> Result<()> {
        self.session(id)?.close(c, code, reason)?;
        self.finish_session(id, code, reason.to_owned());
        self.dispatch_sessions(c)
    }
    fn finish_session(&mut self, id: u64, code: u32, reason: String) {
        if self.sessions.remove(&id) || self.pending_sessions.remove(&id) {
            self.changed.push(id);
            self.ended.insert(id);
            self.capsules.remove(&id);
            self.events.push_back(H3Event::SessionClosed { id, code, reason });
        }
    }
    // Separate QUIC streams can overtake CONNECT. Withhold their transport
    // credit until the response establishes or rejects their session.
    fn dispatch_sessions(&mut self, c: &mut Connection) -> Result<()> {
        for session in std::mem::take(&mut self.changed) {
            if let Some(waiting) = self.waiting.remove(&session) {
                for id in waiting {
                    if let Some(s) = self.incoming.get_mut(&id) {
                        let bytes = std::mem::take(&mut s.buf);
                        let fin = s.fin;
                        c.consumed(id, std::mem::take(&mut s.withheld), fin);
                        if self.sessions.contains(&session) {
                            self.events.push_back(H3Event::WebTransportStream { session, id, bytes, fin });
                        }
                        if fin {
                            self.incoming.remove(&id);
                        }
                    }
                }
            }
            if self.ended.contains(&session) {
                for id in self.children.remove(&session).unwrap_or_default() {
                    let ours = id & 1 == u64::from(c.is_server());
                    if (ours || id & 2 == 0) && !c.send_finished(id)? {
                        c.reset_stream(id, 0x170d7b68)?;
                    }
                    if !ours || id & 2 == 0 {
                        c.stop_sending(id, 0x170d7b68)?;
                    }
                }
                if !c.send_finished(session)? {
                    c.send_stream(session, &[], true)?;
                }
                if let Some(tx) = self.requests.get_mut(&session) {
                    tx.done = true;
                }
                self.release_request(session);
            }
        }
        Ok(())
    }
    /// Drain contiguous QUIC stream fragments into incremental HTTP events.
    pub fn poll(&mut self, c: &mut Connection) -> Result<()> {
        let outcome = self.poll_input(c);
        if let Err(e) = &outcome {
            if c.connected() {
                c.close(error::code(e), &[])?;
            }
        }
        outcome
    }
    fn poll_input(&mut self, c: &mut Connection) -> Result<()> {
        (self.local_datagrams, self.peer_datagrams) = c.datagram_support();
        while let Some(e) = c.pop_event() {
            match e {
                Event::Connected | Event::NewToken(_) => {}
                Event::Closed { code, .. } => self.events.push_back(H3Event::Closed(code)),
                Event::Datagram(bytes) => {
                    let (session, data) = wt::decode_datagram(&bytes)?;
                    if self.sessions.contains(&session) {
                        self.events.push_back(H3Event::Datagram { session, bytes: data.to_vec() });
                    }
                }
                Event::Stream { id, data, fin } => {
                    let mut stream = self.incoming.remove(&id).unwrap_or_else(|| Incoming::new(Kind::Prefix, &self.limits));
                    stream.withheld += data.len() as u64;
                    stream.fin = fin;
                    stream.buf.extend(data);
                    self.advance(c, id, stream)?;
                    if self.critical[1] == Some(id) {
                        // Inserts complete the field sections that overtook them.
                        let inserted = self.fields.inserted();
                        let ready: Vec<_> = self.incoming.iter()
                            .filter(|(_, s)| s.blocked.is_some_and(|n| n <= inserted)).map(|(&id, _)| id).collect();
                        for id in ready {
                            let stream = self.incoming.remove(&id).unwrap();
                            self.advance(c, id, stream)?;
                        }
                    }
                }
                Event::Reset { id, code } | Event::Stopped { id, code } => {
                    if self.critical.contains(&Some(id)) || self.outgoing_critical.iter().any(|s| s.id == id) {
                        return Err(with_code(0x104, invalid("HTTP/3 critical stream closed")));
                    }
                    if matches!(e, Event::Reset { .. }) {
                        self.requests.remove(&id);
                        self.head_requests.remove(&id);
                        c.consumed(id, 0, true);
                        if let Some(s) = self.incoming.remove(&id) {
                            if let Kind::WebTransport(session) = s.kind {
                                if let Some(q) = self.waiting.get_mut(&session) {
                                    q.remove(&id);
                                }
                            }
                            if s.kind == Kind::Request { self.fields.cancel(id); }
                        }
                        self.finish_session(id, code as u32, String::new());
                        self.dispatch_sessions(c)?;
                        self.events.push_back(H3Event::Reset(id, code));
                    } else {
                        if let Some(tx) = self.requests.get_mut(&id) { tx.done = true; }
                        self.release_request(id);
                        self.events.push_back(H3Event::Stopped(id, code));
                    }
                }
            }
        }
        self.send_feedback(c)
    }
    /// Reads what a stream has buffered, then releases its credit and keeps it if more is to come.
    fn advance(&mut self, c: &mut Connection, id: u64, mut stream: Incoming) -> Result<()> {
        let fin = stream.fin;
        if let Err(e) = self.receive(c.is_server(), id, &mut stream, fin) {
            let Some(abort) = error::stream_abort(&e) else { return Err(e) };
            // Message validation and field limits apply only to this exchange.
            let wire = abort.wire_code();
            c.reset_stream(id, wire)?;
            c.stop_sending(id, wire)?;
            match abort {
                StreamAbort::MessageError(reason) => {
                    self.events.push_back(H3Event::MessageError { id, reason });
                    self.finish_session(id, wire as u32, reason.to_owned());
                }
                StreamAbort::HeadersTooLarge => {
                    self.events.push_back(H3Event::HeadersTooLarge(id));
                    self.finish_session(id, wire as u32, "HTTP/3 headers too large".to_owned());
                }
            }
            self.requests.remove(&id);
            self.head_requests.remove(&id);
            self.fields.cancel(id);
            stream.kind = Kind::Ignore;
            stream.buf.clear();
            stream.body.clear();
            stream.withheld += std::mem::take(&mut stream.owed);
        }
        let waiting = stream.blocked.is_some()
            || matches!(stream.kind,Kind::WebTransport(session) if !self.ended.contains(&session) && !self.sessions.contains(&session));
        let unread = waiting || stream.owed != 0;
        if !waiting {
            c.consumed(id, std::mem::take(&mut stream.withheld), fin && !unread);
        }
        if !fin || unread {
            self.incoming.insert(id, stream);
        }
        self.dispatch_sessions(c)
    }
    fn receive(&mut self, server: bool, id: u64, s: &mut Incoming, fin: bool) -> Result<()> {
        if s.kind == Kind::Prefix {
            if let Some((kind, n)) = prefix(&s.buf) {
                if id & 2 != 0 {
                    s.buf.drain(..n);
                    s.kind = match kind {
                        0 | 2 | 3 => {
                            let i = if kind == 0 { 0 } else { kind as usize - 1 };
                            if self.critical[i].replace(id).is_some() {
                                return Err(invalid("duplicate critical stream"));
                            }
                            [Kind::Control, Kind::Encoder, Kind::Decoder][i]
                        }
                        wt::UNI => Kind::SessionPrefix,
                        1 => return Err(invalid("unpromised push stream")),
                        _ => Kind::Ignore,
                    };
                } else if kind == wt::BIDI {
                    s.buf.drain(..n);
                    s.kind = Kind::SessionPrefix;
                } else if server && id & 3 == 0 {
                    s.kind = Kind::Request;
                } else {
                    return Err(invalid("unexpected bidirectional stream"));
                }
            }
        }
        if s.kind == Kind::SessionPrefix {
            if let Some((session, n)) = prefix(&s.buf) {
                Session::new(session)?;
                s.buf.drain(..n);
                self.children.entry(session).or_default().insert(id);
                s.kind = Kind::WebTransport(session);
            }
        }
        if fin && matches!(s.kind, Kind::Control | Kind::Encoder | Kind::Decoder) {
            return Err(with_code(0x104, invalid("HTTP/3 critical stream closed")));
        }
        match s.kind {
            Kind::Prefix | Kind::SessionPrefix if fin => Err(invalid("incomplete stream prefix")),
            Kind::Prefix | Kind::SessionPrefix => Ok(()),
            Kind::Ignore => {
                s.buf.clear();
                Ok(())
            }
            Kind::WebTransport(session) => {
                if self.sessions.contains(&session) {
                    self.events.push_back(H3Event::WebTransportStream {
                        session,
                        id,
                        bytes: std::mem::take(&mut s.buf),
                        fin,
                    });
                } else if self.ended.contains(&session) {
                    s.buf.clear();
                } else {
                    self.waiting.entry(session).or_default().insert(id);
                }
                Ok(())
            }
            Kind::Encoder => {
                self.fields.instructions(&mut s.buf).map_err(|e| with_code(0x201, std::io::Error::other(e)))
            }
            Kind::Decoder => qpack::feedback(&mut s.buf).map_err(|e| with_code(0x202, std::io::Error::other(e))),
            Kind::Request | Kind::Control => {
                if let Some(n) = s.blocked {
                    if n > self.fields.inserted() { return Ok(()); }
                    s.blocked = None;
                    self.frame_end(server, id, s, HEADERS)?;
                }
                let mut used = 0;
                loop {
                    if s.frame.is_none() {
                        let Some((kind, n)) = prefix(&s.buf[used..]) else { break };
                        let Some((len, m)) = prefix(&s.buf[used + n..]) else { break };
                        self.frame_start(s, kind, len)?;
                        s.frame = Some((kind, len));
                        used += n + m;
                    }
                    let (kind, left) = s.frame.unwrap();
                    let n = left.min((s.buf.len() - used) as u64) as usize;
                    let bytes = &s.buf[used..used + n];
                    if kind == DATA && n > 0 {
                        s.length =
                            s.length.checked_add(n as u64).ok_or_else(|| invalid("body length overflow"))?;
                        if s.expected.is_some_and(|v| s.length > v) {
                            return Err(message_error("HTTP/3 body exceeds content-length"));
                        }
                        if self.sessions.contains(&id) {
                            self.capsule(id, bytes)?;
                        } else if !self.ended.contains(&id) {
                            self.events.push_back(H3Event::Data { id, bytes: bytes.to_vec() });
                            if s.paced {
                                s.withheld -= n as u64;
                                s.owed += n as u64;
                            }
                        }
                    } else if matches!(kind, HEADERS | SETTINGS | GOAWAY | CANCEL_PUSH | MAX_PUSH_ID) {
                        s.body.extend(bytes);
                    }
                    used += n;
                    if left > n as u64 {
                        s.frame = Some((kind, left - n as u64));
                        break;
                    }
                    s.frame = None;
                    self.frame_end(server, id, s, kind)?;
                    if s.blocked.is_some() { break; }
                }
                s.buf.drain(..used);
                if fin && s.blocked.is_none() {
                    if !s.buf.is_empty() || s.frame.is_some() {
                        return Err(with_code(0x106, invalid("truncated HTTP/3 frame")));
                    }
                    if !s.headers
                        || s.expected.is_some_and(|v| v != s.length)
                        || self.capsules.get(&id).is_some_and(|v| !v.is_empty())
                    {
                        return Err(message_error("incomplete HTTP/3 message"));
                    }
                    self.finish_session(id, 0, String::new());
                    if let Some(tx) = self.requests.get_mut(&id) {
                        tx.peer_done = true;
                    }
                    self.release_request(id);
                    self.events.push_back(H3Event::Finished(id));
                }
                Ok(())
            }
        }
    }
    fn frame_start(&self, s: &Incoming, k: u64, len: u64) -> Result<()> {
        if matches!(k, 2 | 6 | 8 | 9 | 5) {
            return Err(invalid("reserved or unpromised HTTP/3 frame"));
        }
        if s.kind == Kind::Control {
            if matches!(k, DATA | HEADERS)
                || self.peer_settings.is_none() && k != SETTINGS
                || self.peer_settings.is_some() && k == SETTINGS
            {
                return Err(invalid("unexpected HTTP/3 control frame"));
            }
        } else if matches!(k, SETTINGS | GOAWAY | CANCEL_PUSH | MAX_PUSH_ID)
            || k == DATA && (!s.headers || s.trailers)
            || k == HEADERS && s.trailers
        {
            return Err(invalid("unexpected request stream frame"));
        }
        if k == HEADERS && len > s.limits.max_head_bytes as u64 {
            return Err(headers_too_large());
        }
        if k == SETTINGS && len > self.limits.max_head_bytes as u64
            || matches!(k, GOAWAY | CANCEL_PUSH | MAX_PUSH_ID) && len > 8
        {
            return Err(invalid("HTTP/3 frame too large"));
        }
        Ok(())
    }
    fn frame_end(&mut self, server: bool, id: u64, s: &mut Incoming, k: u64) -> Result<()> {
        let body = std::mem::take(&mut s.body);
        match k {
            SETTINGS => {
                let p = decode_settings(&body).map_err(|e| with_code(0x109, e))?;
                if p.get(&H3_DATAGRAM) == Some(&1) && !self.peer_datagrams {
                    return Err(invalid("HTTP datagrams without QUIC DATAGRAM"));
                }
                if self.header_profile == H2Profile::Chromium && p.contains_key(&QPACK_MAX_TABLE_CAPACITY) {
                    self.capacity_due = true;
                }
                self.peer_settings = Some(p);
                self.events.push_back(H3Event::Settings);
            }
            HEADERS => {
                let section = self.fields.decode(id, &body, &s.limits).map_err(|e| match e {
                    NetError::HeadersTooLarge => headers_too_large(),
                    other => with_code(0x200, std::io::Error::other(other)),
                })?;
                let fields = match section {
                    qpack::Section::Fields(fields, remaining) => {
                        // Interim heads and trailers share the request's field budget.
                        s.limits.max_head_bytes = remaining;
                        s.limits.max_headers -= fields.len();
                        fields
                    }
                    qpack::Section::Blocked(n) => {
                        let blocked = self.incoming.values().filter(|s| s.blocked.is_some()).count() as u64;
                        if blocked >= self.settings.qpack_blocked_streams {
                            return Err(with_code(0x200, invalid("too many blocked HTTP/3 streams")));
                        }
                        s.body = body;
                        s.blocked = Some(n);
                        return Ok(());
                    }
                };
                let desc = validate(&fields, server, s.headers).map_err(message_error)?;
                if s.headers {
                    s.trailers = true;
                } else if desc.status.is_none_or(|n| n >= 200) {
                    s.headers = true;
                    s.expected = desc.length;
                    if !server && (self.head_requests.contains(&id) || matches!(desc.status, Some(204 | 205 | 304))) {
                        s.expected = Some(0);
                    }
                    if server {
                        self.requests.entry(id).or_default();
                        if fields.iter().any(|(n, v)| n == ":method" && v == "HEAD") {
                            self.head_requests.insert(id);
                        }
                    }
                }
                self.events.push_back(H3Event::Headers { id, fields });
                if desc.wt {
                    self.pending_sessions.insert(id);
                }
                if let Some(status) = desc.status {
                    if status >= 200 && self.pending_sessions.contains(&id) {
                        if status < 300 {
                            self.establish(id)?;
                        } else {
                            self.finish_session(id, 0, String::new());
                        }
                    }
                }
            }
            GOAWAY => {
                let last = single_id(&body)?;
                if !server && last & 3 != 0 || self.goaway.is_some_and(|x| last > x) {
                    return Err(invalid("invalid GOAWAY ID"));
                }
                self.goaway = Some(last);
                self.events.push_back(H3Event::Goaway(last));
            }
            MAX_PUSH_ID => {
                let n = single_id(&body)?;
                if !server || self.max_push.is_some_and(|p| n < p) {
                    return Err(invalid("invalid MAX_PUSH_ID"));
                }
                self.max_push = Some(n);
                self.events.push_back(H3Event::MaxPushId(n));
            }
            CANCEL_PUSH => self.events.push_back(H3Event::CancelPush(single_id(&body)?)),
            _ => {}
        }
        Ok(())
    }
    fn capsule(&mut self, id: u64, bytes: &[u8]) -> Result<()> {
        let b = self.capsules.entry(id).or_default();
        b.extend(bytes);
        loop {
            let Some((kind, n)) = prefix(b) else { break };
            let Some((len, m)) = prefix(&b[n..]) else { break };
            if len > self.limits.max_body_bytes as u64 || kind == wt::CLOSE_SESSION && len > 1028 {
                return Err(invalid("capsule too large"));
            }
            if len > (b.len() - n - m) as u64 {
                break;
            }
            let end = n + m + len as usize;
            if kind == wt::CLOSE_SESSION {
                let (code, reason) = wt::decode_close(&b[n + m..end])?;
                self.finish_session(id, code, reason);
                return Ok(());
            }
            b.drain(..end);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quic::{QuicPair, TlsClientConfig, TlsServerConfig, TransportParams};
    use crate::{RawHttpRequest, Url};
    use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};

    struct Peers {
        pair: QuicPair,
        client: H3Connection,
        server: H3Connection,
    }
    impl Peers {
        /// Lets time pass until one side tells of what `wanted` looks for.
        fn until(&mut self, server: bool, wanted: impl Fn(&H3Event) -> bool) -> Result<()> {
            for _ in 0..1000 {
                self.pair.step(5)?;
                if self.pair.client.connected() {
                    self.client.start(&mut self.pair.client)?;
                    self.client.poll(&mut self.pair.client)?;
                }
                if let Some(c) = self.pair.server.as_mut().filter(|c| c.connected()) {
                    self.server.start(c)?;
                    self.server.poll(c)?;
                }
                let side = if server { &mut self.server } else { &mut self.client };
                let found = std::iter::from_fn(|| side.next_event()).any(|event| wanted(&event));
                if found { return Ok(()); }
            }
            Err(std::io::ErrorKind::TimedOut.into())
        }
    }

    #[test]
    fn exchanges_that_are_over_leave_nothing_behind() -> Result<()> {
        let key = p256_key_from_secret(&[7; 32]).unwrap();
        let cert = build_p256_x509_cert(&key, "localhost", None);
        let trust = TlsClientConfig::pinned(Some("localhost".into()), sha256(&cert));
        // What each exchange sends has to be returned for all of them to fit.
        let params = TransportParams { bidi_streams: 4, bidi_local: 2048, max_data: 8192, ..Default::default() };
        let mut peers = Peers {
            pair: QuicPair::new(trust, TlsServerConfig { cert_der: cert, key_x963: key }, params)?,
            client: H3Connection::default(),
            server: H3Connection::default(),
        };
        peers.until(false, |event| *event == H3Event::Settings)?;
        let req = RawHttpRequest { method: "GET".into(), url: Url::parse("https://localhost/").unwrap(), headers: vec![], body: vec![] };
        for n in 0..60 {
            let id = peers.client.send_request_with_limits(&mut peers.pair.client, &req, &NetLimits::default())?;
            let (collected, cancelled) = (n % 3 == 0, n % 3 == 1);
            if !collected { peers.client.pace(id); }
            peers.until(true, |event| *event == H3Event::Finished(id))?;
            let c = peers.pair.server.as_mut().unwrap();
            peers.server.respond(c, id, 200, &vec![], false)?;
            peers.server.data(c, id, &[7; 1024], !cancelled)?;
            if cancelled {
                peers.until(false, |event| matches!(event, H3Event::Data { .. }))?;
                peers.client.cancel_stream(&mut peers.pair.client, id, error::REQUEST_CANCELLED);
                peers.until(true, |event| *event == H3Event::Stopped(id, error::REQUEST_CANCELLED))?;
            } else {
                peers.until(false, |event| *event == H3Event::Finished(id))?;
                assert_eq!(peers.client.incoming.contains_key(&id), !collected, "what the reader has not taken is owed");
                peers.client.taken(&mut peers.pair.client, id, 1024);
            }
        }
        for _ in 0..20 {
            peers.pair.step(5)?;
            peers.client.poll(&mut peers.pair.client)?;
        }
        let open: Vec<_> = peers.client.incoming.keys().filter(|&id| id & 2 == 0).collect();
        assert!(open.is_empty(), "{open:?}");
        assert!(peers.client.requests.is_empty() && peers.client.head_requests.is_empty());
        Ok(())
    }
}
