use super::chunk::*;
use super::dcep::PPID_DCEP;
use super::pr_sctp::{
    ForwardTsn, SendPolicy, RECONFIG_RESULT_DENIED, RECONFIG_RESULT_IN_PROGRESS,
    RECONFIG_RESULT_SUCCESS_PERFORMED,
};
use super::reconfig::Reconfig;
use makepad_network::{p2p::seal::hmac_sha256_parts, tls::constant_time_eq};

use super::{SctpEvent, SctpRichEvent, SendError, MAX_MESSAGE};
use std::collections::{BTreeMap, VecDeque};

pub(super) const RECEIVE_WINDOW: usize = 1 << 20;
const COOKIE_LIFE_MS: u64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Cookie {
    pub local_tag: u32,
    pub peer_tag: u32,
    pub local_tsn: u32,
    pub peer_tsn: u32,
    pub peer_window: u32,
    pub outbound: u16,
    pub peer_outbound: u16,
    pub reconfig: bool,
    pub local_port: u16,
    pub peer_port: u16,
    pub created: u64,
}

impl Cookie {
    pub fn encode(self, key: &[u8; 32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(72);
        for word in [self.local_tag, self.peer_tag, self.local_tsn, self.peer_tsn, self.peer_window] {
            out.extend_from_slice(&word.to_be_bytes());
        }
        for half in [self.outbound, self.peer_outbound, self.local_port, self.peer_port] {
            out.extend_from_slice(&half.to_be_bytes());
        }
        out.extend_from_slice(&self.created.to_be_bytes());
        out.extend_from_slice(&u32::from(self.reconfig).to_be_bytes());
        out.extend_from_slice(&hmac_sha256_parts(key, &[&out]));
        out
    }

    pub fn verify(wire: &[u8], key: &[u8; 32], now: u64) -> Option<Self> {
        if wire.len() != 72 || !constant_time_eq(&wire[40..], &hmac_sha256_parts(key, &[&wire[..40]])) {
            return None;
        }
        let created = u64::from_be_bytes(wire[28..36].try_into().ok()?);
        if now.checked_sub(created)? >= COOKIE_LIFE_MS {
            return None;
        }
        Some(Self {
            local_tag: u32_at(wire, 0), peer_tag: u32_at(wire, 4), local_tsn: u32_at(wire, 8),
            peer_tsn: u32_at(wire, 12), peer_window: u32_at(wire, 16), outbound: u16_at(wire, 20),
            peer_outbound: u16_at(wire, 22), local_port: u16_at(wire, 24), peer_port: u16_at(wire, 26),
            created, reconfig: u32_at(wire, 36) != 0,
        })
    }
}

pub(super) const SEND_BUFFER: usize = 1 << 20;
/// What a priority stream may queue beyond [`SEND_BUFFER`]: a full buffer of ordinary
/// messages never refuses it.
pub(super) const PRIORITY_RESERVE: usize = 256 * 1024;
const SACK_DELAY_MS: u64 = 200;
const SACK_ENTRIES: usize = (PATH_MTU - 28) / 4;

pub(super) struct Association {
    pub cookie: Cookie,
    pub rx: Receiver,
    pub tx: Sender,
    pub reconfig: Reconfig,
    pub heartbeat_due: u64,
    pub heartbeat_sent: Option<u64>,
    pub shutdown: bool,
    pub shutdown_ack_at: Option<u64>,
}

impl Association {
    #[cfg(test)]
    pub fn new(cookie: Cookie, now: u64) -> Self {
        Self::new_with_ext(cookie, now, false)
    }

    pub fn new_with_ext(cookie: Cookie, now: u64, webrtc_ext: bool) -> Self {
        Self {
            rx: Receiver::new(cookie, webrtc_ext),
            tx: Sender::new(cookie),
            reconfig: Reconfig::new(cookie),
            cookie,
            heartbeat_due: now.saturating_add(HEARTBEAT_MS),
            heartbeat_sent: None,
            shutdown: false,
            shutdown_ack_at: None,
        }
    }

    pub fn active(&mut self, now: u64) {
        self.heartbeat_due = now.saturating_add(HEARTBEAT_MS);
    }

