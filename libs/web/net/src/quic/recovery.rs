//! RFC 9002 timers and NewReno. One path controller, three sent-packet maps.
use super::{invalid, wire::Frame, Result};
use std::collections::BTreeMap;
pub(super) const MTU: usize = 1200;
#[derive(Clone)]
struct Sent {
    at: u64,
    bytes: usize,
    frames: Vec<Frame>,
}
#[derive(Default)]
struct Space {
    sent: BTreeMap<u64, Sent>,
    largest_acked: Option<u64>,
    next: u64,
    loss_run: Option<(u64, u64)>,
}
pub struct Recovery {
    spaces: [Space; 3],
    pub smoothed_rtt: u64,
    pub rttvar: u64,
    pub min_rtt: Option<u64>,
    latest: u64,
    first_rtt: Option<u64>,
    avoidance_credit: usize,
    pub cwnd: usize,
    pub ssthresh: usize,
    pub bytes_in_flight: usize,
    recovery_start: Option<u64>,
    pto_count: u32,
    /// Carry fractional packet spacing across the millisecond clock ticks.
    next_send_ns: u64,
    pub lost: u64,
    pub(super) max_ack_delay: u64,
    /// The largest datagram to send.
    pub(super) datagram: usize,
}
impl Recovery {
    /// `first` is the number of the first packet in each space.
    pub(super) fn new(datagram: usize, first: u64) -> Self {
        let mut recovery = Self { datagram, cwnd: 10 * datagram, ..Self::default() };
        recovery.spaces.iter_mut().for_each(|s| s.next = first);
        recovery
    }
}
impl Default for Recovery {
    fn default() -> Self {
        Self {
            spaces: Default::default(),
            smoothed_rtt: 333,
            rttvar: 166,
            min_rtt: None,
            latest: 333,
            first_rtt: None,
            avoidance_credit: 0,
            cwnd: 10 * MTU,
            ssthresh: usize::MAX,
            bytes_in_flight: 0,
            recovery_start: None,
            pto_count: 0,
            next_send_ns: 0,
            lost: 0,
            max_ack_delay: 25,
            datagram: MTU,
        }
    }
}
impl Recovery {
    pub(super) fn available(&self, now: u64) -> bool {
        self.bytes_in_flight + self.datagram <= self.cwnd && now >= self.next_send_ns / 1_000_000
    }
    pub(super) fn number(&self, space: usize) -> u64 {
        self.spaces[space].next
    }
    pub(super) fn sent(&mut self, space: usize, now: u64, bytes: usize, frames: Vec<Frame>, in_flight: bool) {
        let s = &mut self.spaces[space];
        let pn = s.next;
        s.next += 1;
        if in_flight {
            self.bytes_in_flight += bytes;
            s.sent.insert(pn, Sent { at: now, bytes, frames });
            // The initial window may go out as one burst (RFC 9002 §7.7); no round trip paces it yet.
            if self.min_rtt.is_some() {
                // RFC 9002 §7.7, 1.25 windows per RTT. Rounding each packet
                // separately would disable pacing as soon as the interval
                // fell below one tick. Idle time must not build burst credit.
                let interval = (bytes as u64).saturating_mul(self.smoothed_rtt.max(1))
                    .saturating_mul(800_000) / self.cwnd as u64;
                self.next_send_ns = self.next_send_ns.max(now.saturating_mul(1_000_000)).saturating_add(interval);
            }
        }
    }
    fn rtt(&mut self, raw: u64, delay: u64) {
        self.latest = raw;
        let Some(old) = self.min_rtt else {
            self.min_rtt = Some(raw);
            self.smoothed_rtt = raw;
            self.rttvar = raw / 2;
            return;
        };
        let min = raw.min(old);
        self.min_rtt = Some(min);
        let sample = if raw - min >= delay { raw - delay } else { raw };
        self.smoothed_rtt = ((7 * u128::from(self.smoothed_rtt) + u128::from(sample)) / 8) as u64;
        self.rttvar = ((3 * u128::from(self.rttvar) + u128::from(self.smoothed_rtt.abs_diff(sample))) / 4) as u64;
    }
    pub(super) fn ack(&mut self, space: usize, now: u64, ranges: &[(u64, u64)], delay: u64) -> Result<Vec<Frame>> {
        let largest = ranges[0].1;
        if largest >= self.spaces[space].next {
            return Err(invalid("ACK of unsent packet"));
        }
        let s = &mut self.spaces[space];
        s.largest_acked = Some(s.largest_acked.unwrap_or(0).max(largest));
        let sample = s.sent.get(&largest).map(|p| now.saturating_sub(p.at));
        let mut bytes = 0;
        let mut acked = false;
        for &(lo, hi) in ranges {
            let ids: Vec<_> = s.sent.range(lo..=hi).map(|(pn, _)| *pn).collect();
            for id in ids {
                let p = s.sent.remove(&id).unwrap();
                self.bytes_in_flight -= p.bytes;
                acked |= !p.frames.is_empty();
                if self.recovery_start.is_none_or(|t| p.at > t) {
                    bytes += p.bytes;
                }
            }
        }
        if acked {
            self.pto_count = 0;
        }
        if let Some(raw) = sample.filter(|_| acked) {
            self.first_rtt.get_or_insert(now);
            self.rtt(raw, if space == 2 { delay.min(self.max_ack_delay) } else { 0 });
        }
        if bytes != 0 {
            self.cwnd = self.cwnd.saturating_add(if self.cwnd < self.ssthresh {
                bytes
            } else {
                self.avoidance_credit = self.avoidance_credit.saturating_add(bytes);
                let increase = self.datagram * (self.avoidance_credit / self.cwnd);
                self.avoidance_credit %= self.cwnd;
                increase
            });
        }
        Ok(self.detect(space, now))
    }
    fn loss_delay(&self) -> u64 {
        (self.latest.max(self.smoothed_rtt).saturating_mul(9)).div_ceil(8).max(1)
    }
    fn detect(&mut self, space: usize, now: u64) -> Vec<Frame> {
        let lag = self.loss_delay();
        let s = &mut self.spaces[space];
        let mut retry = Vec::new();
        let Some(largest) = s.largest_acked else { return retry };
        let ids: Vec<_> = s
            .sent
            .range(..=largest)
            .filter(|(pn, p)| largest - **pn >= 3 || now.saturating_sub(p.at) >= lag)
            .map(|(pn, _)| *pn)
            .collect();
        let duration = self
            .smoothed_rtt
            .saturating_add(self.rttvar.saturating_mul(4).max(1))
            .saturating_add(self.max_ack_delay)
            .saturating_mul(3);
        let mut persistent = false;
        let mut cut = false;
        for id in ids {
            let p = s.sent.remove(&id).unwrap();
            self.bytes_in_flight -= p.bytes;
            self.lost += 1;
            cut |= self.recovery_start.is_none_or(|t| p.at > t);
            if !p.frames.is_empty() && self.first_rtt.is_some_and(|t| p.at >= t) {
                let first = s.loss_run.filter(|(last, _)| last + 1 == id).map_or(p.at, |(_, start)| start);
                persistent |= p.at.saturating_sub(first) > duration;
                s.loss_run = Some((id, first));
            }
            retry.extend(p.frames.into_iter().filter(Frame::retransmit));
        }
        if cut {
            self.cwnd = (self.cwnd / 2).max(2 * self.datagram);
            self.ssthresh = self.cwnd;
            self.avoidance_credit = 0;
            self.recovery_start = Some(now);
        }
        if persistent {
            self.cwnd = 2 * self.datagram;
            self.min_rtt = None;
            self.first_rtt = None;
        }
        retry
    }
    pub(super) fn pto(&self, space: usize) -> u64 {
        let base = self
            .smoothed_rtt
            .saturating_add(self.rttvar.saturating_mul(4).max(1))
            .saturating_add(if space == 2 { self.max_ack_delay } else { 0 });
        base.saturating_mul(1u64.checked_shl(self.pto_count).unwrap_or(u64::MAX))
    }
    fn next_probe(&self) -> Option<(u64, usize)> {
        self.spaces.iter().enumerate().filter_map(|(i, s)| {
            let last = s.sent.values().rev().find(|p| !p.frames.is_empty())?;
            Some((last.at.saturating_add(self.pto(i)), i))
        }).min()
    }

