//! One SCTP association over a DTLS session. All times are caller-supplied milliseconds.

#![cfg(not(target_arch = "wasm32"))]

mod assoc;
mod chunk;
pub mod dcep;
pub mod pr_sctp;
mod reconfig;
#[cfg(test)]
mod tests;

pub use pr_sctp::SendPolicy;
pub use crate::MAX_SCTP_MESSAGE_BYTES as MAX_MESSAGE;

use assoc::*;
use chunk::*;
use dcep::PPID_DCEP;
use makepad_network::tls::os_random;
use pr_sctp::{
    append_webrtc_init_params, decode_reconfig, supports_reconfig, ForwardTsn,
    PARAM_FORWARD_TSN_SUPPORTED, PARAM_SUPPORTED_EXTENSIONS,
};
use std::collections::{BTreeSet, VecDeque};

#[derive(Debug, PartialEq, Eq)]
pub enum SctpEvent {
    Open,
    Message {
        stream: u16,
        binary: bool,
        bytes: Vec<u8>,
    },
    Closed(SctpClose),
}

/// Rich SCTP event stream for WebRTC DataChannels (includes DCEP PPID 50 and RFC 6525 stream resets).
#[derive(Debug, PartialEq, Eq)]
pub enum SctpRichEvent {
    Open,
    Dcep { stream: u16, bytes: Vec<u8> },
    Message { stream: u16, binary: bool, bytes: Vec<u8> },
    StreamReset { stream: u16 },
    Closed(SctpClose),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SctpClose {
    PeerAbort,
    PeerShutdown,
    TimedOut,
    Violation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    Full,
    Closed,
    Invalid,
}

pub struct Sctp {
    port: u16,
    key: [u8; 32],
    assoc: Option<Association>,
    reply: Option<Vec<u8>>,
    events: VecDeque<SctpEvent>,
    rich_events: VecDeque<SctpRichEvent>,
    webrtc_ext: bool,
    closed: bool,
    drops: u64,
    no_room: u64,
    opening: Option<Opening>,
    /// Streams whose messages go out ahead of the others' (a W3C channel's `priority`).
    priority_streams: BTreeSet<u16>,
}

enum Opening {
    Init { peer_port: u16, tag: u32, tsn: u32, timer: RetryTimer },
    Echo { cookie: Vec<u8>, assoc: Cookie, timer: RetryTimer },
}

#[derive(Default)]
struct RetryTimer {
    sent_at: Option<u64>,
    rto: u64,
}

impl RetryTimer {
    fn deadline(&self) -> u64 {
        self.sent_at.map_or(0, |at| at.saturating_add(self.rto))
    }

    fn due(&mut self, now: u64, initial_rto: u64) -> bool {
        if now < self.deadline() {
            return false;
        }
        self.rto = if self.sent_at.is_some() { (2 * self.rto).min(60_000) } else { initial_rto };
        self.sent_at = Some(now);
        true
    }
}

impl Opening {
    fn deadline(&self) -> u64 {
        match self {
            Self::Init { timer, .. } | Self::Echo { timer, .. } => timer.deadline(),
        }
    }

    fn transmit(&mut self, local_port: u16, webrtc_ext: bool, now: u64) -> Option<Vec<u8>> {
        match self {
            Self::Init { peer_port, tag, tsn, timer } => {
                if !timer.due(now, 1000) {
                    return None;
                }
                let mut params = Vec::new();
                if webrtc_ext {
                    append_webrtc_init_params(&mut params);
                }
                let init = Init {
                    tag: *tag,
                    tsn: *tsn,
                    outbound: 1024,
                    inbound: 1024,
                    window: RECEIVE_WINDOW as u32,
                    params: &params,
                };
                Some(packet(local_port, *peer_port, 0, &[Chunk::Init(init)]))
            }
            Self::Echo { cookie, assoc, timer } => {
                if !timer.due(now, 1000) {
                    return None;
                }
                Some(packet(local_port, assoc.peer_port, assoc.peer_tag, &[Chunk::CookieEcho(cookie)]))
            }
        }
    }
}

impl Sctp {
    /// Initiator side of an SCTP association. Supply eight fresh random bytes per connection.
    pub fn initiator(local_port: u16, peer_port: u16, random: [u8; 8], now_ms: u64) -> Self {
        let mut sctp = Self::responder(local_port, [0; 32], now_ms);
        sctp.opening = Some(Opening::Init {
            peer_port,
            tag: u32_at(&random, 0).max(1),
            tsn: u32_at(&random, 4),
            timer: RetryTimer::default(),
        });
        sctp
    }