    pub fn acknowledged(&mut self, now: u64) {
        self.tx.errors = 0;
        self.heartbeat_sent = None;
        self.active(now);
    }
}

// Extend wire TSNs into a monotonic local coordinate. Only the forward half
// of the serial space is meaningful relative to the cumulative point.
fn forward(cum: u64, tsn: u32) -> Option<u64> {
    let delta = tsn.wrapping_sub(cum as u32);
    (delta < 1 << 31).then(|| cum + u64::from(delta))
}

#[derive(Clone, Copy)]
struct Span {
    last: u64,
    begin: bool,
    end: bool,
    unordered: bool,
    stream: u16,
    ssn: u16,
    ppid: u32,
    size: usize,
}

impl Span {
    fn join(&mut self, right: Self) -> Result<(), ()> {
        if self.end
            || right.begin
            || self.stream != right.stream
            || self.unordered != right.unordered
            || (!self.unordered && self.ssn != right.ssn)
            || self.ppid != right.ppid
        {
            return Err(());
        }
        self.size += right.size;
        if self.size > MAX_MESSAGE {
            return Err(());
        }
        self.last = right.last;
        self.end = right.end;
        Ok(())
    }
}

enum Delivered {
    Legacy(SctpEvent),
    Rich(SctpRichEvent),
}

#[derive(Default)]
struct Stream {
    expected: u16,
    // None consumes the sequence number of a message with an unsupported PPID.
    ready: BTreeMap<u16, Option<Delivered>>,
}

struct DeferredReset {
    target: u64,
    streams: Vec<u16>,
    queued: Vec<(Span, Option<Delivered>)>,
}

pub(super) struct Receiver {
    pub cum: u64,
    pub inbound: u16,
    pub webrtc_ext: bool,
    gaps: BTreeMap<u64, u64>, // maximal inclusive TSN ranges above cum
    gap_chunks: usize,
    spans: BTreeMap<u64, Span>,
    parts: BTreeMap<u64, Vec<u8>>,
    streams: BTreeMap<u16, Stream>,
    deferred: Option<DeferredReset>,
    held: usize,
    duplicates: Vec<u8>,
    last_window: usize,
    pub sack_at: Option<u64>,
    packets_since_sack: u8,
    first: bool,
}

impl Receiver {
    fn new(cookie: Cookie, webrtc_ext: bool) -> Self {
        Self {
            cum: u64::from(cookie.peer_tsn.wrapping_sub(1)), inbound: cookie.peer_outbound, webrtc_ext,
            gaps: BTreeMap::new(), gap_chunks: 0, spans: BTreeMap::new(),
            parts: BTreeMap::new(), streams: BTreeMap::new(), deferred: None, held: 0,
            duplicates: Vec::new(), last_window: RECEIVE_WINDOW,
            sack_at: None, packets_since_sack: 0, first: true,
        }
    }

    fn window(&self) -> usize {
        RECEIVE_WINDOW.saturating_sub(self.held)
    }

    pub fn consume(&mut self, n: usize) {
        self.held -= n.max(1);
        if self.last_window < PATH_MTU && self.window() >= PATH_MTU {
            self.sack_at = Some(0);
        }
    }

    fn mark(&mut self, pos: u64) {
        let mut start = pos;
        let mut end = pos;
        if let Some((&key, _)) = self
            .gaps
            .range(..pos)
            .next_back()
            .filter(|(_, last)| **last + 1 == pos)
        {
            start = key;
            self.gaps.remove(&key);
        }
        if let Some(last) = self.gaps.remove(&(pos + 1)) {
            end = last;
        }
        self.gap_chunks += 1;
        if start == self.cum + 1 {
            self.gap_chunks -= (end - self.cum) as usize;
            self.cum = end;
        } else {
            self.gaps.insert(start, end);
        }
    }

