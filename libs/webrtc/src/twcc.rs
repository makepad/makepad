//! Transport-wide sequence numbers and RTPFB format 15. Both clocks are in
//! quarter milliseconds. Only their differences enter the delay estimator.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};

#[derive(Default)]
pub(crate) struct Twcc {
    sequence: u16,
    sent: HashMap<u16, i64>,
    arrivals: BTreeMap<i64, i64>,
    next: Option<i64>,
    feedback: u8,
    rate: Option<u64>,
    delay_ms: f64,
    previous: Option<(i64, i64)>,
}

fn ticks(now: f64) -> i64 { (now * 4000.).round() as i64 }

impl Twcc {
    pub fn stamp(&mut self, now: f64) -> [u8; 2] {
        let n = self.sequence;
        self.sequence = n.wrapping_add(1);
        // Beyond half the sequence space, a report is ambiguous.
        self.sent.remove(&n.wrapping_add(0x8000));
        self.sent.insert(n, ticks(now));
        n.to_be_bytes()
    }

    pub fn record(&mut self, seq: u16, now: f64) {
        let base = self.next.get_or_insert(i64::from(seq));
        let n = *base + i64::from(seq.wrapping_sub(*base as u16) as i16);
        if n >= *base { self.arrivals.entry(n).or_insert_with(|| ticks(now)); }
    }

    /// Drain a feedback datagram. Even all large deltas and two-bit status
    /// chunks have to fit a 1200-byte path including the SRTCP trailer.
    pub fn feedback(&mut self, ssrc: u32) -> Option<Vec<u8>> {
        let (&first, &at) = self.arrivals.first_key_value()?;
        let limit = (1200 - 20 - 14) / 16 * 7;
        let mut start = self.next?;
        if first - start >= limit {
            eprintln!("RTC transport sequence discontinuity: {} missing", first - start);
            start = first;
        }
        let end = (self.arrivals.last_key_value()?.0 + 1).min(start + limit);
        let reference = at / 256;
        let mut previous = reference * 256;
        let mut chunks = vec![];
        let mut deltas = vec![];
        let mut count = 0u16;
        for seq in start..end {
            let code = if let Some(&time) = self.arrivals.get(&seq) {
                let Ok(d) = i16::try_from(time - previous) else { break };
                self.arrivals.remove(&seq);
                previous = time;
                if let Ok(small) = u8::try_from(d) { deltas.push(small); 1 }
                else { deltas.extend(d.to_be_bytes()); 2 }
            } else { 0 };
            if count % 7 == 0 { chunks.push(0xc000u16); }
            *chunks.last_mut()? |= code << (12 - (count % 7) * 2);
            count += 1;
        }
        self.next = Some(start + i64::from(count));
        let mut out = vec![0x8f, 205, 0, 0];
        out.extend(ssrc.to_be_bytes());
        out.extend(0u32.to_be_bytes());
        out.extend((start as u16).to_be_bytes());
        out.extend(count.to_be_bytes());
        out.extend_from_slice(&reference.to_be_bytes()[5..]);
        out.push(self.feedback);
        self.feedback = self.feedback.wrapping_add(1);
        for chunk in chunks { out.extend(chunk.to_be_bytes()); }
        out.extend(deltas);
        while out.len() % 4 != 0 { out.push(0); }
        let words = (out.len() / 4 - 1) as u16;
        out[2..4].copy_from_slice(&words.to_be_bytes());
        Some(out)
    }

    /// Read reduced-size or compound SRTCP after authentication.
    pub fn report(&mut self, mut data: &[u8]) -> Option<u64> {
        let mut rate = None;
        while data.len() >= 4 {
            let bytes = 4 * (usize::from(u16::from_be_bytes([data[2], data[3]])) + 1);
            let Some(packet) = data.get(..bytes) else { break };
            if packet[0] & 0xdf == 0x8f && packet[1] == 205 {
                if let Some(r) = self.consume(packet) { rate = Some(r); }
            }
            data = &data[bytes..];
        }
        rate
    }