    /// Initiator side with WebRTC DataChannel extensions (DCEP PPID 50, PR-SCTP, RE-CONFIG).
    pub fn initiator_webrtc(local_port: u16, peer_port: u16, random: [u8; 8], now_ms: u64) -> Self {
        let mut sctp = Self::initiator(local_port, peer_port, random, now_ms);
        sctp.webrtc_ext = true;
        sctp
    }

    /// Responder side with WebRTC DataChannel extensions (DCEP PPID 50, PR-SCTP, RE-CONFIG).
    pub fn responder_webrtc(local_port: u16, cookie_key: [u8; 32], now_ms: u64) -> Self {
        let mut sctp = Self::responder(local_port, cookie_key, now_ms);
        sctp.webrtc_ext = true;
        sctp
    }

    fn receive_opening(&mut self, bytes: &[u8], now: u64) {
        let Ok(pkt) = Packet::parse(bytes) else {
            self.reject();
            return;
        };
        if pkt.dst != self.port || pkt.dst == 0 || pkt.src == 0 {
            self.reject();
            return;
        }
        let mut chunks = pkt.chunks();
        match (&self.opening, chunks.next()) {
            (Some(Opening::Init { peer_port, tag, tsn, .. }), Some(Chunk::InitAck(ack)))
                if chunks.next().is_none() && pkt.src == *peer_port && pkt.tag == *tag
                    && ack.tag != 0 && ack.outbound != 0 && ack.inbound != 0 && ack.window >= 1500 =>
            {
                let Some(cookie) = Records(ack.params).flatten().find(|p| p.kind == 7) else {
                    self.reject();
                    return;
                };
                if cookie.value.is_empty() || 16 + ((cookie.value.len() + 3) & !3) > PATH_MTU {
                    self.reject();
                    return;
                }
                let assoc = Cookie {
                    local_tag: *tag, local_tsn: *tsn, local_port: self.port,
                    peer_tag: ack.tag, peer_tsn: ack.tsn, peer_port: pkt.src,
                    peer_window: ack.window,
                    outbound: 1024.min(ack.inbound), peer_outbound: 1024.min(ack.outbound),
                    reconfig: self.webrtc_ext && supports_reconfig(ack.params),
                    created: now,
                };
                self.opening = Some(Opening::Echo {
                    cookie: cookie.value.to_vec(), assoc, timer: RetryTimer::default(),
                });
            }
            (Some(Opening::Echo { assoc, .. }), Some(Chunk::CookieAck))
                if pkt.src == assoc.peer_port && pkt.tag == assoc.local_tag && chunks.next().is_none() =>
            {
                self.assoc = Some(Association::new_with_ext(*assoc, now, self.webrtc_ext));
                self.opening = None;
                if self.webrtc_ext {
                    self.rich_events.push_back(SctpRichEvent::Open);
                } else {
                    self.events.push_back(SctpEvent::Open);
                }
            }
            _ => self.reject(),
        }
    }
}

impl Sctp {
    pub fn responder(local_port: u16, cookie_key: [u8; 32], _now_ms: u64) -> Self {
        Self {
            port: local_port,
            key: cookie_key,
            assoc: None,
            reply: None,
            events: VecDeque::new(),
            rich_events: VecDeque::new(),
            webrtc_ext: false,
            closed: false,
            drops: 0,
            no_room: 0,
            opening: None,
            priority_streams: BTreeSet::new(),
        }
    }

    /// Datagrams and chunks refused or discarded since construction.
    pub fn dropped(&self) -> u64 {
        self.drops
    }

    /// Chunks refused because this receiver had no room to hold or acknowledge them yet; the sender
    /// keeps them. Not loss, and not in `dropped()`.
    pub fn no_room(&self) -> u64 {
        self.no_room
    }

    fn reject(&mut self) {
        self.drops = self.drops.saturating_add(1);
    }

