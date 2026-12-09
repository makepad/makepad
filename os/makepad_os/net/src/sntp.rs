//! SNTPv4 packet and poll state. The caller supplies UDP transport, clocks, and fresh random cookies.
#![forbid(unsafe_code)]

pub const SNTP_PORT: u16 = 123;
pub const SNTP_PACKET_LEN: usize = 48;
const NS: u64 = 1_000_000_000;
const NTP_UNIX_DELTA_SECS: u64 = 2_208_988_800;
const MIN_UTC: u64 = 1_704_067_200 * NS;
const MAX_UTC: u64 = 4_102_444_800 * NS;
const STEP_NS: u64 = 128_000_000;
const AGREEMENT_NS: i128 = 500_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SntpSample {
    pub server_ip: [u8; 4],
    pub stratum: u8,
    pub offset_ns: i64,
    pub delay_ns: u64,
    pub server_utc_ns: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SntpError {
    ShortPacket,
    InvalidModeOrVersion,
    Unsynchronized,
    KissOfDeath([u8; 4]),
    OriginateMismatch,
    ExcessiveDelay(u64),
    ImplausibleTime,
}

pub fn encode_request(nonce_tx_ts: [u8; 8]) -> [u8; SNTP_PACKET_LEN] {
    let mut packet = [0; SNTP_PACKET_LEN];
    packet[0] = 0x23;
    packet[40..48].copy_from_slice(&nonce_tx_ts);
    packet
}

fn utc_ns(stamp: &[u8]) -> Result<u64, SntpError> {
    let wire = u64::from_be_bytes(stamp.try_into().unwrap());
    if wire == 0 {
        return Err(SntpError::ImplausibleTime);
    }
    let mut sec = wire >> 32;
    if sec < 0x8000_0000 {
        sec += 1 << 32;
    }
    let utc = sec.checked_sub(NTP_UNIX_DELTA_SECS).ok_or(SntpError::ImplausibleTime)? * NS + (((wire & 0xffff_ffff) * NS) >> 32);
    (MIN_UTC..=MAX_UTC).contains(&utc).then_some(utc).ok_or(SntpError::ImplausibleTime)
}

pub fn decode_reply(
    pkt: &[u8],
    expected_nonce: [u8; 8],
    t1_utc_ns: u64,
    t4_utc_ns: u64,
    server_ip: [u8; 4],
) -> Result<SntpSample, SntpError> {
    if pkt.len() < SNTP_PACKET_LEN {
        return Err(SntpError::ShortPacket);
    }
    if !matches!((pkt[0] >> 3) & 7, 3 | 4) || pkt[0] & 7 != 4 {
        return Err(SntpError::InvalidModeOrVersion);
    }
    if pkt[24..32] != expected_nonce {
        return Err(SntpError::OriginateMismatch);
    }
    if pkt[1] == 0 {
        return Err(SntpError::KissOfDeath(pkt[12..16].try_into().unwrap()));
    }
    if pkt[0] >> 6 == 3 || pkt[1] > 15 {
        return Err(SntpError::Unsynchronized);
    }
    let t2 = utc_ns(&pkt[32..40])?;
    let t3 = utc_ns(&pkt[40..48])?;
    if t3 < t2 || t4_utc_ns < t1_utc_ns {
        return Err(SntpError::ImplausibleTime);
    }
    let delay = i128::from(t4_utc_ns - t1_utc_ns) - i128::from(t3 - t2);
    if !(0..=i128::from(NS)).contains(&delay) {
        return Err(SntpError::ExcessiveDelay(delay.unsigned_abs() as u64));
    }
    let theta = ((i128::from(t2) - i128::from(t1_utc_ns)) + (i128::from(t3) - i128::from(t4_utc_ns))) / 2;
    let corrected = i128::from(t4_utc_ns) + theta;
    if !(i128::from(MIN_UTC)..=i128::from(MAX_UTC)).contains(&corrected) {
        return Err(SntpError::ImplausibleTime);
    }
    Ok(SntpSample {
        server_ip,
        stratum: pkt[1],
        offset_ns: theta.try_into().map_err(|_| SntpError::ImplausibleTime)?,
        delay_ns: delay as u64,
        server_utc_ns: t3,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SntpDecision {
    Adjust { offset_ns: i64, step_threshold_ns: u64, sync_rtc: bool },
}

struct Server {
    ip: [u8; 4],
    pending: Option<([u8; 8], u64)>,
    sample: Option<SntpSample>,
    retry_at: u64,
    backoff_s: u64,
}

pub struct SntpClient {
    servers: Vec<Server>,
    deadline: Option<u64>,
    next_poll: u64,
    interval_s: u64,
}

impl SntpClient {
    pub fn new(servers: &[[u8; 4]]) -> Self {
        let mut unique = Vec::<Server>::new();
        for &ip in servers {
            if !unique.iter().any(|s| s.ip == ip) {
                unique.push(Server { ip, pending: None, sample: None, retry_at: 0, backoff_s: 64 });
            }
        }
        Self { servers: unique, deadline: None, next_poll: 0, interval_s: 64 }
    }

    /// Starts a due poll. Each call to `nonce` must draw a fresh 64-bit cookie from the OS CSPRNG.
    /// The caller sends each returned packet to port SNTP_PORT on its paired address.
    pub fn poll(&mut self, mono_ns: u64, utc_ns: u64, mut nonce: impl FnMut() -> [u8; 8]) -> Vec<([u8; 4], [u8; 48])> {
        let mut requests = Vec::new();
        if self.deadline.is_some() || mono_ns < self.next_poll {
            return requests;
        }
        for server in &mut self.servers {
            server.sample = None;
            if mono_ns < server.retry_at {
                continue;
            }
            let cookie = nonce();
            server.pending = Some((cookie, utc_ns));
            requests.push((server.ip, encode_request(cookie)));
        }
        self.deadline = Some(mono_ns.saturating_add(NS));
        requests
    }

    /// Only a response to this server's outstanding request can consume its cookie.
    pub fn receive(&mut self, ip: [u8; 4], port: u16, packet: &[u8], mono_ns: u64, utc_ns: u64) -> Result<(), SntpError> {
        if port != SNTP_PORT || self.deadline.is_none_or(|d| mono_ns > d) {
            return Err(SntpError::OriginateMismatch);
        }
        let server = self.servers.iter_mut().find(|s| s.ip == ip).ok_or(SntpError::OriginateMismatch)?;
        let (cookie, t1) = server.pending.ok_or(SntpError::OriginateMismatch)?;
        match decode_reply(packet, cookie, t1, utc_ns, ip) {
            Ok(sample) => {
                server.sample = Some(sample);
                server.backoff_s = 64;
                server.pending = None;
                Ok(())
            }
            Err(err @ SntpError::KissOfDeath(_)) => {
                server.pending = None;
                server.backoff_s = (server.backoff_s.max(self.interval_s) * 2).min(1024);
                server.retry_at = mono_ns.saturating_add(server.backoff_s * NS);
                Err(err)
            }
            Err(err) => Err(err),
        }
    }

    /// Finish after replies arrive or the poll expires. Pass the current kernel sync status
    /// so a failed adjustment or a client restart cannot accidentally enable a subsequent step.
    pub fn decision(&mut self, mono_ns: u64, already_synced: bool) -> Option<SntpDecision> {
        let deadline = self.deadline?;
        if mono_ns < deadline
            && (self.servers.iter().any(|s| s.pending.is_some()) || self.servers.iter().filter(|s| s.sample.is_some()).take(2).count() < 2)
        {
            return None;
        }
        let mut offsets: Vec<_> = self.servers.iter().filter_map(|s| s.sample.map(|v| v.offset_ns)).collect();
        self.deadline = None;
        for server in &mut self.servers {
            server.pending = None;
        }
        offsets.sort_unstable();
        let choice = consensus(&offsets);
        let adjustment = choice.and_then(|(offset, votes)| {
            let step = offset.unsigned_abs() > STEP_NS;
            if step && already_synced && votes < 2 {
                return None;
            }
            Some(SntpDecision::Adjust { offset_ns: offset, step_threshold_ns: STEP_NS, sync_rtc: step })
        });
        self.interval_s = if matches!(adjustment, Some(SntpDecision::Adjust { offset_ns, .. }) if offset_ns.unsigned_abs() < 10_000_000) {
            (2 * self.interval_s).min(1024)
        } else {
            64
        };
        self.next_poll = mono_ns.saturating_add(self.interval_s * NS);
        adjustment
    }
}

// Median of the largest mutually agreeing majority. Tied competing clusters are ambiguous.
fn consensus(offsets: &[i64]) -> Option<(i64, usize)> {
    let mut best = &offsets[..0];
    let mut start = 0;
    let mut tied = false;
    for end in 0..offsets.len() {
        while i128::from(offsets[end]) - i128::from(offsets[start]) > AGREEMENT_NS {
            start += 1;
        }
        let group = &offsets[start..=end];
        if group.len() > best.len() {
            best = group;
            tied = false;
        } else if group.len() == best.len() {
            tied = true;
        }
    }
    if best.len() <= offsets.len() / 2 || tied {
        return None;
    }
    let mid = best.len() / 2;
    Some((((i128::from(best[(best.len() - 1) / 2]) + i128::from(best[mid])) / 2) as i64, best.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn stamp(ns: u64) -> [u8; 8] {
        let sec = (ns / NS + NTP_UNIX_DELTA_SECS) as u32;
        let frac = ((ns % NS) << 32).div_ceil(NS);
        ((u64::from(sec) << 32) | frac).to_be_bytes()
    }
    fn reply(cookie: [u8; 8], t2: u64, t3: u64) -> [u8; 48] {
        let mut p = [0; 48];
        p[0] = 0x24;
        p[1] = 2;
        p[24..32].copy_from_slice(&cookie);
        p[32..40].copy_from_slice(&stamp(t2));
        p[40..].copy_from_slice(&stamp(t3));
        p
    }

    #[test]
    fn sntp_rfc4330_encode_decode_and_offset() {
        let cookie = *b"12345678";
        let ip = [192, 0, 2, 1];
        let req = encode_request(cookie);
        assert_eq!(req[0], 0x23);
        assert_eq!(&req[1..40], &[0; 39]);
        assert_eq!(&req[40..], &cookie);
        for t1 in [1_800_000_000 * NS, 2_120_000_000 * NS] {
            let t4 = t1 + 26_000_000;
            let mut p = reply(cookie, t1 + 49_500_000, t1 + 51_500_000);
            let parse = |p: &[u8]| decode_reply(p, cookie, t1, t4, ip);
            let sample = parse(&p).unwrap();
            assert_eq!((sample.offset_ns, sample.delay_ns), (37_500_000, 24_000_000));
            p[0] |= 0xc0;
            assert_eq!(parse(&p), Err(SntpError::Unsynchronized));
            p[1] = 0;
            p[12..16].copy_from_slice(b"RATE");
            assert_eq!(parse(&p), Err(SntpError::KissOfDeath(*b"RATE")));
            p[24] ^= 1;
            assert_eq!(parse(&p), Err(SntpError::OriginateMismatch));
        }
        let t1 = 1_800_000_000 * NS;
        let mut packet = reply(cookie, t1, t1);
        assert_eq!(decode_reply(&packet, cookie, t1, t1 + NS + 1, ip), Err(SntpError::ExcessiveDelay(NS + 1)));
        assert_eq!(decode_reply(&packet[..47], cookie, t1, t1, ip), Err(SntpError::ShortPacket));
        packet[0] = 0x23;
        assert_eq!(decode_reply(&packet, cookie, t1, t1, ip), Err(SntpError::InvalidModeOrVersion));
        packet[0] = 0x24;
        packet[32..40].fill(0);
        assert_eq!(decode_reply(&packet, cookie, t1, t1, ip), Err(SntpError::ImplausibleTime));

        let mut limited = SntpClient::new(&[ip]);
        limited.poll(0, t1, || cookie);
        packet[1] = 0;
        packet[12..16].copy_from_slice(b"RATE");
        assert_eq!(limited.receive(ip, SNTP_PORT, &packet, 0, t1), Err(SntpError::KissOfDeath(*b"RATE")));
        assert_eq!(limited.decision(NS, false), None);
        assert!(limited.poll(65 * NS, t1, || cookie).is_empty());
        limited.decision(66 * NS, false);
        assert_eq!(limited.poll(130 * NS, t1, || cookie).len(), 1);
        let ips = [ip, [192, 0, 2, 2], [192, 0, 2, 3], ip];
        let mut client = SntpClient::new(&ips);
        let base = 1_800_000_000 * NS;
        let mut n = 0u64;
        let mut random = || {
            n += 1;
            n.to_be_bytes()
        };
        let requests = client.poll(0, base, &mut random);
        assert_eq!(requests.len(), 3);
        for ((ip, req), offset) in requests.into_iter().zip([200_000_000, 202_000_000, 10 * NS]) {
            let packet = reply(req[40..].try_into().unwrap(), base + offset, base + offset);
            client.receive(ip, SNTP_PORT, &packet, 0, base).unwrap();
            assert_eq!(client.receive(ip, SNTP_PORT, &packet, 0, base), Err(SntpError::OriginateMismatch));
        }
        assert_eq!(
            client.decision(0, true),
            Some(SntpDecision::Adjust { offset_ns: 201_000_000, step_threshold_ns: STEP_NS, sync_rtc: true })
        );
        for (now, synced) in [(64 * NS, true), (129 * NS, false)] {
            let req = client.poll(now, base, &mut random)[0].1;
            let packet = reply(req[40..].try_into().unwrap(), base + NS, base + NS);
            client.receive(ip, SNTP_PORT, &packet, now, base).unwrap();
            assert_eq!(client.decision(now, synced), None);
            assert_eq!(client.decision(now + NS, synced).is_some(), !synced);
        }
    }
}