    /// The next instant that can change transmit's answer in the absence
    /// of input. Packet numbers and send times increase together in a space.
    pub(super) fn next_deadline(&self, now: u64, pending: bool) -> Option<u64> {
        let paced = self.next_send_ns / 1_000_000;
        let send = (pending && self.bytes_in_flight + self.datagram <= self.cwnd && paced > now).then_some(paced);
        let loss = self.spaces.iter().filter_map(|space| {
            let largest = space.largest_acked?;
            let (&pn, packet) = space.sent.first_key_value()?;
            if pn > largest { return None; }
            Some(if largest - pn >= 3 { now } else { packet.at.saturating_add(self.loss_delay()) })
        });
        loss.chain(send).chain(self.next_probe().map(|(at, _)| at)).min()
    }

    pub(super) fn timeout(&mut self, now: u64) -> Option<(usize, Vec<Frame>, bool)> {
        for i in 0..3 {
            let frames = self.detect(i, now);
            if !frames.is_empty() {
                return Some((i, frames, false));
            }
        }
        let (deadline, i) = self.next_probe()?;
        if deadline > now {
            return None;
        }
        self.pto_count = self.pto_count.saturating_add(1);
        let p = self.spaces[i].sent.values().find(|p| !p.frames.is_empty())?;
        // The probe carries all that the packet did: a ClientHello can be in many pieces.
        let mut frames: Vec<_> = p.frames.iter().filter(|f| f.retransmit()).cloned().collect();
        if frames.is_empty() { frames.push(Frame::Ping); }
        Some((i, frames, true))
    }
    pub(super) fn discard(&mut self, i: usize) {
        for (_, p) in std::mem::take(&mut self.spaces[i].sent) {
            self.bytes_in_flight -= p.bytes;
        }
        self.pto_count = 0;
    }
}