    pub fn data(
        &mut self,
        d: Data<'_>,
        events: &mut VecDeque<SctpEvent>,
        rich: &mut VecDeque<SctpRichEvent>,
        drops: &mut u64,
        no_room: &mut u64,
    ) -> Result<(), ()> {
        if d.bytes.is_empty() {
            return Err(());
        }
        let pos = forward(self.cum, d.tsn);
        let duplicate = pos.is_none_or(|n| {
            n == self.cum
                || self
                    .gaps
                    .range(..=n)
                    .next_back()
                    .is_some_and(|(_, end)| *end >= n)
        });
        if duplicate {
            if self.duplicates.len() < 4 * SACK_ENTRIES {
                self.duplicates.extend_from_slice(&d.tsn.to_be_bytes());
            }
            self.sack_at = Some(0);
            *drops = drops.saturating_add(1);
            return Ok(());
        }
        let Some(pos) = pos else {
            return Ok(());
        };
        let high = self.gaps.last_key_value().map_or(self.cum, |(_, end)| *end);
        if pos > high {
            let holes = pos - self.cum - 1 - self.gap_chunks as u64;
            let worst = self.held as u64 + d.bytes.len() as u64 + holes * (u16::MAX as u64 - 16);
            if self.window() < d.bytes.len()
                || worst > (2 * RECEIVE_WINDOW) as u64
                || pos - self.cum > u16::MAX as u64
            {
                self.sack_at = Some(0);
                *no_room = no_room.saturating_add(1);
                return Ok(());
            }
        }
        if self.first || high > self.cum || pos != self.cum + 1 || d.flags & 8 != 0 {
            self.sack_at = Some(0);
        }
        self.first = false;
        self.mark(pos);
        self.held += d.bytes.len();
        let mut start = pos;
        let mut span = Span {
            last: pos,
            begin: d.flags & 2 != 0,
            end: d.flags & 1 != 0,
            unordered: d.flags & 4 != 0,
            stream: d.stream,
            ssn: d.ssn,
            ppid: d.ppid,
            size: d.bytes.len(),
        };
        self.parts.insert(pos, d.bytes.to_vec());
        if !span.begin {
            if let Some((&key, _)) = self
                .spans
                .range(..pos)
                .next_back()
                .filter(|(_, s)| s.last + 1 == pos)
            {
                if let Some(mut left) = self.spans.remove(&key) {
                    left.join(span)?;
                    start = key;
                    span = left;
                }
            }
        }
        if !span.end {
            if let Some(right) = self.spans.remove(&(span.last + 1)) {
                span.join(right)?;
            }
        }
        if !(span.begin && span.end) {
            self.spans.insert(start, span);
            return Ok(());
        }

        let Some(mut bytes) = self.parts.remove(&start) else {
            return Ok(());
        };
        bytes.reserve(span.size.saturating_sub(bytes.len()));
        for n in start + 1..=span.last {
            if let Some(part) = self.parts.remove(&n) {
                bytes.extend(part);
            }
        }
        let allow_dcep = self.webrtc_ext && span.ppid == PPID_DCEP;
        let valid = span.stream < self.inbound && (allow_dcep || matches!(span.ppid, 51 | 53 | 56 | 57));
        let event = if valid {
            if matches!(span.ppid, 56 | 57) {
                self.held = self.held.saturating_sub(bytes.len().saturating_sub(1));
                bytes = Vec::new();
            }
            if self.webrtc_ext {
                if span.ppid == PPID_DCEP {
                    Some(Delivered::Rich(SctpRichEvent::Dcep { stream: span.stream, bytes }))
                } else {
                    Some(Delivered::Rich(SctpRichEvent::Message {
                        stream: span.stream,
                        binary: matches!(span.ppid, 53 | 57),
                        bytes,
                    }))
                }
            } else {
                Some(Delivered::Legacy(SctpEvent::Message {
                    stream: span.stream,
                    binary: matches!(span.ppid, 53 | 57),
                    bytes,
                }))
            }
        } else {
            *drops = drops.saturating_add(1);
            self.held = self.held.saturating_sub(bytes.len().saturating_sub(1));
            None
        };
        if let Some(reset) = &mut self.deferred {
            if start > reset.target && (reset.streams.is_empty() || reset.streams.binary_search(&span.stream).is_ok()) {
                reset.queued.push((span, event));
                return Ok(());
            }
        }
        self.deliver(span, event, events, rich)
    }

    fn deliver(&mut self, span: Span, event: Option<Delivered>, events: &mut VecDeque<SctpEvent>, rich: &mut VecDeque<SctpRichEvent>) -> Result<(), ()> {
        let push_delivery = |del: Delivered, ev: &mut VecDeque<SctpEvent>, rv: &mut VecDeque<SctpRichEvent>| match del {
            Delivered::Legacy(e) => ev.push_back(e),
            Delivered::Rich(e) => rv.push_back(e),
        };
        if span.stream >= self.inbound || span.unordered {
            if let Some(e) = event {
                push_delivery(e, events, rich);
            } else {
                self.held = self.held.saturating_sub(1);
            }
            return Ok(());
        }
        let stream = self.streams.entry(span.stream).or_default();
        if stream.ready.contains_key(&span.ssn) {
            return Err(());
        }
        stream.ready.insert(span.ssn, event);
        while let Some(event) = stream.ready.remove(&stream.expected) {
            if let Some(e) = event {
                push_delivery(e, events, rich);
            } else {
                self.held = self.held.saturating_sub(1);
            }
            stream.expected = stream.expected.wrapping_add(1);
        }
        Ok(())
    }

