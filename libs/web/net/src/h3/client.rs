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
    Headers, NetError, NetLimits,
};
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
    kind: Kind,
    buf: Vec<u8>,
    frame: Option<(u64, u64)>,
    body: Vec<u8>,
    headers: bool,
    trailers: bool,
    expected: Option<u64>,
    length: u64,
    withheld: u64,
    fin: bool,
}
impl Incoming {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            buf: Vec::new(),
            frame: None,
            body: Vec::new(),
            headers: false,
            trailers: false,
            expected: None,
            length: 0,
            withheld: 0,
            fin: false,
        }
    }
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
    grease_stream_sent: bool,
    outgoing_critical: Vec<u64>,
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
        Self::with_settings(limits, H3SettingsConfig::webtransport())
    }
    pub fn browser(limits: NetLimits) -> Self {
        Self::with_settings(limits, H3SettingsConfig::browser())
    }
    pub fn with_settings(limits: NetLimits, settings: H3SettingsConfig) -> Self {
        Self {
            settings, limits, grease_stream_sent: false, outgoing_critical: Vec::new(), critical: [None; 3],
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
        while self.outgoing_critical.len() < 3 {
            let t = [0, 2, 3][self.outgoing_critical.len()];
            let mut bytes = vec![t];
            if t == 0 {
                let mut effective = self.settings.clone();
                effective.enable_datagram &= self.local_datagrams;
                effective.enable_webtransport &= self.local_datagrams;
                bytes.extend(frame::settings_with_config(&effective)?);
            }
            let id = c.open_stream(true)?;
            c.send_stream(id, &bytes, false)?;
            self.outgoing_critical.push(id);
        }
        if !self.grease_stream_sent {
            if let Some(seed) = self.settings.grease_seed {
                match c.open_stream(true) {
                    Ok(id) => {
                        let mut bytes = Vec::new();
                        crate::quic::wire::put(&mut bytes, grease_id(seed ^ 0x9e37_79b9_7f4a_7c15))?;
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
        let b = header_frame(fields)?;
        let id = c.open_stream(false)?;
        c.send_stream(id, &b, fin)?;
        self.incoming.insert(id, Incoming::new(Kind::Request));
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
        let mut section = vec![(":status".into(), status.to_string())];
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
        c.send_stream(id, &header_frame(&section)?, fin)?;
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
        if let Some(s) = self.incoming.get_mut(&id) {
            s.kind = Kind::Ignore;
            s.buf.clear();
            s.body.clear();
        }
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
        let control = *self.outgoing_critical.first().ok_or_else(|| invalid("control stream not open"))?;
        c.send_stream(control, &frame::id_frame(kind, id)?, false)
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
            self.incoming.insert(id, Incoming::new(Kind::WebTransport(session)));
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
                    let mut stream = self.incoming.remove(&id).unwrap_or_else(|| Incoming::new(Kind::Prefix));
                    stream.withheld += data.len() as u64;
                    stream.fin = fin;
                    stream.buf.extend(data);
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
                        stream.kind = Kind::Ignore;
                        stream.buf.clear();
                        stream.body.clear();
                    }
                    let waiting = matches!(stream.kind,Kind::WebTransport(session) if !self.ended.contains(&session) && !self.sessions.contains(&session));
                    if !waiting {
                        c.consumed(id, std::mem::take(&mut stream.withheld), fin);
                    }
                    if !fin || waiting {
                        self.incoming.insert(id, stream);
                    }
                    self.dispatch_sessions(c)?;
                }
                Event::Reset { id, code } | Event::Stopped { id, code } => {
                    if self.critical.contains(&Some(id)) || self.outgoing_critical.contains(&id) {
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
        Ok(())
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
            Kind::Encoder | Kind::Decoder => {
                qpack::instructions(s.kind == Kind::Encoder, &mut s.buf).map_err(|e| {
                    with_code(if s.kind == Kind::Encoder { 0x201 } else { 0x202 }, std::io::Error::other(e))
                })
            }
            Kind::Request | Kind::Control => {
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
                }
                s.buf.drain(..used);
                if fin {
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
        if k == HEADERS && len > self.limits.max_head_bytes as u64 {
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
                self.peer_settings = Some(p);
                self.events.push_back(H3Event::Settings);
            }
            HEADERS => {
                let fields = qpack::decode(&body, &self.limits).map_err(|e| match e {
                    NetError::HeadersTooLarge => headers_too_large(),
                    other => with_code(0x200, std::io::Error::other(other)),
                })?;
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
fn header_frame(headers: &Headers) -> Result<Vec<u8>> {
    frame::encode(HEADERS, &qpack::encode(headers).map_err(std::io::Error::other)?)
}
