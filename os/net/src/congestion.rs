//! Byte-counted NewReno, the delivery scoreboard (SACK loss detection, RFC 6675, and RACK,
//! RFC 8985) and the send clock.
//! Transmission times are monotonic nanoseconds. RTT estimates use microseconds.
use super::{seq_le, seq_lt, MSS, TX_CAP};
use std::collections::VecDeque;

pub(super) const RTO_MIN_MS: u64 = 100;
/// The retransmission timeout until a round trip has been measured (RFC 6298 2.1): a shorter
/// one resends every segment of a path slower than it, and so never gets a clean sample.
pub(super) const RTO_INITIAL_NS: u64 = 1_000_000_000;
pub(super) const RTO_MAX_NS: u64 = 4_000_000_000;
/// SACKed segments above an unacknowledged one that make it lost (RFC 6675 `DupThresh`).
const DUP_THRESH: usize = 3;
/// A data segment's bytes on the wire beyond its payload: preamble and gap (20), Ethernet
/// header and FCS (18), IPv4 and TCP headers (40).
const WIRE_OVERHEAD: u64 = 78;
/// The link speed taken when the device does not say (Mbit/s).
const DEFAULT_LINK_MBPS: u64 = 1000;

/// How late the send clock may run and still make up for it. The segments of a longer delay
/// are not sent together: they would fill the queues of the path.
pub(super) const LATE_NS: u64 = 2_000_000;