    fn answer(&mut self, peer_port: u16, tag: u32, chunk: Chunk<'_>) {
        // Only the datagram awaiting transmission survives this call. Handshake
        // replies can be regenerated on retry, even after a burst of INITs.
        if self.reply.is_some() {
            self.reject();
        } else {
            self.reply = Some(packet(self.port, peer_port, tag, &[chunk]));
        }
    }

    fn init(&mut self, src: u16, init: Init<'_>, now: u64) {
        // RFC 9260 section 5.2 restart is intentionally outside this profile.
        // Each DTLS session has one association for its entire lifetime.
        if self.assoc.is_some() || init.tag == 0 {
            self.reject();
            return;
        }
        if init.outbound == 0 || init.inbound == 0 || init.window < 1500 {
            self.reject();
            self.answer(src, init.tag, Chunk::Abort(0, &[]));
            return;
        }
        let mut random = [0; 8];
        if os_random(&mut random).is_err() || u32_at(&random, 0) == 0 {
            self.reject();
            return;
        }
        let cookie = Cookie {
            local_tag: u32_at(&random, 0),
            peer_tag: init.tag,
            local_tsn: u32_at(&random, 4),
            peer_tsn: init.tsn,
            peer_window: init.window,
            outbound: init.inbound,
            peer_outbound: init.outbound,
            reconfig: self.webrtc_ext && supports_reconfig(init.params),
            local_port: self.port,
            peer_port: src,
            created: now,
        };
        let mut params = Vec::new();
        put_tlv(&mut params, 7, &cookie.encode(&self.key));
        if self.webrtc_ext {
            append_webrtc_init_params(&mut params);
        }
        for p in Records(init.params).flatten() {
            if matches!(p.kind, 5 | 6 | 9 | 11 | 12)
                || (self.webrtc_ext && matches!(p.kind, PARAM_FORWARD_TSN_SUPPORTED | PARAM_SUPPORTED_EXTENSIONS))
            {
                continue;
            }
            if p.kind & 0x4000 != 0 {
                let size = (4 + p.raw.len() + 3) & !3;
                if 32 + ((params.len() + 3) & !3) + size > PATH_MTU {
                    self.reject();
                } else {
                    put_tlv(&mut params, 8, p.raw);
                }
            }
            if p.kind & 0x8000 == 0 {
                break;
            }
        }
        self.answer(
            src,
            init.tag,
            Chunk::InitAck(Init {
                tag: cookie.local_tag,
                window: RECEIVE_WINDOW as u32,
                outbound: cookie.outbound,
                inbound: u16::MAX,
                tsn: cookie.local_tsn,
                params: &params,
            }),
        );
    }

    fn echo(&mut self, pkt: &Packet<'_>, bytes: &[u8], now: u64) -> bool {
        let Some(cookie) = Cookie::verify(bytes, &self.key, now) else {
            self.reject();
            return false;
        };
        if (pkt.tag, pkt.dst, pkt.src) != (cookie.local_tag, cookie.local_port, cookie.peer_port) {
            self.reject();
            return false;
        }
        if let Some(a) = &self.assoc {
            if a.cookie != cookie {
                self.reject();
                return false;
            }
        } else {
            self.assoc = Some(Association::new_with_ext(cookie, now, self.webrtc_ext));
            if self.webrtc_ext {
                self.rich_events.push_back(SctpRichEvent::Open);
            } else {
                self.events.push_back(SctpEvent::Open);
            }
        }
        self.reply = None;
        self.answer(pkt.src, cookie.peer_tag, Chunk::CookieAck);
        true
    }