    pub fn apply_forward_tsn(&mut self, ftsn: &ForwardTsn, events: &mut VecDeque<SctpEvent>, rich: &mut VecDeque<SctpRichEvent>) {
        if let Some(new_cum) = forward(self.cum, ftsn.new_cum_tsn) {
            if new_cum > self.cum {
                self.cum = new_cum;
                let stale: Vec<u64> = self.parts.range(..=new_cum).map(|(&k, _)| k).collect();
                for k in stale {
                    if let Some(b) = self.parts.remove(&k) { self.held = self.held.saturating_sub(b.len()); }
                }
                self.spans.retain(|&k, _| k > new_cum);
                let mut new_gaps = BTreeMap::new();
                self.gap_chunks = 0;
                for (&s, &e) in &self.gaps {
                    if e <= new_cum { continue; }
                    let ns = s.max(new_cum + 1);
                    if ns == self.cum + 1 { self.cum = e; }
                    else { self.gap_chunks += (e - ns + 1) as usize; new_gaps.insert(ns, e); }
                }
                self.gaps = new_gaps;
            }
        }
        let emit = |ev: Option<Delivered>, events: &mut VecDeque<SctpEvent>, rich: &mut VecDeque<SctpRichEvent>, held: &mut usize| match ev {
            Some(Delivered::Legacy(e)) => events.push_back(e),
            Some(Delivered::Rich(e)) => rich.push_back(e),
            None => *held = held.saturating_sub(1),
        };
        for &(sid, ssn) in &ftsn.streams {
            let stream = self.streams.entry(sid).or_default();
            let target = ssn.wrapping_add(1);
            if target.wrapping_sub(stream.expected) < 0x8000 {
                while stream.expected != target {
                    if let Some(ev) = stream.ready.remove(&stream.expected) { emit(ev, events, rich, &mut self.held); }
                    stream.expected = stream.expected.wrapping_add(1);
                }
            }
            while let Some(ev) = stream.ready.remove(&stream.expected) {
                emit(ev, events, rich, &mut self.held);
                stream.expected = stream.expected.wrapping_add(1);
            }
        }
        self.sack_at = Some(0);
    }

    pub fn request_reset(&mut self, last_tsn: u32, mut streams: Vec<u16>, rich: &mut VecDeque<SctpRichEvent>) -> u32 {
        streams.sort_unstable();
        streams.dedup();
        if streams.last().is_some_and(|&s| s >= self.inbound) {
            return RECONFIG_RESULT_DENIED;
        }
        if let Some(target) = forward(self.cum, last_tsn).filter(|&n| n > self.cum) {
            self.deferred = Some(DeferredReset { target, streams, queued: Vec::new() });
            return RECONFIG_RESULT_IN_PROGRESS;
        }
        self.reset_streams(streams, rich);
        RECONFIG_RESULT_SUCCESS_PERFORMED
    }

    pub fn finish_deferred_reset(&mut self, events: &mut VecDeque<SctpEvent>, rich: &mut VecDeque<SctpRichEvent>) -> Result<bool, ()> {
        let Some(reset) = self.deferred.take_if(|r| self.cum >= r.target) else { return Ok(false) };
        self.reset_streams(reset.streams, rich);
        for (span, event) in reset.queued {
            self.deliver(span, event, events, rich)?;
        }
        Ok(true)
    }

    fn reset_streams(&mut self, mut streams: Vec<u16>, rich: &mut VecDeque<SctpRichEvent>) {
        if streams.is_empty() {
            streams.extend(self.streams.keys().copied());
        }
        for stream in streams {
            if let Some(state) = self.streams.remove(&stream) {
                for event in state.ready.into_values() {
                    let size = match event {
                        Some(Delivered::Legacy(SctpEvent::Message { bytes, .. }))
                        | Some(Delivered::Rich(SctpRichEvent::Message { bytes, .. } | SctpRichEvent::Dcep { bytes, .. })) => bytes.len().max(1),
                        _ => 1,
                    };
                    self.consume(size);
                }
            }
            rich.push_back(SctpRichEvent::StreamReset { stream });
        }
    }

    pub fn end_packet(&mut self, now: u64) {
        self.packets_since_sack = self.packets_since_sack.saturating_add(1);
        if self.packets_since_sack >= 2 || !self.gaps.is_empty() {
            self.sack_at = Some(0);
        } else {
            self.sack_at
                .get_or_insert(now.saturating_add(SACK_DELAY_MS));
        }
    }

