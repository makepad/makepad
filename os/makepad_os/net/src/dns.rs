//! Pure-Rust RFC 1035 DNS stub resolver and RFC 6762 mDNS resolver/responder
//! (`#![forbid(unsafe_code)]`, zero external deps).

use crate::tcp::{NetStack, EAGAIN, EINPROGRESS, OPT_ADD_MEMBERSHIP, POLLIN, POLLOUT};
use std::net::Ipv4Addr;

pub const DNS_PORT: u16 = 53;
pub const MDNS_ADDR: [u8; 4] = [224, 0, 0, 251];
pub const MDNS_PORT: u16 = 5353;
pub const QTYPE_A: u16 = 1;
pub const QTYPE_CNAME: u16 = 5;
pub const QCLASS_IN: u16 = 1;

const MAX_COMPRESSION_JUMPS: usize = 16;
const MAX_NAME_LEN: usize = 253;
const MAX_CNAME_HOPS: usize = 8;
const CACHE_CAP: usize = 256;
const NEGATIVE_CACHE_CAP_SECS: u32 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsError {
    InvalidName,
    MalformedPacket,
    CompressionLoop,
    Truncated,
    NxDomain,
    ServerFailure,
    Timeout,
    NoServers,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DnsAnswer {
    pub ips: Vec<[u8; 4]>,
    pub ttl_secs: u32,
    pub cname: Option<String>,
}

/// Encodes a domain name into RFC 1035 wire labels ending in `0x00`.
fn encode_name(name: &str, out: &mut Vec<u8>) -> Result<(), DnsError> {
    let trimmed = name.strip_suffix('.').unwrap_or(name);
    if trimmed.is_empty() || trimmed.len() > MAX_NAME_LEN || !trimmed.is_ascii() {
        return Err(DnsError::InvalidName);
    }
    for label in trimmed.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(DnsError::InvalidName);
        }
        if !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err(DnsError::InvalidName);
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    Ok(())
}

/// Strict RFC 1035 domain-name decoder with compression loop detection (max 16 jumps, max 253 bytes).
/// Returns `(decoded_lowercase_name, next_offset_after_name_in_stream)`.
pub fn decode_name(pkt: &[u8], start: usize) -> Result<(String, usize), DnsError> {
    let mut name = String::new();
    let mut pos = start;
    let mut end_pos = None;
    let mut jumps = 0usize;
    let mut visited = [0usize; MAX_COMPRESSION_JUMPS];
    loop {
        let &len = pkt.get(pos).ok_or(DnsError::MalformedPacket)?;
        if len == 0 {
            if end_pos.is_none() {
                end_pos = Some(pos + 1);
            }
            return Ok((name, end_pos.unwrap()));
        }
        match len & 0xC0 {
            0xC0 => {
                let &lo = pkt.get(pos + 1).ok_or(DnsError::MalformedPacket)?;
                let target = (usize::from(len & 0x3F) << 8) | usize::from(lo);
                if target >= pkt.len() {
                    return Err(DnsError::MalformedPacket);
                }
                if target == pos || jumps >= MAX_COMPRESSION_JUMPS || visited[..jumps].contains(&target) {
                    return Err(DnsError::CompressionLoop);
                }
                visited[jumps] = pos;
                jumps += 1;
                if end_pos.is_none() {
                    end_pos = Some(pos + 2);
                }
                pos = target;
            }
            0x00 => {
                let n = usize::from(len);
                pos += 1;
                let label = pkt.get(pos..pos + n).ok_or(DnsError::MalformedPacket)?;
                let label_str = core::str::from_utf8(label).map_err(|_| DnsError::MalformedPacket)?;
                if !name.is_empty() {
                    name.push('.');
                }
                if name.len() + label_str.len() > MAX_NAME_LEN {
                    return Err(DnsError::MalformedPacket);
                }
                for b in label_str.bytes() {
                    name.push(b.to_ascii_lowercase() as char);
                }
                pos += n;
            }
            _ => return Err(DnsError::MalformedPacket),
        }
    }
}