/// Nanoseconds a segment of `n` payload bytes and its framing take on a link of `link_mbps`
/// Mbit/s (0: unknown, taken as 1 GbE).
fn frame_ns(n: usize, link_mbps: u32) -> u64 {
    let mbps = if link_mbps == 0 { DEFAULT_LINK_MBPS } else { u64::from(link_mbps) };
    ((n as u64 + WIRE_OVERHEAD) * 8_000).div_ceil(mbps)
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct Block {
    pub start: u32,
    pub end: u32,
}

impl Block {
    pub fn len(self) -> usize {
        self.end.wrapping_sub(self.start) as usize
    }
}

#[derive(Clone, Copy)]
struct Sent {
    bytes: Block,
    at: u64,
    retransmitted: bool,
    sacked: bool,
}

impl Sent {
    /// `rto_ns`: when the last retransmission timeout fired (everything sent before it is lost).
    fn rack_deadline(&self, latest: (u64, u32, u64), reorder: u64, rto_ns: u64) -> Option<u64> {
        let (at, end, rtt) = latest;
        let older = if self.retransmitted {
            // A retransmit at the instant we learn of a delivery is newer,
            // even if its sequence number precedes that of the delivered data.
            self.at < at
        } else {
            // The delivered data may be a retransmission whose original arrived late: an
            // original above it is still on its way unless a timeout found the flight lost.
            self.at <= at && (seq_lt(self.bytes.end, end) || self.at < rto_ns)
        };
        (older && !self.sacked).then(|| self.at + rtt + reorder)
    }
}

pub(super) struct Congestion {
    pub cwnd: usize,
    pub ssthresh: usize,
    pub in_flight: usize,
    pub srtt_us: u64,
    pub rttvar_us: u64,
    min_rtt_us: u64,
    mss: usize,
    /// The peer selectively acknowledges (RFC 2018).
    sack: bool,
    credit: usize,
    recovery: Option<u32>,
    sent: VecDeque<Sent>,
    /// The segments and bytes of `sent` the peer has SACKed.
    sacked: (usize, usize),
    // RACK orders equal timestamps by the right edge of the segment.
    delivered: Option<(u64, u32, u64)>,
    /// When the last retransmission timeout fired.
    rto_ns: u64,
    pub rack_ns: Option<u64>,
    pub probe_ns: Option<u64>,
    pub next_tx_ns: u64,
}

impl Congestion {
    pub fn new() -> Self {
        Self {
            cwnd: 10 * MSS, ssthresh: TX_CAP, in_flight: 0,
            srtt_us: 0, rttvar_us: 0, min_rtt_us: u64::MAX,
            mss: MSS, sack: false, credit: 0, recovery: None, sent: VecDeque::new(), sacked: (0, 0),
            delivered: None, rto_ns: 0, rack_ns: None, probe_ns: None, next_tx_ns: 0,
        }
    }

    pub fn established(&mut self, mss: usize, sack: bool, sample_ns: Option<u64>) {
        self.mss = mss;
        self.sack = sack;
        self.cwnd = 10 * mss;
        if let Some(ns) = sample_ns {
            self.sample(ns);
        }
    }

    fn sample(&mut self, elapsed_ns: u64) {
        let r = elapsed_ns.div_ceil(1000).max(1);
        self.min_rtt_us = self.min_rtt_us.min(r);
        if self.srtt_us == 0 {
            self.srtt_us = r;
            self.rttvar_us = r / 2;
        } else {
            self.rttvar_us = (3 * self.rttvar_us + self.srtt_us.abs_diff(r)) / 4;
            self.srtt_us = (7 * self.srtt_us + r) / 8;
        }
    }

    pub fn in_recovery(&self) -> bool {
        self.recovery.is_some()
    }

    pub fn rto_ns(&self) -> u64 {
        if self.srtt_us == 0 { return RTO_INITIAL_NS; }
        ((self.srtt_us + (4 * self.rttvar_us).max(1)) * 1000)
            .clamp(RTO_MIN_MS * 1_000_000, RTO_MAX_NS)
    }

    fn arm_probe(&mut self, now: u64) {
        self.probe_ns = (self.in_flight != 0 && self.recovery.is_none() && self.srtt_us != 0)
            .then(|| now + (2_000 * self.srtt_us).max(10_000_000));
    }

    /// `link_mbps`: the speed of the link the segment leaves on (0: unknown).
    pub fn sent(&mut self, seq: u32, n: usize, now: u64, scheduled: Option<u64>, link_mbps: u32) {
        let bytes = Block { start: seq, end: seq.wrapping_add(n as u32) };
        self.sent.push_back(Sent { bytes, at: now, retransmitted: false, sacked: false });
        self.in_flight += n;
        self.arm_probe(now);
        // 1.25 cwnd per RTT, bounded by the segment's frame time on the link:
        // a faster clock fills the device queue, which drops what it cannot take.
        // A flight under way carries what its wake was late; an idle gap carries nothing.
        let us = if self.srtt_us == 0 { 1000 } else { self.srtt_us };
        let interval = (800 * us * n as u64).div_ceil(self.cwnd as u64);
        let start = scheduled.unwrap_or(now).max(now.saturating_sub(LATE_NS));
        self.next_tx_ns = start + interval.max(frame_ns(n, link_mbps));
    }

    fn deliver(&mut self, packet: Sent, now: u64) {
        let elapsed = now.saturating_sub(packet.at);
        if packet.retransmitted && elapsed / 1000 < self.min_rtt_us {
            return;
        }
        if self.delivered.is_none_or(|(time, end, _)| {
            time < packet.at || (time == packet.at && seq_lt(end, packet.bytes.end))
        }) {
            self.delivered = Some((packet.at, packet.bytes.end, elapsed));
        }
    }

    /// Retire the cumulative prefix, then record newly SACKed ranges. Split
    /// at block edges so partial ACKs never cause a retransmit of known data.
    pub fn ack(&mut self, una: u32, ack: u32, nxt: u32, sacks: &[Block], now: u64) -> Acked {
        let mut sample = None;
        let mut ambiguous = false;
        // RFC 2883: a first block below the cumulative ACK, or inside the second, reports a
        // segment that arrived twice.
        let dsack = sacks.first().is_some_and(|first| seq_le(first.end, ack)
            || sacks.get(1).is_some_and(|second| seq_le(second.start, first.start) && seq_le(first.end, second.end)));
        let mut newly_sacked = false;
        while let Some(mut head) = self.sent.front().copied() {
            if !seq_lt(head.bytes.start, ack) {
                break;
            }
            if seq_lt(ack, head.bytes.end) {
                self.sent.front_mut().unwrap().bytes.start = ack;
                head.bytes.end = ack;
            } else {
                self.sent.pop_front();
                self.sacked.0 -= usize::from(head.sacked);
            }
            if head.sacked {
                self.sacked.1 -= head.bytes.len();
            } else {
                self.in_flight -= head.bytes.len();
                ambiguous |= head.retransmitted;
                sample = Some(now.saturating_sub(head.at));
                self.deliver(head, now);
            }
        }
        for &block in sacks {
            if !seq_lt(ack, block.start) || !seq_lt(block.start, block.end)
                || !seq_le(block.end, nxt) || block.end.wrapping_sub(ack) > nxt.wrapping_sub(ack) {
                continue;
            }
            let mut i = 0;
            while i < self.sent.len() {
                let mut packet = self.sent[i];
                if !seq_lt(packet.bytes.start, block.end) {
                    break;
                }
                if !packet.sacked && seq_lt(block.start, packet.bytes.end) {
                    if seq_lt(packet.bytes.start, block.start) {
                        self.sent[i].bytes.end = block.start;
                        packet.bytes.start = block.start;
                        i += 1;
                        self.sent.insert(i, packet);
                    }
                    if seq_lt(block.end, packet.bytes.end) {
                        let mut tail = packet;
                        tail.bytes.start = block.end;
                        self.sent.insert(i + 1, tail);
                        packet.bytes.end = block.end;
                    }
                    packet.sacked = true;
                    self.sent[i] = packet;
                    self.in_flight -= packet.bytes.len();
                    self.sacked.0 += 1;
                    self.sacked.1 += packet.bytes.len();
                    newly_sacked = true;
                    self.deliver(packet, now);
                    if !packet.retransmitted {
                        sample = Some(now.saturating_sub(packet.at));
                    }
                }
                i += 1;
            }
        }
        if let Some(ns) = sample.filter(|_| !ambiguous) {
            self.sample(ns);
        }
        self.update_rack();
        let mut partial = false;
        if ack != una {
            let bytes = ack.wrapping_sub(una) as usize;
            match self.recovery {
                Some(end) if seq_lt(ack, end) => {
                    self.cwnd = self.cwnd.saturating_sub(bytes).max(self.ssthresh) + self.mss;
                    partial = true;
                }
                Some(_) => {
                    self.recovery = None;
                    self.cwnd = self.ssthresh;
                }
                // Every byte counts: a receiver that acknowledges many segments at once must not
                // hold the window down. The send clock spreads what the ACK lets go.
                None if self.cwnd < self.ssthresh => self.cwnd = (self.cwnd + bytes).min(self.ssthresh),
                None => {
                    self.credit += bytes;
                    if self.credit >= self.cwnd {
                        self.credit -= self.cwnd;
                        self.cwnd = (self.cwnd + self.mss).min(TX_CAP);
                    }
                }
            }
            if !partial {
                self.arm_probe(now);
            }
        }
        // With SACK a partial ACK says nothing about the next segment: it may still be on
        // its way. Only the scoreboard (or RACK's clock) finds a segment lost.
        let repair = if self.sack { self.lost(now).is_some() } else { partial };
        Acked { sacked: newly_sacked, dsack, repair }
    }

    /// The first segment presumed lost. With SACK (RFC 6675 `IsLost`): an unSACKed original with
    /// `DUP_THRESH` segments or more than `DUP_THRESH - 1` full segments SACKed above it (a
    /// retransmission's loss is RACK's to judge). Without SACK (NewReno): the first
    /// unacknowledged segment, unless it went again less than the minimum RTT ago.
    fn lost(&self, now: u64) -> Option<usize> {
        if !self.sack {
            let first = self.sent.front()?;
            let fresh = first.retransmitted && now.saturating_sub(first.at) / 1000 < self.min_rtt_us;
            return (!first.sacked && !fresh).then_some(0);
        }
        let (mut count, mut bytes) = self.sacked;
        if count < DUP_THRESH && bytes <= (DUP_THRESH - 1) * self.mss {
            return None;
        }
        for (i, p) in self.sent.iter().enumerate() {
            if p.sacked {
                count -= 1;
                bytes -= p.bytes.len();
            } else if !p.retransmitted {
                return (count >= DUP_THRESH || bytes > (DUP_THRESH - 1) * self.mss).then_some(i);
            }
        }
        None
    }

    fn reorder_ns(&self) -> u64 {
        (self.min_rtt_us.min(self.srtt_us) * 1000 / 4).max(1000)
    }

    fn update_rack(&mut self) {
        self.rack_ns = None;
        let Some(latest) = self.delivered else { return };
        let reorder = self.reorder_ns();
        for p in &self.sent {
            // Original sends go out in sequence order. Past the delivered data,
            // the first one newer than the ACK (or the timeout) ends the search.
            if !p.retransmitted && !seq_lt(p.bytes.end, latest.1) && (p.at > latest.0 || p.at >= self.rto_ns) {
                break;
            }
            if let Some(due) = p.rack_deadline(latest, reorder, self.rto_ns) {
                self.rack_ns = Some(self.rack_ns.map_or(due, |old| old.min(due)));
            }
        }
    }

    pub fn timeout(&mut self, now: u64) {
        self.rto_ns = now;
        self.ssthresh = (self.in_flight / 2).max(2 * self.mss);
        self.cwnd = self.mss;
        self.credit = 0;
        self.recovery = None;
        self.delivered = None;
        self.rack_ns = None;
        self.probe_ns = None;
        // A receiver may have reneged on its selective acknowledgements.
        self.in_flight = 0;
        self.sacked = (0, 0);
        for packet in &mut self.sent {
            packet.sacked = false;
            self.in_flight += packet.bytes.len();
        }
    }

    pub fn retransmit(&mut self, now: u64, nxt: u32, reason: Loss) -> Option<Block> {
        let index = match reason {
            Loss::Tail => self.sent.iter().rposition(|p| !p.sacked),
            Loss::Rack => {
                let latest = self.delivered?;
                let reorder = self.reorder_ns();
                self.sent.iter().position(|p| p.rack_deadline(latest, reorder, self.rto_ns).is_some_and(|at| at <= now))
            }
            Loss::Fast => self.lost(now),
            Loss::Timeout => self.sent.iter().position(|p| !p.sacked),
        }?;
        self.probe_ns = None;
        if matches!(reason, Loss::Fast | Loss::Rack) && self.recovery.is_none() {
            self.ssthresh = (self.in_flight / 2).max(2 * self.mss);
            self.cwnd = self.ssthresh + 3 * self.mss;
            self.credit = 0;
            self.recovery = Some(nxt);
        }
        let packet = &mut self.sent[index];
        packet.at = now;
        packet.retransmitted = true;
        let block = packet.bytes;
        self.update_rack();
        Some(block)
    }
}

/// What an ACK told the scoreboard.
pub(super) struct Acked {
    /// It SACKed data not SACKed before.
    pub sacked: bool,
    /// It reports a segment that arrived twice (RFC 2883 DSACK).
    pub dsack: bool,
    /// A segment presumed lost waits to go again (`Loss::Fast`).
    pub repair: bool,
}

#[derive(Clone, Copy)]
pub(super) enum Loss {
    Tail,
    Rack,
    Fast,
    Timeout,
}