    pub fn receive(&mut self, bytes: &[u8], now_ms: u64) {
        if self.opening.is_some() {
            return self.receive_opening(bytes, now_ms);
        }
        if self.closed {
            return;
        }
        let Ok(pkt) = Packet::parse(bytes) else {
            self.reject();
            return;
        };
        if pkt.dst != self.port || pkt.src == 0 || pkt.dst == 0 {
            self.reject();
            return;
        }
        let mut chunks = pkt.chunks();
        let Some(first) = chunks.next() else {
            self.reject();
            return;
        };
        if let Chunk::Init(init) = first {
            if pkt.tag == 0 && chunks.next().is_none() {
                self.init(pkt.src, init, now_ms);
            } else {
                self.reject();
            }
            return;
        }
        let solo = pkt.chunks().any(|c| {
            matches!(
                c,
                Chunk::Init(_) | Chunk::InitAck(_) | Chunk::ShutdownComplete(_)
            )
        });
        if solo && pkt.chunks().nth(1).is_some() {
            self.reject();
            return;
        }
        let echo = matches!(first, Chunk::CookieEcho(_));
        if let Chunk::CookieEcho(cookie) = first {
            if !self.echo(&pkt, cookie, now_ms) {
                return;
            }
        } else if !self.assoc.as_ref().is_some_and(|a| {
            let reflected = pkt.chunks().any(
                |c| matches!(c, Chunk::Abort(f, _) | Chunk::ShutdownComplete(f) if f & 1 != 0),
            );
            pkt.src == a.cookie.peer_port
                && pkt.tag
                    == if reflected {
                        a.cookie.peer_tag
                    } else {
                        a.cookie.local_tag
                    }
        }) {
            self.reject();
            return;
        }
        let mut had_data = false;
        for chunk in pkt.chunks().skip(usize::from(echo)) {
            let Some(a) = self.assoc.as_mut() else {
                return;
            };
            match chunk {
                Chunk::Data(d) => {
                    had_data = true;
                    if a.rx.data(d, &mut self.events, &mut self.rich_events, &mut self.drops, &mut self.no_room).is_err() {
                        if d.bytes.is_empty() {
                            self.abort_violation(9, &d.tsn.to_be_bytes());
                        } else {
                            self.abort_violation(13, &[]);
                        }
                        return;
                    }
                }
                Chunk::ForwardTsn(body) => {
                    if let Some(ftsn) = ForwardTsn::decode(body) {
                        a.rx.apply_forward_tsn(&ftsn, &mut self.events, &mut self.rich_events);
                    } else {
                        self.reject();
                    }
                }
                Chunk::ReConfig(body) if a.cookie.reconfig => {
                    let c = a.cookie;
                    if let Some(params) = decode_reconfig(body) {
                        let resp = a.receive_reconfig(params, now_ms, &mut self.rich_events);
                        if !resp.is_empty() {
                            self.answer(c.peer_port, c.peer_tag, Chunk::ReConfig(&resp));
                        }
                    } else {
                        self.reject();
                    }
                }
                Chunk::Sack(s) => match a.tx.ack(s, now_ms, false) {
                    Some(true) => a.acknowledged(now_ms),
                    Some(false) => (),
                    None => {
                        self.abort_violation(13, &[]);
                        return;
                    }
                },
                Chunk::Heartbeat(info) => {
                    if 20 + ((info.len() + 3) & !3) <= PATH_MTU {
                        let c = a.cookie;
                        self.answer(c.peer_port, c.peer_tag, Chunk::HeartbeatAck(info));
                    } else {
                        self.reject();
                    }
                }
                Chunk::HeartbeatAck(info) => {
                    if let Some(sent) = a.heartbeat_sent.filter(|t| t.to_be_bytes() == info) {
                        a.tx.sample(now_ms.saturating_sub(sent));
                        a.acknowledged(now_ms);
                    } else {
                        self.reject();
                    }
                }
                Chunk::Abort(_, _) => {
                    self.close(SctpClose::PeerAbort, None);
                    return;
                }
                Chunk::Shutdown(cum) => {
                    let s = Sack {
                        cum,
                        window: a.tx.peer_window(),
                        gaps: &[],
                        duplicates: &[],
                    };
                    if a.tx.ack(s, now_ms, true).is_none() {
                        self.reject();
                        continue;
                    }
                    a.shutdown = true;
                    if a.tx.buffered == 0 {
                        a.shutdown_ack_at = Some(0);
                    }
                }
                Chunk::ShutdownComplete(_) if a.shutdown_ack_at.is_some_and(|t| t != 0) => {
                    self.close(SctpClose::PeerShutdown, None);
                    return;
                }
                Chunk::Unknown(tlv) => {
                    let c = a.cookie;
                    self.reject();
                    if tlv.kind & 0x4000 != 0 && 20 + ((tlv.raw.len() + 3) & !3) <= PATH_MTU {
                        let mut cause = Vec::new();
                        put_tlv(&mut cause, 6, tlv.raw);
                        self.answer(c.peer_port, c.peer_tag, Chunk::Error(&cause));
                    }
                    if tlv.kind & 0x8000 == 0 {
                        break;
                    }
                }
                _ => self.reject(),
            }
        }
        if let Some(a) = self.assoc.as_mut() {
            if had_data {
                a.rx.end_packet(now_ms);
            }
            let c = a.cookie;
            match a.rx.finish_deferred_reset(&mut self.events, &mut self.rich_events) {
                Ok(true) => {
                    let resp = a.reconfig.reset_done();
                    self.answer(c.peer_port, c.peer_tag, Chunk::ReConfig(&resp));
                }
                Ok(false) => (),
                Err(()) => self.abort_violation(13, &[]),
            }
        }
    }