/// Encodes a DNS or mDNS query packet.
pub fn encode_query(id: u16, name: &str, qtype: u16, rd: bool, mdns_qu: bool) -> Result<Vec<u8>, DnsError> {
    let mut pkt = Vec::with_capacity(64);
    pkt.extend_from_slice(&id.to_be_bytes());
    let flags: u16 = if rd { 0x0100 } else { 0x0000 };
    pkt.extend_from_slice(&flags.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    pkt.extend_from_slice(&[0; 6]); // ANCOUNT, NSCOUNT, ARCOUNT
    encode_name(name, &mut pkt)?;
    pkt.extend_from_slice(&qtype.to_be_bytes());
    let qclass = QCLASS_IN | if mdns_qu { 0x8000 } else { 0 };
    pkt.extend_from_slice(&qclass.to_be_bytes());
    Ok(pkt)
}

/// Encodes an mDNS unsolicited/solicited `A` response (`QR=1, AA=1`, `id=0`,
/// cache-flush bit `0x8000`, `ttl_secs`).
pub fn encode_mdns_a_response(hostname_local: &str, ip: [u8; 4], ttl_secs: u32) -> Result<Vec<u8>, DnsError> {
    let mut pkt = Vec::with_capacity(64);
    pkt.extend_from_slice(&0u16.to_be_bytes()); // id = 0
    pkt.extend_from_slice(&0x8400u16.to_be_bytes()); // QR=1, AA=1
    pkt.extend_from_slice(&0u16.to_be_bytes()); // QDCOUNT = 0
    pkt.extend_from_slice(&1u16.to_be_bytes()); // ANCOUNT = 1
    pkt.extend_from_slice(&[0; 4]); // NSCOUNT, ARCOUNT
    encode_name(hostname_local, &mut pkt)?;
    pkt.extend_from_slice(&QTYPE_A.to_be_bytes());
    pkt.extend_from_slice(&(QCLASS_IN | 0x8000).to_be_bytes()); // IN + cache-flush
    pkt.extend_from_slice(&ttl_secs.to_be_bytes());
    pkt.extend_from_slice(&4u16.to_be_bytes());
    pkt.extend_from_slice(&ip);
    Ok(pkt)
}

/// Parses an inbound mDNS query packet (`QR == 0`), returning the first `(qname, qtype)`.
pub fn decode_mdns_query(pkt: &[u8]) -> Option<(String, u16)> {
    if pkt.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    if flags & 0x8000 != 0 {
        return None; // response, not query
    }
    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]);
    if qdcount == 0 {
        return None;
    }
    let (qname, next) = decode_name(pkt, 12).ok()?;
    if next + 4 > pkt.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
    Some((qname, qtype))
}

struct RawRr {
    owner: String,
    rtype: u16,
    rclass: u16,
    ttl: u32,
    rdata_off: usize,
    rdata_len: usize,
}