    pub fn sack(&mut self, c: Cookie) -> Vec<u8> {
        let mut gaps = Vec::new();
        for (&start, &end) in self.gaps.iter().take(SACK_ENTRIES) {
            gaps.extend_from_slice(&((start - self.cum) as u16).to_be_bytes());
            gaps.extend_from_slice(&((end - self.cum) as u16).to_be_bytes());
        }
        self.duplicates.truncate(4 * SACK_ENTRIES - gaps.len());
        self.last_window = self.window();
        let s = Sack {
            cum: self.cum as u32,
            window: self.last_window as u32,
            gaps: &gaps,
            duplicates: &self.duplicates,
        };
        let p = packet(c.local_port, c.peer_port, c.peer_tag, &[Chunk::Sack(s)]);
        self.duplicates.clear();
        self.sack_at = None;
        self.packets_since_sack = 0;
        p
    }
}

pub(super) const HEARTBEAT_MS: u64 = 15_000;
pub(super) const MAX_RETRANS: u8 = 10;
// Maximum padded DATA chunk in an SCTP packet at this MTU.
const PMDCS: usize = DATA_PAYLOAD + 16;

#[derive(Clone)]
struct Outbound {
    flags: u8,
    stream: u16,
    ssn: u16,
    ppid: u32,
    bytes: Vec<u8>,
    policy: SendPolicy,
    created_at: u64,
    retransmits: u16,
    abandoned: bool,
    gap_acked: bool,
    sent_at: u64,
    retransmitted: bool,
    misses: u8,
    fast_done: bool,
    in_flight: bool,
    needs_retry: bool,
}

impl Outbound {
    fn wire_size(&self) -> usize {
        (self.bytes.len() + 19) & !3
    }
    fn expired(&self, now: u64) -> bool {
        self.policy.max_retransmits.is_some_and(|m| self.retransmits >= m)
            || self.policy.max_packet_life_time_ms.is_some_and(|ms| now.saturating_sub(self.created_at) >= u64::from(ms))
    }
}

pub(super) struct Sender {
    pub outbound: u16,
    pending: VecDeque<Outbound>,
    /// The chunks of the priority streams' messages: sent ahead of `pending` at its next
    /// message boundary, so one message's fragments always take consecutive TSNs.
    priority: VecDeque<Outbound>,
    flight: VecDeque<Outbound>, // one entry per TSN, including gap acknowledgements
    sequences: BTreeMap<u16, u16>,
    pub stream_buffered: BTreeMap<u16, usize>,
    /// The part of `stream_buffered` that was never transmitted.
    stream_unsent: BTreeMap<u16, usize>,
    pub pending_forward_tsn: Option<ForwardTsn>,
    pub buffered: usize,
    cum: u64,
    window: usize,
    flight_wire: usize,
    flight_data: usize,
    retry_from: Option<u64>, // earliest possible pending retransmission
    fast_packet: bool,
    recovery_end: Option<u64>,
    timeout_packet_sent: bool,
    cwnd: usize,
    ssthresh: usize,
    partial_acked: usize,
    karn_limit: u64,
    srtt: Option<f64>,
    rttvar: f64,
    pub rto: u64,
    pub t3: Option<u64>,
    pub errors: u8,
    probing: bool,
    last_data: Option<u64>,
}

impl Sender {
    fn new(c: Cookie) -> Self {
        Self {
            outbound: c.outbound,
            pending: VecDeque::new(), priority: VecDeque::new(), flight: VecDeque::new(),
            sequences: BTreeMap::new(), stream_buffered: BTreeMap::new(), stream_unsent: BTreeMap::new(),
            pending_forward_tsn: None, buffered: 0,
            cum: u64::from(c.local_tsn.wrapping_sub(1)), window: c.peer_window as usize,
            flight_wire: 0, flight_data: 0, retry_from: None,
            fast_packet: false, recovery_end: None, timeout_packet_sent: false,
            cwnd: (4 * PMDCS).min((2 * PMDCS).max(4344)), ssthresh: c.peer_window as usize,
            partial_acked: 0, karn_limit: 0, srtt: None, rttvar: 0.0, rto: 1000,
            t3: None, errors: 0, probing: false, last_data: None,
        }
    }

    pub fn enqueue_with_policy(
        &mut self,
        stream: u16,
        ppid: u32,
        input: &[u8],
        policy: SendPolicy,
        now: u64,
        priority: bool,
    ) -> Result<(), SendError> {
        if stream >= self.outbound || input.len() > MAX_MESSAGE {
            return Err(SendError::Invalid);
        }
        let bytes = if input.is_empty() && matches!(ppid, 56 | 57) { &[0u8][..] } else { input };
        if bytes.is_empty() {
            return Err(SendError::Invalid);
        }
        let limit = if priority { SEND_BUFFER + PRIORITY_RESERVE } else { SEND_BUFFER };
        if limit.saturating_sub(self.buffered) < bytes.len() {
            return Err(SendError::Full);
        }
        let ssn = if policy.unordered {
            0
        } else {
            let entry = self.sequences.entry(stream).or_default();
            let cur = *entry;
            *entry = cur.wrapping_add(1);
            cur
        };
        let u_bit = if policy.unordered { 4u8 } else { 0u8 };
        let queue = if priority { &mut self.priority } else { &mut self.pending };
        for (i, part) in bytes.chunks(DATA_PAYLOAD).enumerate() {
            let flags = u_bit | (2 * u8::from(i == 0)) | u8::from((i + 1) * DATA_PAYLOAD >= bytes.len());
            queue.push_back(Outbound {
                flags, stream, ssn, ppid, bytes: part.to_vec(), policy, created_at: now,
                retransmits: 0, abandoned: false, gap_acked: false, sent_at: 0,
                retransmitted: false, misses: 0, fast_done: false, in_flight: false, needs_retry: false,
            });
        }
        self.buffered += bytes.len();
        *self.stream_buffered.entry(stream).or_default() += bytes.len();
        *self.stream_unsent.entry(stream).or_default() += bytes.len();
        Ok(())
    }