    fn abort_violation(&mut self, code: u16, detail: &[u8]) {
        let mut cause = Vec::new();
        put_tlv(&mut cause, code, detail);
        self.reject();
        self.close(SctpClose::Violation, Some(&cause));
    }

    fn close(&mut self, why: SctpClose, cause: Option<&[u8]>) {
        let Some(assoc) = self.assoc.take() else {
            self.closed = true;
            return;
        };
        let c = assoc.cookie;
        self.reply = None;
        if let Some(reason) = cause {
            self.answer(c.peer_port, c.peer_tag, Chunk::Abort(0, reason));
        }
        self.closed = true;
        if self.webrtc_ext {
            self.rich_events.push_back(SctpRichEvent::Closed(why));
        } else {
            self.events.push_back(SctpEvent::Closed(why));
        }
    }

    /// Queue one whole ordered message. On error the send queue is unchanged.
    pub fn send(&mut self, stream: u16, binary: bool, bytes: &[u8]) -> Result<(), SendError> {
        let ppid = match (binary, bytes.is_empty()) {
            (true, false) => 53, (false, false) => 51, (true, true) => 57, (false, true) => 56,
        };
        self.send_with_policy(stream, ppid, bytes, SendPolicy::RELIABLE_ORDERED, 0)
    }

    /// Queue one message with explicit PPID and delivery policy (ordered/unordered, PR-SCTP).
    pub fn send_with_policy(
        &mut self,
        stream: u16,
        ppid: u32,
        bytes: &[u8],
        policy: SendPolicy,
        now_ms: u64,
    ) -> Result<(), SendError> {
        let a = self.assoc.as_mut().ok_or(SendError::Closed)?;
        if a.shutdown {
            return Err(SendError::Closed);
        }
        if a.reconfig.resetting(stream) {
            return Err(SendError::Full);
        }
        a.tx.enqueue_with_policy(stream, ppid, bytes, policy, now_ms, self.priority_streams.contains(&stream))
    }

    /// Send `stream`'s new messages ahead of the ordinary streams', at their next message
    /// boundary, with 256 KiB of send buffer beyond [`Sctp::writable`]: a backlog elsewhere
    /// neither delays them long nor refuses them.
    pub fn set_stream_priority(&mut self, stream: u16, high: bool) {
        if high { self.priority_streams.insert(stream); } else { self.priority_streams.remove(&stream); }
    }

    /// Queue an RFC 8832 DCEP control message (PPID 50, reliable ordered).
    pub fn send_dcep(&mut self, stream: u16, bytes: &[u8], now_ms: u64) -> Result<(), SendError> {
        self.send_with_policy(stream, PPID_DCEP, bytes, SendPolicy::RELIABLE_ORDERED, now_ms)
    }

    /// Queue a reset after the stream's data has drained. Repeated requests coalesce.
    pub fn reset_stream(&mut self, stream: u16) -> bool {
        let Some(a) = self.assoc.as_mut() else {
            return false;
        };
        if a.shutdown || !a.cookie.reconfig || stream >= a.tx.outbound {
            return false;
        }
        a.reconfig.reset(stream);
        true
    }

    /// Request additional consecutive outgoing streams. Usable only once the peer agrees.
    pub fn add_outgoing_streams(&mut self, count: u16) -> bool {
        let Some(a) = self.assoc.as_mut() else {
            return false;
        };
        !a.shutdown && a.cookie.reconfig && a.reconfig.add(a.tx.outbound, count)
    }