    fn consume(&mut self, packet: &[u8]) -> Option<u64> {
        let h = packet.get(..20)?;
        let base = u16::from_be_bytes([h[12], h[13]]);
        let count = usize::from(u16::from_be_bytes([h[14], h[15]]));
        let mut time = i64::from(u32::from_be_bytes([h[16], h[17], h[18], 0]));
        let mut tail = &packet[20..];
        let mut statuses = Vec::new();
        // Validate every chunk and delta before changing the estimator.
        while statuses.len() < count {
            let (bytes, rest) = tail.split_first_chunk::<2>()?;
            let chunk = u16::from_be_bytes(*bytes);
            tail = rest;
            if chunk & 0x8000 == 0 {
                let run = usize::from(chunk & 0x1fff);
                if run == 0 || run > count - statuses.len() { return None; }
                statuses.resize(statuses.len() + run, (chunk >> 13) & 3);
            } else {
                let bits = if chunk & 0x4000 == 0 { 1 } else { 2 };
                for i in 0..14 / bits {
                    if statuses.len() == count { break; }
                    statuses.push((chunk >> (14 - (i + 1) * bits)) & ((1 << bits) - 1));
                }
            }
        }
        let mut samples = Vec::new();
        for (i, code) in statuses.into_iter().enumerate() {
            let delta = match code {
                0 => None,
                1 => { let (d, rest) = tail.split_first()?; tail = rest; Some(i64::from(*d)) }
                2 => { let (d, rest) = tail.split_first_chunk()?; tail = rest; Some(i64::from(i16::from_be_bytes(*d))) }
                _ => return None,
            };
            let seq = base.wrapping_add(i as u16);
            time += delta.unwrap_or_default();
            if let Some(&sent) = self.sent.get(&seq) { samples.push((seq, sent, delta.map(|_| time))); }
        }
        if samples.is_empty() { return None; }
        let total = samples.len();
        let mut lost = 0;
        for (seq, sent, arrival) in samples {
            self.sent.remove(&seq);
            let Some(arrival) = arrival else { lost += 1; continue };
            if let Some((tx, rx)) = self.previous.replace((sent, arrival)) {
                let travel = i64::from(arrival.wrapping_sub(rx) as i32);
                if sent > tx && travel >= 0 {
                    self.delay_ms = 0.9 * self.delay_ms + 0.1 * (travel - (sent - tx)) as f64 / 4.;
                }
            }
        }
        // GCC-style delay/loss control. Avoid increasing the rate while
        // queueing or moderate loss persists, and back off on overuse.
        let rate = self.rate.get_or_insert(800_000);
        if lost * 10 > total || self.delay_ms > 12.5 {
            *rate = (*rate * 85 / 100).max(30_000);
            self.delay_ms = 0.;
        } else if lost * 50 < total && self.delay_ms <= 2. {
            *rate = (*rate + (*rate / 200).max(1000)).min(u64::from(u32::MAX));
        }
        Some(*rate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_reordering_delay_and_loss() {
        let mut tx = Twcc { sequence: 65534, ..Default::default() };
        let mut rx = Twcc::default();
        for i in 0..4 { tx.stamp(i as f64 / 100.); }
        for (n, at) in [(65534, 0.01), (0, 0.15), (65535, 0.16), (1, 0.17)] { rx.record(n, at); }
        let report = rx.feedback(7).unwrap();
        assert_eq!(tx.report(&report[..report.len() - 1]), None);
        let reduced = tx.report(&report).unwrap();
        assert!(reduced < 800_000);
        assert!(tx.report(&report).is_none());
        for i in 2..6 { tx.stamp(i as f64 / 100.); }
        rx.record(3, 0.2);
        rx.record(5, 0.21);
        assert!(tx.report(&rx.feedback(7).unwrap()).unwrap() < reduced);
    }
}
