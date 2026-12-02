use super::chunk::*;
use makepad_network::{p2p::seal::hmac_sha256_parts, tls::constant_time_eq};

use super::{SctpEvent, SendError};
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
    pub local_port: u16,
    pub peer_port: u16,
    pub created: u64,
}

impl Cookie {
    pub fn encode(self, key: &[u8; 32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(68);
        for word in [
            self.local_tag,
            self.peer_tag,
            self.local_tsn,
            self.peer_tsn,
            self.peer_window,
        ] {
            out.extend_from_slice(&word.to_be_bytes());
        }
        for half in [
            self.outbound,
            self.peer_outbound,
            self.local_port,
            self.peer_port,
        ] {
            out.extend_from_slice(&half.to_be_bytes());
        }
        out.extend_from_slice(&self.created.to_be_bytes());
        out.extend_from_slice(&hmac_sha256_parts(key, &[&out]));
        out
    }

    pub fn verify(wire: &[u8], key: &[u8; 32], now: u64) -> Option<Self> {
        if wire.len() != 68
            || !constant_time_eq(&wire[36..], &hmac_sha256_parts(key, &[&wire[..36]]))
        {
            return None;
        }
        let created = u64::from_be_bytes(wire[28..36].try_into().ok()?);
        if now.checked_sub(created)? >= COOKIE_LIFE_MS {
            return None;
        }
        Some(Self {
            local_tag: u32_at(wire, 0),
            peer_tag: u32_at(wire, 4),
            local_tsn: u32_at(wire, 8),
            peer_tsn: u32_at(wire, 12),
            peer_window: u32_at(wire, 16),
            outbound: u16_at(wire, 20),
            peer_outbound: u16_at(wire, 22),
            local_port: u16_at(wire, 24),
            peer_port: u16_at(wire, 26),
            created,
        })
    }
}

pub(super) const MAX_MESSAGE: usize = 65_536;
pub(super) const SEND_BUFFER: usize = 1 << 20;
const SACK_DELAY_MS: u64 = 200;
const SACK_ENTRIES: usize = (PATH_MTU - 28) / 4;

pub(super) struct Association {
    pub cookie: Cookie,
    pub rx: Receiver,
    pub tx: Sender,
    pub heartbeat_due: u64,
    pub heartbeat_sent: Option<u64>,
    pub shutdown: bool,
    pub shutdown_ack_at: Option<u64>,
}

impl Association {
    pub fn new(cookie: Cookie, now: u64) -> Self {
        Self {
            rx: Receiver::new(cookie.peer_tsn),
            tx: Sender::new(cookie),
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

#[derive(Default)]
struct Stream {
    expected: u16,
    // None consumes the sequence number of a message with an unsupported PPID.
    ready: BTreeMap<u16, Option<SctpEvent>>,
}

pub(super) struct Receiver {
    pub cum: u64,
    gaps: BTreeMap<u64, u64>, // maximal inclusive TSN ranges above cum
    gap_chunks: usize,
    spans: BTreeMap<u64, Span>,
    parts: BTreeMap<u64, Vec<u8>>,
    streams: BTreeMap<u16, Stream>,
    held: usize,
    duplicates: Vec<u8>,
    last_window: usize,
    pub sack_at: Option<u64>,
    packets_since_sack: u8,
    first: bool,
}

impl Receiver {
    fn new(tsn: u32) -> Self {
        Self {
            cum: u64::from(tsn.wrapping_sub(1)),
            gaps: BTreeMap::new(),
            gap_chunks: 0,
            spans: BTreeMap::new(),
            parts: BTreeMap::new(),
            streams: BTreeMap::new(),
            held: 0,
            duplicates: Vec::new(),
            last_window: RECEIVE_WINDOW,
            sack_at: None,
            packets_since_sack: 0,
            first: true,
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
        let pos = pos.unwrap();
        let high = self.gaps.last_key_value().map_or(self.cum, |(_, end)| *end);
        if pos > high {
            // Leave room for *every* gap we commit to acknowledging. An SCTP
            // chunk length is u16; a peer need not use our outbound PMTU.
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
                let mut left = self.spans.remove(&key).unwrap();
                left.join(span)?;
                start = key;
                span = left;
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

        let mut bytes = self.parts.remove(&start).unwrap();
        bytes.reserve(span.size - bytes.len());
        for n in start + 1..=span.last {
            bytes.extend(self.parts.remove(&n).unwrap());
        }
        let valid = span.stream != u16::MAX && matches!(span.ppid, 51 | 53 | 56 | 57);
        let event = if valid {
            if matches!(span.ppid, 56 | 57) {
                self.held -= bytes.len() - 1; // Charge one byte until an empty delivery is polled.
                bytes = Vec::new();
            }
            Some(SctpEvent::Message {
                stream: span.stream,
                binary: matches!(span.ppid, 53 | 57),
                bytes,
            })
        } else {
            *drops = drops.saturating_add(1);
            // Keep one byte of receive credit for an ordered SSN placeholder.
            self.held -= bytes.len() - 1;
            None
        };
        if span.stream == u16::MAX || span.unordered {
            if let Some(e) = event {
                events.push_back(e);
            } else {
                self.held -= 1;
            }
            return Ok(());
        }
        let stream = self.streams.entry(span.stream).or_default();
        if stream.ready.contains_key(&span.ssn) {
            // Distinct TSNs cannot carry the same outstanding ordered SSN.
            return Err(());
        }
        stream.ready.insert(span.ssn, event);
        while let Some(event) = stream.ready.remove(&stream.expected) {
            if let Some(e) = event {
                events.push_back(e);
            } else {
                self.held -= 1;
            }
            stream.expected = stream.expected.wrapping_add(1);
        }
        Ok(())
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
}

pub(super) struct Sender {
    pending: VecDeque<Outbound>,
    flight: VecDeque<Outbound>, // one entry per TSN, including gap acknowledgements
    sequences: BTreeMap<u16, u16>,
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
            pending: VecDeque::new(),
            flight: VecDeque::new(),
            sequences: BTreeMap::new(),
            buffered: 0,
            cum: u64::from(c.local_tsn.wrapping_sub(1)),
            window: c.peer_window as usize,
            flight_wire: 0,
            flight_data: 0,
            retry_from: None,
            fast_packet: false,
            recovery_end: None,
            timeout_packet_sent: false,
            cwnd: (4 * PMDCS).min((2 * PMDCS).max(4344)),
            ssthresh: c.peer_window as usize,
            partial_acked: 0,
            karn_limit: 0,
            srtt: None,
            rttvar: 0.0,
            rto: 1000,
            t3: None,
            errors: 0,
            probing: false,
            last_data: None,
        }
    }

    pub fn enqueue(
        &mut self,
        stream: u16,
        outbound: u16,
        binary: bool,
        input: &[u8],
    ) -> Result<(), SendError> {
        if stream >= outbound || input.len() > MAX_MESSAGE {
            return Err(SendError::Invalid);
        }
        if SEND_BUFFER - self.buffered < input.len().max(1) {
            return Err(SendError::Full);
        }
        let ssn = self.sequences.entry(stream).or_default();
        let (ppid, bytes) = match (binary, input.is_empty()) {
            (true, false) => (53, input),
            (false, false) => (51, input),
            (true, true) => (57, &[0][..]),
            (false, true) => (56, &[0][..]),
        };
        for (i, part) in bytes.chunks(DATA_PAYLOAD).enumerate() {
            let flags = 2 * u8::from(i == 0) + u8::from((i + 1) * DATA_PAYLOAD >= bytes.len());
            self.pending.push_back(Outbound {
                flags,
                stream,
                ssn: *ssn,
                ppid,
                bytes: part.to_vec(),
                gap_acked: false,
                sent_at: 0,
                retransmitted: false,
                misses: 0,
                fast_done: false,
                in_flight: false,
                needs_retry: false,
            });
        }
        *ssn = ssn.wrapping_add(1);
        self.buffered += bytes.len();
        Ok(())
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
        self.rto = (self.srtt.unwrap() + (4.0 * self.rttvar).max(1.0))
            .ceil()
            .clamp(1000.0, 60_000.0) as u64;
    }

    fn retry(&mut self, tsn: u64) {
        let out = &mut self.flight[(tsn - self.cum - 1) as usize];
        if out.in_flight {
            self.flight_wire -= out.wire_size();
            self.flight_data -= out.bytes.len();
            out.in_flight = false;
        }
        out.needs_retry = true;
        self.retry_from = Some(self.retry_from.map_or(tsn, |first| first.min(tsn)));
    }

    fn timeout(&mut self, now: u64) {
        self.probing = self.window == 0;
        // Waiting one RTO before the first probe is not itself a missed response.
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
            if !self.flight[i].gap_acked {
                self.retry(self.cum + i as u64 + 1);
            }
        }
        self.t3 = Some(now.saturating_add(self.rto));
    }

    pub fn transmit(&mut self, c: Cookie, now: u64) -> Option<Vec<u8>> {
        if self.flight.is_empty() && !self.pending.is_empty() {
            if let Some(last) = self.last_data {
                let idle_rtos = now.saturating_sub(last) / self.rto;
                if idle_rtos > 0 {
                    // Window decay during idle RTOs never increases cwnd.
                    self.cwnd = self
                        .cwnd
                        .min((self.cwnd >> idle_rtos.min(usize::BITS as u64 - 1)).max(4 * PMDCS));
                }
            }
        }
        let expired = self.t3.is_some_and(|t| t <= now);
        if expired {
            self.timeout(now);
        }
        if self.errors > MAX_RETRANS || self.timeout_packet_sent || (self.probing && !expired) {
            return None;
        }

        let retry = self.retry_from.and_then(|first| {
            // Cumulative and gap ACKs may have removed a marked chunk.
            // Each consecutive pass resumes at the last position visited.
            let first = first.max(self.cum + 1);
            (first..=self.highest())
                .find(|tsn| self.flight[(tsn - self.cum - 1) as usize].needs_retry)
        });
        self.retry_from = retry;
        if let Some(tsn) = retry {
            if !self.fast_packet && self.flight_wire >= self.cwnd {
                return None;
            }
            self.fast_packet = false;
            self.retry_from = Some(tsn + 1);
            self.karn_limit = self.highest();
            let out = &mut self.flight[(tsn - self.cum - 1) as usize];
            out.in_flight = true;
            out.retransmitted = true;
            out.needs_retry = false;
            out.sent_at = now;
            self.flight_wire += out.wire_size();
            self.flight_data += out.bytes.len();
            self.timeout_packet_sent = expired;
            self.last_data = Some(now);
            return Some(Self::wire(c, tsn, out));
        }
        if self.flight_wire >= self.cwnd || self.pending.is_empty() {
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
        let mut out = self.pending.pop_front()?;
        if available > 0 && out.bytes.len() > available {
            // Keep the SSN and B/E boundaries when the remaining window is
            // smaller than the next unsent fragment.
            let tail = out.bytes.split_off(available);
            let mut rest = out.clone();
            rest.bytes = tail;
            rest.flags &= !2;
            self.pending.push_front(rest);
            out.flags &= !1;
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
            let out = self.flight.pop_front().unwrap();
            self.buffered -= out.bytes.len();
            if !out.gap_acked {
                acked += out.wire_size();
            }
            if out.in_flight {
                self.flight_wire -= out.wire_size();
                self.flight_data -= out.bytes.len();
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
            let out = &mut self.flight[(tsn - cum - 1) as usize];
            if !out.gap_acked && !out.fast_done {
                out.misses = out.misses.saturating_add(1);
                if out.misses == 3 {
                    out.fast_done = true;
                    self.retry(tsn);
                    fast = true;
                }
            }
        }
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
            self.retry(cum + 1);
        }
        self.window = s.window as usize;
        if self.window > 0 || advanced {
            self.probing = false;
        }
        if acked > 0 || advanced || probe_response {
            self.errors = 0;
            self.timeout_packet_sent = false;
        }
        if self.flight.is_empty() && (self.window > 0 || self.pending.is_empty()) {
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