    fn has_pending(&self) -> bool {
        !self.pending.is_empty() || !self.priority.is_empty()
    }

    /// The queue the next new chunk comes from: the ordinary one while a message of it is part
    /// sent, else the priority one while it holds anything.
    fn next_queue(&mut self) -> &mut VecDeque<Outbound> {
        let mid_message = self.pending.front().is_some_and(|o| o.flags & 2 == 0);
        if mid_message || self.priority.is_empty() { &mut self.pending } else { &mut self.priority }
    }

    pub fn buffered_for_stream(&self, stream: u16) -> usize {
        self.stream_buffered.get(&stream).copied().unwrap_or(0)
    }

    pub fn unsent_for_stream(&self, stream: u16) -> usize {
        self.stream_unsent.get(&stream).copied().unwrap_or(0)
    }

    pub fn last_assigned_tsn(&self) -> u32 {
        self.highest() as u32
    }

    pub fn reset_stream(&mut self, stream: u16) {
        self.sequences.remove(&stream);
    }

    fn sub_buffered(&mut self, stream: u16, len: usize) {
        self.buffered = self.buffered.saturating_sub(len);
        if let Some(entry) = self.stream_buffered.get_mut(&stream) {
            *entry = entry.saturating_sub(len);
            if *entry == 0 { self.stream_buffered.remove(&stream); }
        }
    }

    fn advance_abandoned(&mut self) {
        let mut streams = Vec::new();
        let mut any = false;
        while self.flight.front().is_some_and(|o| o.abandoned || (any && o.gap_acked)) {
            let Some(out) = self.flight.pop_front() else { break; };
            self.cum += 1;
            if out.abandoned {
                any = true;
                if out.flags & 4 == 0 {
                    if let Some(entry) = streams.iter_mut().find(|(s, _)| *s == out.stream) {
                        entry.1 = out.ssn;
                    } else {
                        streams.push((out.stream, out.ssn));
                    }
                }
            }
            if out.in_flight {
                self.flight_wire = self.flight_wire.saturating_sub(out.wire_size());
                self.flight_data = self.flight_data.saturating_sub(out.bytes.len());
            }
            self.sub_buffered(out.stream, out.bytes.len());
        }
        if any {
            self.pending_forward_tsn = Some(ForwardTsn { new_cum_tsn: self.cum as u32, streams });
            if self.flight.is_empty() { self.t3 = None; }
        }
    }

    fn wire(c: Cookie, tsn: u64, out: &Outbound) -> Vec<u8> {
        packet(
            c.local_port,
            c.peer_port,
            c.peer_tag,
            &[Chunk::Data(Data {
                flags: out.flags,
                tsn: tsn as u32,
                stream: out.stream,
                ssn: out.ssn,
                ppid: out.ppid,
                bytes: &out.bytes,
            })],
        )
    }

    pub fn peer_window(&self) -> u32 {
        self.window as u32
    }

    fn highest(&self) -> u64 {
        self.cum + self.flight.len() as u64
    }

    pub fn sample(&mut self, ms: u64) {
        let r = ms as f64;
        if let Some(s) = self.srtt {
            self.rttvar = 0.75 * self.rttvar + 0.25 * (s - r).abs();
            self.srtt = Some(0.875 * s + 0.125 * r);
        } else {
            self.srtt = Some(r);
            self.rttvar = r / 2.0;
        }
        self.rto = (self.srtt.unwrap_or(r) + (4.0 * self.rttvar).max(1.0))
            .ceil()
            .clamp(1000.0, 60_000.0) as u64;
    }

    fn retry(&mut self, tsn: u64, now: u64) {
        let Some(idx) = tsn.checked_sub(self.cum + 1).map(|d| d as usize) else { return; };
        let Some(out) = self.flight.get_mut(idx) else { return; };
        if out.in_flight {
            self.flight_wire = self.flight_wire.saturating_sub(out.wire_size());
            self.flight_data = self.flight_data.saturating_sub(out.bytes.len());
            out.in_flight = false;
        }
        if out.expired(now) {
            out.abandoned = true;
            out.needs_retry = false;
            return;
        }
        out.needs_retry = true;
        self.retry_from = Some(self.retry_from.map_or(tsn, |first| first.min(tsn)));
    }