/// Strict RFC 1035 response decoder: rejects compression loops, enforces `expected_id` & `expected_qname`,
/// follows up to 8 CNAME hops inside Answer section, and returns all A records + minimum TTL.
pub fn decode_response(pkt: &[u8], expected_id: u16, expected_qname: &str) -> Result<DnsAnswer, DnsError> {
    if pkt.len() < 12 {
        return Err(DnsError::MalformedPacket);
    }
    let id = u16::from_be_bytes([pkt[0], pkt[1]]);
    if id != expected_id {
        return Err(DnsError::MalformedPacket);
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    if (flags & 0x8000) == 0 {
        return Err(DnsError::MalformedPacket); // QR must be 1
    }
    if (flags & 0x0200) != 0 {
        return Err(DnsError::Truncated); // TC=1 -> caller falls back to TCP
    }
    match flags & 0x000F {
        0 => {}
        3 => return Err(DnsError::NxDomain),
        _ => return Err(DnsError::ServerFailure),
    }
    let qdcount = usize::from(u16::from_be_bytes([pkt[4], pkt[5]]));
    let ancount = usize::from(u16::from_be_bytes([pkt[6], pkt[7]]));
    let want = expected_qname.strip_suffix('.').unwrap_or(expected_qname).to_ascii_lowercase();

    let mut pos = 12usize;
    for q_idx in 0..qdcount {
        let (qname, next) = decode_name(pkt, pos)?;
        if next + 4 > pkt.len() {
            return Err(DnsError::MalformedPacket);
        }
        if q_idx == 0 && qname != want {
            return Err(DnsError::MalformedPacket);
        }
        pos = next + 4;
    }

    let mut rrs = Vec::with_capacity(ancount.min(64));
    for _ in 0..ancount {
        let (owner, next) = decode_name(pkt, pos)?;
        if next + 10 > pkt.len() {
            return Err(DnsError::MalformedPacket);
        }
        let rtype = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
        let rclass = u16::from_be_bytes([pkt[next + 2], pkt[next + 3]]) & 0x7FFF;
        let ttl = u32::from_be_bytes(pkt[next + 4..next + 8].try_into().unwrap());
        let rdlen = usize::from(u16::from_be_bytes([pkt[next + 8], pkt[next + 9]]));
        let rdata_off = next + 10;
        if rdata_off + rdlen > pkt.len() {
            return Err(DnsError::MalformedPacket);
        }
        rrs.push(RawRr { owner, rtype, rclass, ttl, rdata_off, rdata_len: rdlen });
        pos = rdata_off + rdlen;
    }

    // Follow up to MAX_CNAME_HOPS CNAME links starting from `want`.
    let mut current = want;
    let mut final_cname: Option<String> = None;
    let mut min_ttl = u32::MAX;
    for _ in 0..MAX_CNAME_HOPS {
        let mut found_cname = None;
        for rr in &rrs {
            if rr.rclass == QCLASS_IN && rr.rtype == QTYPE_CNAME && rr.owner == current {
                let (target, _) = decode_name(pkt, rr.rdata_off)?;
                min_ttl = min_ttl.min(rr.ttl);
                found_cname = Some(target);
                break;
            }
        }
        match found_cname {
            Some(next_name) if next_name != current => {
                final_cname = Some(next_name.clone());
                current = next_name;
            }
            _ => break,
        }
    }

    let mut ips = Vec::new();
    for rr in &rrs {
        if rr.rclass == QCLASS_IN && rr.rtype == QTYPE_A && rr.rdata_len == 4 && rr.owner == current {
            let ip: [u8; 4] = pkt[rr.rdata_off..rr.rdata_off + 4].try_into().unwrap();
            if !ips.contains(&ip) {
                ips.push(ip);
            }
            min_ttl = min_ttl.min(rr.ttl);
        }
    }
    if ips.is_empty() {
        return Err(DnsError::NxDomain);
    }
    Ok(DnsAnswer {
        ips,
        ttl_secs: if min_ttl == u32::MAX { 60 } else { min_ttl },
        cname: final_cname,
    })
}

#[derive(Clone)]
struct CacheEntry {
    name: String,
    ips: Option<Vec<[u8; 4]>>, // None => negative NXDOMAIN cache entry
    expires_ms: u64,
    last_used_ms: u64,
}

/// Caching recursive DNS stub + mDNS `.local` resolver driven over `NetStack`.
pub struct DnsResolver {
    servers: Vec<[u8; 4]>,
    cache: Vec<CacheEntry>,
}

impl DnsResolver {
    pub fn new(servers: &[[u8; 4]]) -> Self {
        Self { servers: servers.to_vec(), cache: Vec::new() }
    }

    pub fn set_servers(&mut self, servers: &[[u8; 4]]) {
        self.servers = servers.to_vec();
    }

    pub fn servers(&self) -> &[[u8; 4]] {
        &self.servers
    }

    fn cache_lookup(&mut self, key: &str, now_ms: u64) -> Option<Result<Vec<[u8; 4]>, DnsError>> {
        self.cache.retain(|e| e.expires_ms > now_ms);
        for entry in &mut self.cache {
            if entry.name == key {
                entry.last_used_ms = now_ms;
                return Some(match &entry.ips {
                    Some(ips) => Ok(ips.clone()),
                    None => Err(DnsError::NxDomain),
                });
            }
        }
        None
    }

    fn cache_insert(&mut self, key: String, ips: Option<Vec<[u8; 4]>>, ttl_secs: u32, now_ms: u64) {
        self.cache.retain(|e| e.expires_ms > now_ms && e.name != key);
        if self.cache.len() >= CACHE_CAP {
            if let Some((idx, _)) = self.cache.iter().enumerate().min_by_key(|(_, e)| e.last_used_ms) {
                self.cache.swap_remove(idx);
            }
        }
        let clamped_ttl = if ips.is_some() {
            ttl_secs.clamp(1, 86_400)
        } else {
            ttl_secs.clamp(1, NEGATIVE_CACHE_CAP_SECS)
        };
        self.cache.push(CacheEntry {
            name: key,
            ips,
            expires_ms: now_ms.saturating_add(u64::from(clamped_ttl) * 1000),
            last_used_ms: now_ms,
        });
    }

    /// Resolves `host` to IPv4 addresses: IPv4 literal -> `"localhost"` -> cache -> `.local` mDNS
    /// -> recursive DNS servers (UDP, TCP fallback on `TC=1`, 3 attempts across servers).
    pub fn resolve_a(
        &mut self,
        stack: &NetStack,
        host: &str,
        now_ms: u64,
        rand_u16: u16,
    ) -> Result<Vec<[u8; 4]>, DnsError> {
        self.resolve_a_with_flush(stack, host, now_ms, rand_u16, || {})
    }

    /// Like [`Self::resolve_a`], invoking `flush` after queuing packets onto `stack` so a live
    /// network domain can transmit immediately without waiting for the next poll tick.
    pub fn resolve_a_with_flush(
        &mut self,
        stack: &NetStack,
        host: &str,
        now_ms: u64,
        rand_u16: u16,
        mut flush: impl FnMut(),
    ) -> Result<Vec<[u8; 4]>, DnsError> {
        let key = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        if key.is_empty() {
            return Err(DnsError::InvalidName);
        }
        if let Ok(v4) = key.parse::<Ipv4Addr>() {
            return Ok(vec![v4.octets()]);
        }
        if key == "localhost" {
            return Ok(vec![[127, 0, 0, 1]]);
        }
        if let Some(hit) = self.cache_lookup(&key, now_ms) {
            return hit;
        }
        if key.ends_with(".local") {
            let ans = query_mdns(stack, &key, &mut flush)?;
            self.cache_insert(key, Some(ans.ips.clone()), ans.ttl_secs, now_ms);
            return Ok(ans.ips);
        }
        if self.servers.is_empty() {
            return Err(DnsError::NoServers);
        }
        let mut last_err = DnsError::Timeout;
        for attempt in 0..3usize {
            let server = self.servers[attempt % self.servers.len()];
            let txid = rand_u16.wrapping_add(attempt as u16);
            match query_dns_udp_or_tcp(stack, server, &key, txid, &mut flush) {
                Ok(ans) => {
                    self.cache_insert(key, Some(ans.ips.clone()), ans.ttl_secs, now_ms);
                    return Ok(ans.ips);
                }
                Err(DnsError::NxDomain) => {
                    self.cache_insert(key, None, NEGATIVE_CACHE_CAP_SECS, now_ms);
                    return Err(DnsError::NxDomain);
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }
}

fn query_mdns(stack: &NetStack, host: &str, flush: &mut impl FnMut()) -> Result<DnsAnswer, DnsError> {
    let query = encode_query(0, host, QTYPE_A, false, true)?;
    let sock = stack.open(2, 2, 17);
    if sock < 0 {
        return Err(DnsError::Timeout);
    }
    let id = sock as u32;
    let _ = stack.set_opt(id, OPT_ADD_MEMBERSHIP, i64::from(u32::from_ne_bytes(MDNS_ADDR)));
    let _ = stack.bind(id, 0, 0);
    let dst = (u32::from_ne_bytes(MDNS_ADDR), MDNS_PORT);
    let mut buf = [0u8; 1500];
    let mut res = Err(DnsError::Timeout);
    for _ in 0..2 {
        let _ = stack.send(id, &query, Some(dst));
        flush();
        if stack.wait(id, POLLIN, 400) & POLLIN != 0 {
            let mut from = (0, 0);
            let n = stack.recv(id, &mut buf, 0, &mut from);
            if n > 0 {
                if let Ok(ans) = decode_response(&buf[..n as usize], 0, host) {
                    res = Ok(ans);
                    break;
                }
            }
        }
    }
    let _ = stack.close(id);
    res
}

fn query_dns_udp_or_tcp(
    stack: &NetStack,
    server: [u8; 4],
    host: &str,
    txid: u16,
    flush: &mut impl FnMut(),
) -> Result<DnsAnswer, DnsError> {
    let query = encode_query(txid, host, QTYPE_A, true, false)?;
    let sock = stack.open(2, 2, 17);
    if sock < 0 {
        return Err(DnsError::Timeout);
    }
    let id = sock as u32;
    let dst = (u32::from_ne_bytes(server), DNS_PORT);
    let _ = stack.send(id, &query, Some(dst));
    flush();
    let mut buf = [0u8; 1500];
    let udp_res = if stack.wait(id, POLLIN, 1000) & POLLIN != 0 {
        let mut from = (0, 0);
        let n = stack.recv(id, &mut buf, 0, &mut from);
        if n > 0 {
            decode_response(&buf[..n as usize], txid, host)
        } else {
            Err(DnsError::Timeout)
        }
    } else {
        Err(DnsError::Timeout)
    };
    let _ = stack.close(id);
    match udp_res {
        Err(DnsError::Truncated) => query_dns_tcp(stack, server, &query, host, txid, flush),
        other => other,
    }
}

fn query_dns_tcp(
    stack: &NetStack,
    server: [u8; 4],
    query: &[u8],
    host: &str,
    txid: u16,
    flush: &mut impl FnMut(),
) -> Result<DnsAnswer, DnsError> {
    let sock = stack.open(2, 1, 6);
    if sock < 0 {
        return Err(DnsError::Timeout);
    }
    let id = sock as u32;
    let rc = stack.connect(id, u32::from_ne_bytes(server), DNS_PORT);
    flush();
    if rc != 0 && rc != -EINPROGRESS {
        let _ = stack.close(id);
        return Err(DnsError::Timeout);
    }
    if rc == -EINPROGRESS && (stack.wait(id, POLLOUT, 1500) & POLLOUT) == 0 {
        let _ = stack.close(id);
        return Err(DnsError::Timeout);
    }
    let mut framed = Vec::with_capacity(2 + query.len());
    framed.extend_from_slice(&(query.len() as u16).to_be_bytes());
    framed.extend_from_slice(query);
    let _ = stack.send(id, &framed, None);
    flush();

    let mut rx = Vec::new();
    let mut tmp = [0u8; 1500];
    let mut target_len: Option<usize> = None;
    for _ in 0..8 {
        if stack.wait(id, POLLIN, 500) & POLLIN == 0 {
            break;
        }
        let mut from = (0, 0);
        let n = stack.recv(id, &mut tmp, 0, &mut from);
        if n <= 0 {
            if n == -(EAGAIN as isize) { continue; }
            break;
        }
        rx.extend_from_slice(&tmp[..n as usize]);
        if target_len.is_none() && rx.len() >= 2 {
            target_len = Some(usize::from(u16::from_be_bytes([rx[0], rx[1]])));
        }
        if let Some(need) = target_len {
            if rx.len() >= 2 + need {
                let _ = stack.close(id);
                return decode_response(&rx[2..2 + need], txid, host);
            }
        }
    }
    let _ = stack.close(id);
    Err(DnsError::Timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_codec_compression_loop_cname_and_mdns() {
        // 1. Encode query & verify wire header.
        let q = encode_query(0xBEEF, "www.example.com", QTYPE_A, true, false).unwrap();
        assert_eq!(&q[0..4], &[0xBE, 0xEF, 0x01, 0x00]);
        assert_eq!(&q[4..6], &[0x00, 0x01]);
        assert_eq!(decode_name(&q, 12).unwrap().0, "www.example.com");

        // 2. Build a multi-label compressed response with CNAME -> A chain:
        //    Question (offset 12): www.example.com
        //    Answer 1: ptr(0xC0 0x0C) CNAME -> edge.ptr(0xC0 0x10) (edge.example.com) TTL 300
        //    Answer 2: ptr to edge.example.com A -> 93.184.216.34 TTL 120
        let mut resp = Vec::new();
        resp.extend_from_slice(&0xBEEFu16.to_be_bytes());
        resp.extend_from_slice(&0x8180u16.to_be_bytes()); // QR=1, RD=1, RA=1, NOERROR
        resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        resp.extend_from_slice(&2u16.to_be_bytes()); // ANCOUNT=2
        resp.extend_from_slice(&[0; 4]);
        // offset 12: 3 www (offset 16: 7 example 3 com 0)
        resp.extend_from_slice(&[3, b'w', b'w', b'w', 7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm', 0]);
        resp.extend_from_slice(&[0, 1, 0, 1]); // QTYPE=A, QCLASS=IN
        // Answer 1: CNAME www.example.com -> edge.example.com
        resp.extend_from_slice(&[0xC0, 0x0C]); // ptr -> offset 12
        resp.extend_from_slice(&[0, 5, 0, 1]); // CNAME, IN
        resp.extend_from_slice(&300u32.to_be_bytes());
        resp.extend_from_slice(&7u16.to_be_bytes()); // rdata len
        let edge_off = resp.len() as u8;
        resp.extend_from_slice(&[4, b'e', b'd', b'g', b'e', 0xC0, 0x10]); // edge + ptr to example.com (offset 16)
        // Answer 2: A edge.example.com -> 93.184.216.34
        resp.extend_from_slice(&[0xC0, edge_off]);
        resp.extend_from_slice(&[0, 1, 0, 1]); // A, IN
        resp.extend_from_slice(&120u32.to_be_bytes());
        resp.extend_from_slice(&4u16.to_be_bytes());
        resp.extend_from_slice(&[93, 184, 216, 34]);

        let ans = decode_response(&resp, 0xBEEF, "WWW.EXAMPLE.COM.").unwrap();
        assert_eq!(ans.ips, vec![[93, 184, 216, 34]]);
        assert_eq!(ans.ttl_secs, 120);
        assert_eq!(ans.cname.as_deref(), Some("edge.example.com"));

        // 3. Reject cyclic compression pointer `0xC0 0x0C` at offset 12 -> CompressionLoop!
        let mut loop_pkt = vec![0xBE, 0xEF, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0];
        loop_pkt.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1]);
        assert_eq!(decode_response(&loop_pkt, 0xBEEF, "a.test"), Err(DnsError::CompressionLoop));

        // 4. Truncated (TC=1) flagged cleanly for TCP fallback.
        let mut tc_pkt = resp.clone();
        tc_pkt[2] |= 0x02;
        assert_eq!(decode_response(&tc_pkt, 0xBEEF, "www.example.com"), Err(DnsError::Truncated));

        // 5. mDNS query & response wire bytes (`*.local`, id=0, AA=1, cache-flush bit 0x8000).
        let mdns_q = encode_query(0, "makepad.local", QTYPE_A, false, true).unwrap();
        assert_eq!(&mdns_q[0..4], &[0, 0, 0, 0]);
        assert_eq!(decode_mdns_query(&mdns_q), Some(("makepad.local".to_string(), QTYPE_A)));
        let mdns_r = encode_mdns_a_response("makepad.local", [192, 0, 2, 77], 120).unwrap();
        assert_eq!(&mdns_r[0..4], &[0x00, 0x00, 0x84, 0x00]); // id=0, QR=1, AA=1
        let mdns_ans = decode_response(&mdns_r, 0, "makepad.local").unwrap();
        assert_eq!(mdns_ans.ips, vec![[192, 0, 2, 77]]);
        assert_eq!(mdns_ans.ttl_secs, 120);
    }
}