    /// How many streams there are both ways, once the association is up.
    pub fn streams(&self) -> Option<u16> {
        self.assoc.as_ref().map(|a| a.cookie.outbound.min(a.cookie.peer_outbound))
    }

    /// Unacknowledged bytes currently queued or in-flight on `stream`.
    pub fn buffered_amount(&self, stream: u16) -> usize {
        self.assoc.as_ref().map_or(0, |a| a.tx.buffered_for_stream(stream))
    }

    /// The part of `buffered_amount` that has not been on the wire yet.
    pub fn unsent_amount(&self, stream: u16) -> usize {
        self.assoc.as_ref().map_or(0, |a| a.tx.unsent_for_stream(stream))
    }

    /// Available user-data credit of the ordinary streams. An empty WebRTC message uses one
    /// wire byte.
    pub fn writable(&self) -> usize {
        self.assoc
            .as_ref()
            .filter(|a| !a.shutdown)
            .map_or(0, |a| SEND_BUFFER.saturating_sub(a.tx.buffered))
    }

    /// Return one DTLS application payload. Drain until this returns `None`.
    pub fn transmit(&mut self, now_ms: u64) -> Option<Vec<u8>> {
        if let Some(opening) = &mut self.opening {
            return opening.transmit(self.port, self.webrtc_ext, now_ms);
        }
        if let Some(p) = self.reply.take() {
            if let Some(a) = &mut self.assoc {
                a.active(now_ms);
            }
            return Some(p);
        }
        let a = self.assoc.as_mut()?;
        if a.rx.sack_at.is_some_and(|t| t <= now_ms) {
            a.active(now_ms);
            return Some(a.rx.sack(a.cookie));
        }
        let c = a.cookie;
        if let Some(p) = a.transmit_reconfig(now_ms) {
            a.active(now_ms);
            return Some(p);
        }
        if let Some(p) = a.tx.transmit(c, now_ms) {
            a.active(now_ms);
            return Some(p);
        }
        let shutdown = a.shutdown && a.tx.buffered == 0;
        let due = if shutdown {
            a.shutdown_ack_at.unwrap_or(0)
        } else {
            a.heartbeat_due
        };
        if a.tx.errors <= MAX_RETRANS && due <= now_ms {
            let info = now_ms.to_be_bytes();
            let chunk = if shutdown {
                if a.shutdown_ack_at.is_some_and(|t| t != 0) {
                    a.tx.errors += 1;
                }
                a.shutdown_ack_at = Some(now_ms.saturating_add(a.tx.rto));
                Chunk::ShutdownAck
            } else {
                if a.heartbeat_sent.is_some() {
                    a.tx.errors += 1;
                }
                a.heartbeat_sent = Some(now_ms);
                a.active(now_ms);
                Chunk::Heartbeat(&info)
            };
            if a.tx.errors <= MAX_RETRANS {
                return Some(packet(c.local_port, c.peer_port, c.peer_tag, &[chunk]));
            }
        }
        if a.tx.errors > MAX_RETRANS {
            self.close(SctpClose::TimedOut, None);
        }
        None
    }

    pub fn next_timeout(&self) -> Option<u64> {
        if let Some(opening) = &self.opening {
            return Some(opening.deadline());
        }
        if self.reply.is_some() {
            return Some(0);
        }
        let a = self.assoc.as_ref()?;
        if a.tx.pending_forward_tsn.is_some() {
            return Some(0);
        }
        let control = if a.shutdown && a.tx.buffered == 0 {
            a.shutdown_ack_at.unwrap_or(0)
        } else {
            a.heartbeat_due
        };
        [Some(control), a.rx.sack_at, a.tx.t3, a.reconfig_deadline()]
            .into_iter()
            .flatten()
            .min()
    }

    /// Pop the next event. A message's bytes stay charged to the receive window until `release`.
    pub fn poll(&mut self) -> Option<SctpEvent> {
        self.events.pop_front()
    }

    /// Pop the next WebRTC DataChannel event (DCEP, messages, stream resets).
    pub fn poll_rich(&mut self) -> Option<SctpRichEvent> {
        self.rich_events.pop_front()
    }

    /// Return `n` bytes of a polled message to the receive window (an empty message counts 1).
    pub fn release(&mut self, n: usize) {
        if let Some(a) = self.assoc.as_mut() {
            a.rx.consume(n);
        }
    }
}