    fn timeout(&mut self, now: u64) {
        self.probing = self.window == 0;
        if !self.probing || !self.flight.is_empty() {
            self.errors += 1;
            self.rto = (self.rto * 2).min(60_000);
        }
        if !self.probing {
            self.ssthresh = (self.cwnd / 2).max(4 * PMDCS);
            self.cwnd = PMDCS;
            self.partial_acked = 0;
            self.recovery_end = None;
        }
        self.fast_packet = false;
        self.timeout_packet_sent = false;
        for i in 0..self.flight.len() {
            if !self.flight[i].gap_acked && !self.flight[i].abandoned {
                self.retry(self.cum + i as u64 + 1, now);
            }
        }
        self.advance_abandoned();
        self.t3 = (!self.flight.is_empty()).then(|| now.saturating_add(self.rto));
    }

    pub fn transmit(&mut self, c: Cookie, now: u64) -> Option<Vec<u8>> {
        if let Some(ftsn) = self.pending_forward_tsn.take() {
            return Some(packet(c.local_port, c.peer_port, c.peer_tag, &[Chunk::ForwardTsn(&ftsn.encode())]));
        }
        if self.flight.is_empty() && self.has_pending() {
            if let Some(last) = self.last_data {
                let idle_rtos = now.saturating_sub(last) / self.rto;
                if idle_rtos > 0 {
                    self.cwnd = self
                        .cwnd
                        .min((self.cwnd >> idle_rtos.min(usize::BITS as u64 - 1)).max(4 * PMDCS));
                }
            }
        }
        let expired = self.t3.is_some_and(|t| t <= now);
        if expired {
            self.timeout(now);
            if let Some(ftsn) = self.pending_forward_tsn.take() {
                return Some(packet(c.local_port, c.peer_port, c.peer_tag, &[Chunk::ForwardTsn(&ftsn.encode())]));
            }
        }
        if self.errors > MAX_RETRANS || self.timeout_packet_sent || (self.probing && !expired) {
            return None;
        }

        let retry = self.retry_from.and_then(|first| {
            let first = first.max(self.cum + 1);
            (first..=self.highest())
                .find(|tsn| self.flight.get((*tsn - self.cum - 1) as usize).is_some_and(|o| o.needs_retry && !o.abandoned))
        });
        self.retry_from = retry;
        if let Some(tsn) = retry {
            if !self.fast_packet && self.flight_wire >= self.cwnd {
                return None;
            }
            self.fast_packet = false;
            self.retry_from = Some(tsn + 1);
            self.karn_limit = self.highest();
            let out = self.flight.get_mut((tsn - self.cum - 1) as usize)?;
            out.in_flight = true;
            out.retransmitted = true;
            out.retransmits = out.retransmits.saturating_add(1);
            out.needs_retry = false;
            out.sent_at = now;
            self.flight_wire += out.wire_size();
            self.flight_data += out.bytes.len();
            self.timeout_packet_sent = expired;
            self.last_data = Some(now);
            return Some(Self::wire(c, tsn, out));
        }
        if self.flight_wire >= self.cwnd || !self.has_pending() {
            return None;
        }
        let available = self.window.saturating_sub(self.flight_data);
        if available == 0 {
            if self.window == 0 {
                self.t3.get_or_insert(now.saturating_add(self.rto));
            }
            if !expired || !self.probing || !self.flight.is_empty() {
                return None;
            }
        }
        let queue = self.next_queue();
        let mut out = queue.pop_front()?;
        if available > 0 && out.bytes.len() > available {
            // Keep the SSN and B/E boundaries when the remaining window is
            // smaller than the next unsent fragment.
            let tail = out.bytes.split_off(available);
            let mut rest = out.clone();
            rest.bytes = tail;
            rest.flags &= !2;
            queue.push_front(rest);
            out.flags &= !1;
        }
        if let Some(unsent) = self.stream_unsent.get_mut(&out.stream) {
            *unsent -= out.bytes.len();
            if *unsent == 0 { self.stream_unsent.remove(&out.stream); }
        }
        let tsn = self.highest() + 1;
        self.flight_wire += out.wire_size();
        self.flight_data += out.bytes.len();
        out.in_flight = true;
        out.sent_at = now;
        self.t3.get_or_insert(now.saturating_add(self.rto));
        self.timeout_packet_sent = expired;
        self.last_data = Some(now);
        let p = Self::wire(c, tsn, &out);
        self.flight.push_back(out);
        Some(p)
    }

