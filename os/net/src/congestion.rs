//! Byte-counted NewReno, the delivery scoreboard and the send clock.
//! Transmission times are monotonic nanoseconds. RTT estimates use microseconds.
use super::{seq_le, seq_lt, MSS, TX_CAP};
use std::collections::VecDeque;

pub(super) const RTO_MIN_MS: u64 = 20;
pub(super) const RTO_MAX_NS: u64 = 4_000_000_000;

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
    fn rack_deadline(&self, latest: (u64, u32, u64), reorder: u64) -> Option<u64> {
        let (at, end, rtt) = latest;
        // A retransmit at the instant we learn of a delivery is newer,
        // even if its sequence number precedes that of the delivered data.
        let older = self.at < at || (self.at == at && !self.retransmitted && seq_lt(self.bytes.end, end));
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
    credit: usize,
    recovery: Option<u32>,
    sent: VecDeque<Sent>,
    // RACK orders equal timestamps by the right edge of the segment.
    delivered: Option<(u64, u32, u64)>,
    pub rack_ns: Option<u64>,
    pub probe_ns: Option<u64>,
    pub next_tx_ns: u64,
}

impl Congestion {
    pub fn new() -> Self {
        Self {
            cwnd: 10 * MSS, ssthresh: TX_CAP, in_flight: 0,
            srtt_us: 0, rttvar_us: 0, min_rtt_us: u64::MAX,
            mss: MSS, credit: 0, recovery: None, sent: VecDeque::new(),
            delivered: None, rack_ns: None, probe_ns: None, next_tx_ns: 0,
        }
    }

    pub fn established(&mut self, mss: usize, sample_ns: Option<u64>) {
        self.mss = mss;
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

    pub fn rto_ns(&self) -> u64 {
        ((self.srtt_us + (4 * self.rttvar_us).max(1)) * 1000)
            .clamp(RTO_MIN_MS * 1_000_000, RTO_MAX_NS)
    }

    fn arm_probe(&mut self, now: u64) {
        self.probe_ns = (self.in_flight != 0 && self.recovery.is_none() && self.srtt_us != 0)
            .then(|| now + (2_000 * self.srtt_us).max(10_000_000));
    }

    pub fn sent(&mut self, seq: u32, n: usize, now: u64, scheduled: Option<u64>) {
        let bytes = Block { start: seq, end: seq.wrapping_add(n as u32) };
        self.sent.push_back(Sent { bytes, at: now, retransmitted: false, sacked: false });
        self.in_flight += n;
        self.arm_probe(now);
        // 1.25 cwnd per RTT, bounded by the line rate of the 2.5 GbE link.
        // The kernel's one-shot clock has a 50 us floor. Carry at most one
        // tick of pacing credit while backlogged, none across an idle gap.
        let us = if self.srtt_us == 0 { 1000 } else { self.srtt_us };
        let interval = (800 * us * n as u64).div_ceil(self.cwnd as u64);
        let start = scheduled.unwrap_or(now).max(now.saturating_sub(50_000));
        self.next_tx_ns = start + interval.max((n as u64 * 32).div_ceil(10));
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
    pub fn ack(&mut self, una: u32, ack: u32, nxt: u32, sacks: &[Block], now: u64) -> bool {
        let mut sample = None;
        let mut ambiguous = false;
        while let Some(mut head) = self.sent.front().copied() {
            if !seq_lt(head.bytes.start, ack) {
                break;
            }
            if seq_lt(ack, head.bytes.end) {
                self.sent.front_mut().unwrap().bytes.start = ack;
                head.bytes.end = ack;
            } else {
                self.sent.pop_front();
            }
            if !head.sacked {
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
        if ack == una {
            return false;
        }
        let bytes = ack.wrapping_sub(una) as usize;
        if let Some(end) = self.recovery {
            if seq_lt(ack, end) {
                self.cwnd = self.cwnd.saturating_sub(bytes).max(self.ssthresh) + self.mss;
                return true; // NewReno partial ACK
            }
            self.recovery = None;
            self.cwnd = self.ssthresh;
        } else if self.cwnd < self.ssthresh {
            self.cwnd = (self.cwnd + bytes.min(self.mss)).min(TX_CAP);
        } else {
            self.credit += bytes;
            if self.credit >= self.cwnd {
                self.credit -= self.cwnd;
                self.cwnd = (self.cwnd + self.mss).min(TX_CAP);
            }
        }
        self.arm_probe(now);
        false
    }

    fn reorder_ns(&self) -> u64 {
        (self.min_rtt_us.min(self.srtt_us) * 1000 / 4).max(1000)
    }

    fn update_rack(&mut self) {
        self.rack_ns = None;
        let Some(latest) = self.delivered else { return };
        let reorder = self.reorder_ns();
        for p in &self.sent {
            // In-order delivery leaves the first outstanding original send
            // newer than the ACK. Subsequent original sends are newer too.
            if !p.retransmitted && p.at >= latest.0 && !seq_lt(p.bytes.end, latest.1) {
                break;
            }
            if let Some(due) = p.rack_deadline(latest, reorder) {
                self.rack_ns = Some(self.rack_ns.map_or(due, |old| old.min(due)));
            }
        }
    }

    pub fn timeout(&mut self) {
        self.ssthresh = (self.in_flight / 2).max(2 * self.mss);
        self.cwnd = self.mss;
        self.credit = 0;
        self.recovery = None;
        self.delivered = None;
        self.rack_ns = None;
        self.probe_ns = None;
        // A receiver may have reneged on its selective acknowledgements.
        self.in_flight = 0;
        for packet in &mut self.sent {
            packet.sacked = false;
            self.in_flight += packet.bytes.len();
        }
    }

    pub fn retransmit(&mut self, now: u64, nxt: u32, reason: Loss) -> Option<Block> {
        self.probe_ns = None;
        let index = match reason {
            Loss::Tail => self.sent.iter().rposition(|p| !p.sacked),
            Loss::Rack => {
                let latest = self.delivered?;
                let reorder = self.reorder_ns();
                self.sent.iter().position(|p| p.rack_deadline(latest, reorder).is_some_and(|at| at <= now))
            }
            _ => self.sent.iter().position(|p| !p.sacked),
        }?;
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

#[derive(Clone, Copy)]
pub(super) enum Loss {
    Tail,
    Rack,
    Fast,
    Timeout,
}
