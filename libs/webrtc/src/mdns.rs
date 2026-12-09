//! Pure-Rust mDNS host candidate obfuscation (`<uuid4>.local`, RFC 6762).
//! Strictly checks `makepad_network::lan::allowed()` before opening any multicast
//! socket (`224.0.0.251:5353`), cleanly suppressing LAN mDNS when disabled.

use makepad_network::{lan, tls::os_random};
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, UdpSocket},
};

pub const MDNS_MULTICAST_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
pub const MDNS_PORT: u16 = 5353;
pub const QTYPE_A: u16 = 1;
pub const QTYPE_AAAA: u16 = 28;
const QCLASS_IN: u16 = 1;
const QCLASS_UNICAST_RESPONSE: u16 = 0x8001;
const MAX_DNS_NAME_LEN: usize = 253;
const MAX_POINTER_JUMPS: usize = 8;

/// Generates a random `<uuid4>.local` mDNS hostname using the OS CSPRNG.
pub fn generate_mdns_hostname() -> io::Result<String> {
    let mut b = [0u8; 16];
    os_random(&mut b)?;
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // variant 1
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}.local",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    ))
}

/// Validates a `<label>.local` mDNS hostname (strictly ASCII labels, no control chars).
pub fn is_mdns_hostname(host: &str) -> bool {
    if host.len() > MAX_DNS_NAME_LEN || host.len() < 7 {
        return false;
    }
    let Some(stem) = host.strip_suffix(".local") else {
        return false;
    };
    if stem.is_empty() || stem.starts_with('.') || stem.ends_with('.') {
        return false;
    }
    stem.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn encode_dns_name(out: &mut Vec<u8>, host: &str) -> Option<()> {
    let trimmed = host.trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > MAX_DNS_NAME_LEN {
        return None;
    }
    for label in trimmed.split('.') {
        let len = label.len();
        if len == 0 || len > 63 {
            return None;
        }
        out.push(len as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    Some(())
}

/// Decodes a DNS/mDNS wire name with strict backwards-pointer and jump-count bounds.
/// Never loops or panics on crafted compression pointers.
fn decode_dns_name(packet: &[u8], start: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut pos = start;
    let mut end_after_name = None;
    let mut jumps = 0usize;
    let mut total_len = 0usize;

    loop {
        let &len = packet.get(pos)?;
        if len == 0 {
            if end_after_name.is_none() {
                end_after_name = Some(pos + 1);
            }
            break;
        }
        if len & 0xc0 == 0xc0 {
            let next_byte = *packet.get(pos + 1)?;
            let ptr = ((usize::from(len & 0x3f)) << 8) | usize::from(next_byte);
            // Only allow backward pointers to prevent loops or forward-jump tricks.
            if ptr >= pos || jumps >= MAX_POINTER_JUMPS {
                return None;
            }
            if end_after_name.is_none() {
                end_after_name = Some(pos + 2);
            }
            pos = ptr;
            jumps += 1;
            continue;
        }
        if len & 0xc0 != 0 {
            return None;
        }
        let l = usize::from(len);
        let raw = packet.get(pos + 1..pos + 1 + l)?;
        let label = std::str::from_utf8(raw).ok()?;
        total_len += l + usize::from(!labels.is_empty());
        if total_len > MAX_DNS_NAME_LEN {
            return None;
        }
        labels.push(label);
        pos += 1 + l;
    }
    Some((labels.join("."), end_after_name?))
}

/// Encodes an mDNS query packet for `hostname` (`QTYPE_A` or `QTYPE_AAAA`).
pub fn encode_query(hostname: &str, qtype: u16) -> Option<Vec<u8>> {
    if !is_mdns_hostname(hostname) {
        return None;
    }
    let mut out = Vec::with_capacity(64);
    // Header: ID=0, Flags=0 (query), QDCOUNT=1, AN=0, NS=0, AR=0
    out.extend_from_slice(&[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    encode_dns_name(&mut out, hostname)?;
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&QCLASS_UNICAST_RESPONSE.to_be_bytes());
    Some(out)
}

/// Encodes an authoritative mDNS A or AAAA response packet for `hostname -> ip`.
pub fn encode_response(hostname: &str, ip: IpAddr, ttl_secs: u32) -> Option<Vec<u8>> {
    if !is_mdns_hostname(hostname) {
        return None;
    }
    let mut out = Vec::with_capacity(96);
    // Header: ID=0, Flags=0x8400 (QR=1, AA=1), QD=0, AN=1, NS=0, AR=0
    out.extend_from_slice(&[0, 0, 0x84, 0x00, 0, 0, 0, 1, 0, 0, 0, 0]);
    encode_dns_name(&mut out, hostname)?;
    match ip {
        IpAddr::V4(v4) => {
            out.extend_from_slice(&QTYPE_A.to_be_bytes());
            out.extend_from_slice(&QCLASS_IN.to_be_bytes());
            out.extend_from_slice(&ttl_secs.to_be_bytes());
            out.extend_from_slice(&4u16.to_be_bytes());
            out.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            out.extend_from_slice(&QTYPE_AAAA.to_be_bytes());
            out.extend_from_slice(&QCLASS_IN.to_be_bytes());
            out.extend_from_slice(&ttl_secs.to_be_bytes());
            out.extend_from_slice(&16u16.to_be_bytes());
            out.extend_from_slice(&v6.octets());
        }
    }
    Some(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdnsQuestion {
    pub name: String,
    pub qtype: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdnsAnswer {
    pub name: String,
    pub ip: IpAddr,
    pub ttl_secs: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MdnsPacket {
    pub is_response: bool,
    pub questions: Vec<MdnsQuestion>,
    pub answers: Vec<MdnsAnswer>,
}

/// Parses an mDNS packet safely. Never panics on malformed or malicious input.
pub fn parse_packet(packet: &[u8]) -> Option<MdnsPacket> {
    if packet.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    let is_response = (flags & 0x8000) != 0;
    let qdcount = usize::from(u16::from_be_bytes([packet[4], packet[5]])).min(32);
    let ancount = usize::from(u16::from_be_bytes([packet[6], packet[7]])).min(32);

    let mut pos = 12usize;
    let mut questions = Vec::new();
    for _ in 0..qdcount {
        let (name, next) = decode_dns_name(packet, pos)?;
        let tail = packet.get(next..next + 4)?;
        let qtype = u16::from_be_bytes([tail[0], tail[1]]);
        pos = next + 4;
        questions.push(MdnsQuestion { name, qtype });
    }

    let mut answers = Vec::new();
    for _ in 0..ancount {
        let (name, next) = decode_dns_name(packet, pos)?;
        let hdr = packet.get(next..next + 10)?;
        let rtype = u16::from_be_bytes([hdr[0], hdr[1]]);
        let ttl_secs = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        let rdlen = usize::from(u16::from_be_bytes([hdr[8], hdr[9]]));
        let rdata = packet.get(next + 10..next + 10 + rdlen)?;
        pos = next + 10 + rdlen;
        match (rtype, rdata.len()) {
            (QTYPE_A, 4) => {
                let ip = IpAddr::V4(Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]));
                answers.push(MdnsAnswer { name, ip, ttl_secs });
            }
            (QTYPE_AAAA, 16) => {
                if let Ok(octets) = <[u8; 16]>::try_from(rdata) {
                    let ip = IpAddr::V6(Ipv6Addr::from(octets));
                    answers.push(MdnsAnswer { name, ip, ttl_secs });
                }
            }
            _ => {}
        }
    }

    Some(MdnsPacket {
        is_response,
        questions,
        answers,
    })
}

/// Manages local `.local` mDNS registrations and peer queries.
/// Automatically suppresses all multicast socket operations when `makepad_network::lan::allowed()` is false.
pub struct MdnsResolver {
    socket: Option<UdpSocket>,
    local_hosts: HashMap<String, IpAddr>,
    remote_cache: HashMap<String, IpAddr>,
}

impl MdnsResolver {
    /// Creates an mDNS resolver. Opens a non-blocking UDP socket ONLY when `lan::allowed()` is true.
    pub fn new() -> Self {
        let socket = if lan::allowed() {
            UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
                .ok()
                .and_then(|s| {
                    s.set_nonblocking(true).ok()?;
                    Some(s)
                })
        } else {
            None
        };
        Self {
            socket,
            local_hosts: HashMap::new(),
            remote_cache: HashMap::new(),
        }
    }

    pub fn is_network_active(&self) -> bool {
        self.socket.is_some()
    }

    /// Registers a local IP under a freshly generated `<uuid4>.local` hostname.
    pub fn register_local(&mut self, ip: IpAddr) -> Option<String> {
        let host = generate_mdns_hostname().ok()?;
        self.local_hosts.insert(host.clone(), ip);
        if let (Some(sock), Some(pkt)) = (&self.socket, encode_response(&host, ip, 120)) {
            let dest = SocketAddr::V4(SocketAddrV4::new(MDNS_MULTICAST_V4, MDNS_PORT));
            let _ = sock.send_to(&pkt, dest);
        }
        Some(host)
    }

    pub fn lookup(&self, host: &str) -> Option<IpAddr> {
        self.local_hosts
            .get(host)
            .or_else(|| self.remote_cache.get(host))
            .copied()
    }

    /// Sends an mDNS query for a remote `<uuid>.local` name (no-op if LAN is disallowed).
    pub fn query_remote(&self, host: &str) {
        if !is_mdns_hostname(host) {
            return;
        }
        let Some(sock) = &self.socket else {
            return;
        };
        let dest = SocketAddr::V4(SocketAddrV4::new(MDNS_MULTICAST_V4, MDNS_PORT));
        if let Some(pkt) = encode_query(host, QTYPE_A) {
            let _ = sock.send_to(&pkt, dest);
        }
    }

    /// Non-blocking poll for incoming mDNS packets (answers local queries & updates cache).
    pub fn poll(&mut self) -> Vec<(String, IpAddr)> {
        let mut resolved = Vec::new();
        let Some(sock) = &self.socket else {
            return resolved;
        };
        let mut buf = [0u8; 1500];
        for _ in 0..16 {
            let Ok((n, from)) = sock.recv_from(&mut buf) else {
                break;
            };
            let Some(pkt) = parse_packet(&buf[..n]) else {
                continue;
            };
            if pkt.is_response {
                for ans in pkt.answers {
                    if is_mdns_hostname(&ans.name) {
                        self.remote_cache.insert(ans.name.clone(), ans.ip);
                        resolved.push((ans.name, ans.ip));
                    }
                }
            } else {
                for q in pkt.questions {
                    if let Some(&ip) = self.local_hosts.get(&q.name) {
                        if let Some(resp) = encode_response(&q.name, ip, 120) {
                            let _ = sock.send_to(&resp, from);
                        }
                    }
                }
            }
        }
        resolved
    }
}

impl Default for MdnsResolver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mdns_encode_decode_and_loop_protection() {
        let host = generate_mdns_hostname().unwrap();
        assert!(is_mdns_hostname(&host));
        assert!(host.ends_with(".local"));

        let q = encode_query(&host, QTYPE_A).unwrap();
        let pq = parse_packet(&q).unwrap();
        assert!(!pq.is_response);
        assert_eq!(pq.questions.len(), 1);
        assert_eq!(pq.questions[0].name, host);

        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 42));
        let r = encode_response(&host, ip, 120).unwrap();
        let pr = parse_packet(&r).unwrap();
        assert!(pr.is_response);
        assert_eq!(pr.answers.len(), 1);
        assert_eq!(pr.answers[0].ip, ip);

        // Self-referential compression pointer must be rejected without looping or panicking.
        let malicious = [0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xc0, 0x0c, 0, 1, 0, 1];
        assert!(parse_packet(&malicious).is_none());
    }
}