    // None means an acknowledgement outside the range we actually sent.
    // A stale acknowledgement changes neither the window nor the timers.
    pub fn ack(&mut self, s: Sack<'_>, now: u64, cumulative_only: bool) -> Option<bool> {
        let Some(cum) = forward(self.cum, s.cum) else {
            return Some(false);
        };
        let high = self.highest();
        if cum > high
            || s.gaps
                .chunks_exact(4)
                .any(|g| cum + u64::from(u16_at(g, 2)) > high)
        {
            return None;
        }

        let advanced = cum > self.cum;
        let full = self.flight_wire >= self.cwnd;
        let in_recovery = self.recovery_end.is_some();
        let probe_response = self.probing;
        let mut acked = 0;
        let mut sample = None;
        let mut htna = cum;
        for tsn in self.cum + 1..=cum {
            let Some(out) = self.flight.pop_front() else { break; };
            self.sub_buffered(out.stream, out.bytes.len());
            if !out.gap_acked {
                acked += out.wire_size();
            }
            if out.in_flight {
                self.flight_wire = self.flight_wire.saturating_sub(out.wire_size());
                self.flight_data = self.flight_data.saturating_sub(out.bytes.len());
            }
            if !out.gap_acked && !out.retransmitted && tsn > self.karn_limit {
                sample.get_or_insert(now.saturating_sub(out.sent_at));
            }
        }
        self.cum = cum;
        let mut gaps = s.gaps.chunks_exact(4).peekable();
        let mut reneged = false;
        let mut first_acked = false;
        for (i, out) in self.flight.iter_mut().enumerate() {
            if cumulative_only {
                break;
            } // SHUTDOWN supplies no gap information.
            let offset = i + 1;
            while gaps
                .peek()
                .is_some_and(|g| usize::from(u16_at(g, 2)) < offset)
            {
                gaps.next();
            }
            let included = gaps
                .peek()
                .is_some_and(|g| usize::from(u16_at(g, 0)) <= offset);
            let tsn = cum + offset as u64;
            if included && !out.gap_acked {
                htna = tsn;
                acked += out.wire_size();
                if out.in_flight {
                    self.flight_wire -= out.wire_size();
                    self.flight_data -= out.bytes.len();
                    out.in_flight = false;
                }
                out.needs_retry = false;
                if !out.retransmitted && tsn > self.karn_limit {
                    sample.get_or_insert(now.saturating_sub(out.sent_at));
                }
                first_acked |= i == 0;
            } else if !included && out.gap_acked {
                // A receiver may renege on a gap ACK. Retain its data through
                // cumulative acknowledgement and recover it under T3.
                out.in_flight = true;
                self.flight_wire += out.wire_size();
                self.flight_data += out.bytes.len();
                reneged = true;
            }
            out.gap_acked = included;
        }
        let indicate_to = if advanced && in_recovery {
            s.gaps
                .last_chunk::<4>()
                .map_or(htna, |g| cum + u64::from(u16_at(g, 2)))
        } else {
            htna
        };
        let mut fast = false;
        for tsn in cum + 1..indicate_to {
            let idx = (tsn - cum - 1) as usize;
            let Some(out) = self.flight.get_mut(idx) else { break; };
            if !out.gap_acked && !out.abandoned && !out.fast_done {
                out.misses = out.misses.saturating_add(1);
                if out.misses == 3 {
                    out.fast_done = true;
                    let is_pr = out.expired(now);
                    self.retry(tsn, now);
                    if !is_pr { fast = true; }
                }
            }
        }
        self.advance_abandoned();
        if fast && !in_recovery {
            self.ssthresh = (self.cwnd / 2).max(4 * PMDCS);
            self.cwnd = self.ssthresh;
            self.partial_acked = 0;
            self.recovery_end = Some(high);
            self.fast_packet = true;
        } else if !in_recovery && !self.probing {
            if self.cwnd <= self.ssthresh {
                if full {
                    self.cwnd += acked.min(PMDCS);
                }
            } else {
                self.partial_acked = self.partial_acked.saturating_add(acked);
                if full && self.partial_acked >= self.cwnd {
                    self.partial_acked -= self.cwnd;
                    self.cwnd += PMDCS;
                }
            }
        }
        if self.recovery_end.is_some_and(|end| cum >= end) {
            self.recovery_end = None;
        }
        if let Some(ms) = sample {
            self.sample(ms);
            self.karn_limit = high; // take at most one sample from a flight
        }
        if self.probing
            && s.window > 0
            && !advanced
            && !self.flight.is_empty()
            && !self.flight[0].gap_acked
        {
            self.retry(self.cum + 1, now);
            self.advance_abandoned();
        }
        self.window = s.window as usize;
        if self.window > 0 || advanced {
            self.probing = false;
        }
        if acked > 0 || advanced || probe_response {
            self.errors = 0;
            self.timeout_packet_sent = false;
        }
        if self.flight.is_empty() && (self.window > 0 || !self.has_pending()) {
            self.t3 = None;
            self.partial_acked = 0;
        } else if advanced || first_acked || reneged || self.t3.is_none() {
            self.t3 = Some(now.saturating_add(self.rto));
        }
        Some(advanced || acked > 0 || probe_response)
    }
}

#[cfg(test)]
impl Association {
    pub fn set_sequences(&mut self, stream: u16, ssn: u16) {
        self.tx.sequences.insert(stream, ssn);
        self.rx.streams.entry(stream).or_default().expected = ssn;
    }
}
