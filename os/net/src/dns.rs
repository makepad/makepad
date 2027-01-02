//! Pure-Rust RFC 1035 DNS stub resolver and RFC 6762 mDNS resolver/responder
//! (`#![forbid(unsafe_code)]`, zero external deps).

use crate::tcp::{IfId, NetStack, EAGAIN, EINPROGRESS, OPT_ADD_MEMBERSHIP, OPT_BIND_IFACE, POLLIN, POLLOUT};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DNS_PORT: u16 = 53;
pub const MDNS_ADDR: [u8; 4] = [224, 0, 0, 251];
pub const MDNS_PORT: u16 = 5353;
pub const QTYPE_A: u16 = 1;
pub const QTYPE_CNAME: u16 = 5;
pub const QCLASS_IN: u16 = 1;
pub const QTYPE_PTR: u16 = 12;
pub const QTYPE_TXT: u16 = 16;
pub const QTYPE_AAAA: u16 = 28;
pub const QTYPE_SRV: u16 = 33;
pub const QTYPE_NSEC: u16 = 47;
pub const QTYPE_SVCB: u16 = 64;
pub const QTYPE_HTTPS: u16 = 65;
pub const QTYPE_ANY: u16 = 255;
/// RFC 6763 §9 service-type enumeration name.
pub const DNS_SD_META_QUERY: &str = "_services._dns-sd._udp.local";

const MAX_COMPRESSION_JUMPS: usize = 16;
const MAX_NAME_LEN: usize = 253;
/// Links of a CNAME chain followed for one lookup, however many answers they come in.
const MAX_CNAME_HOPS: usize = 8;
const CACHE_CAP: usize = 256;
const NEGATIVE_CACHE_CAP_SECS: u32 = 60;
const MAX_MDNS_QUESTIONS: usize = 32;
/// Cache-flush bit on the class of an mDNS record only its owner holds (RFC 6762 §10.2).
const CACHE_FLUSH: u16 = 0x8000;
/// On the class of an mDNS question: the asker takes a unicast answer (RFC 6762 §5.4).
const UNICAST_RESPONSE: u16 = 0x8000;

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

impl DnsError {
    /// What `NetSocketOps::sock_resolve` answers: 0 where the name has no address, `-EAGAIN`
    /// where nobody could say and a later lookup may.
    pub fn resolve_code(self) -> i32 {
        match self {
            Self::NxDomain | Self::InvalidName => 0,
            _ => -EAGAIN,
        }
    }
}

/// How long one server has to answer a UDP query.
const UDP_ANSWER_WAIT: Duration = Duration::from_millis(1000);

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
    let (mut name, next) = decode_name_keep_case(pkt, start)?;
    name.make_ascii_lowercase();
    Ok((name, next))
}

/// [`decode_name`] with the sender's case kept, for DNS-SD instance names shown to people.
fn decode_name_keep_case(pkt: &[u8], start: usize) -> Result<(String, usize), DnsError> {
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
                name.push_str(label_str);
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
    let qclass = QCLASS_IN | if mdns_qu { UNICAST_RESPONSE } else { 0 };
    pkt.extend_from_slice(&qclass.to_be_bytes());
    Ok(pkt)
}

/// Encodes an mDNS unsolicited/solicited `A` response (`QR=1, AA=1`, `id=0`,
/// cache-flush bit, `ttl_secs`), with the `NSEC` that says the host has no other record.
pub fn encode_mdns_a_response(hostname_local: &str, ip: [u8; 4], ttl_secs: u32) -> Result<Vec<u8>, DnsError> {
    let mut msg = MdnsMessage::default();
    msg.host(hostname_local, ip, ttl_secs, HostAsked { address: true, other: false })?;
    Ok(msg.encode())
}

/// The reply to an mDNS query about the host `hostname_local`, or `None` when it asks about
/// something else. Send it to [`mdns_reply_to`].
pub fn answer_mdns_host_query(hostname_local: &str, ip: [u8; 4], ttl_secs: u32, pkt: &[u8]) -> Option<Vec<u8>> {
    let host = hostname_local.trim_end_matches('.').to_ascii_lowercase();
    let asked = HostAsked::of(&host, &decode_mdns_queries(pkt));
    let mut msg = MdnsMessage::default();
    msg.host(hostname_local, ip, ttl_secs, asked).ok()?;
    (!msg.answers.is_empty()).then(|| msg.encode())
}

/// Where the answer to the mDNS query `pkt` goes: to its sender when every question takes a
/// unicast answer (`QU`) or it was sent from a port other than 5353, else to the group.
pub fn mdns_reply_to(pkt: &[u8], from: ([u8; 4], u16)) -> ([u8; 4], u16) {
    let questions = decode_mdns_questions(pkt);
    let unicast = !questions.is_empty() && questions.iter().all(|&(_, _, class)| class & UNICAST_RESPONSE != 0);
    if unicast || from.1 != MDNS_PORT { from } else { (MDNS_ADDR, MDNS_PORT) }
}

/// What a query asks about a host that has an `A` record and no other.
#[derive(Clone, Copy, Default)]
struct HostAsked {
    address: bool,
    /// A type the host does not have. Silence would keep the asker waiting for it: Apple and
    /// Android resolvers hold back the `A` they already have until `AAAA` or `HTTPS` times out.
    other: bool,
}

impl HostAsked {
    fn of(host: &str, queries: &[(String, u16)]) -> Self {
        let mut asked = Self::default();
        for (_, qtype) in queries.iter().filter(|(name, _)| name == host) {
            if matches!(*qtype, QTYPE_A | QTYPE_ANY) { asked.address = true } else { asked.other = true }
        }
        asked
    }
}

/// An mDNS response being put together.
#[derive(Default)]
struct MdnsMessage {
    answers: Vec<Vec<u8>>,
    additional: Vec<Vec<u8>>,
}

impl MdnsMessage {
    /// The host's `A` record and the `NSEC` for all it does not have (RFC 6762 §6.1): what was
    /// asked for as answers, the other one along with them.
    fn host(&mut self, name: &str, ip: [u8; 4], ttl: u32, asked: HostAsked) -> Result<(), DnsError> {
        let host = wire_name(name)?;
        let unique = QCLASS_IN | CACHE_FLUSH;
        let mut types = host.clone(); // the next name is the host's own: nothing follows it
        types.extend_from_slice(&[0, 1, 0x40]); // window 0, one byte, bit 1 = A
        let address = rr(&host, QTYPE_A, unique, ttl, &ip)?;
        let denial = rr(&host, QTYPE_NSEC, unique, ttl, &types)?;
        if !(asked.address || asked.other) { return Ok(()); }
        for (record, asked) in [(address, asked.address), (denial, asked.other)] {
            let section = if asked { &mut self.answers } else { &mut self.additional };
            section.push(record);
        }
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        let mut pkt = vec![0, 0, 0x84, 0, 0, 0]; // id=0, QR=1, AA=1, QDCOUNT=0
        for count in [self.answers.len(), 0, self.additional.len()] {
            pkt.extend_from_slice(&(count as u16).to_be_bytes());
        }
        for record in self.answers.iter().chain(&self.additional) {
            pkt.extend_from_slice(record);
        }
        pkt
    }
}

struct RawRr {
    owner: String,
    rtype: u16,
    rclass: u16,
    ttl: u32,
    rdata_off: usize,
    rdata_len: usize,
}

/// Reads the resource record at `pos` (owner case kept, cache-flush bit cleared);
/// returns it with the offset of the next record.
fn read_rr(pkt: &[u8], pos: usize) -> Result<(RawRr, usize), DnsError> {
    let (owner, next) = decode_name_keep_case(pkt, pos)?;
    if next + 10 > pkt.len() {
        return Err(DnsError::MalformedPacket);
    }
    let rtype = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
    let rclass = u16::from_be_bytes([pkt[next + 2], pkt[next + 3]]) & !CACHE_FLUSH;
    let ttl = u32::from_be_bytes(pkt[next + 4..next + 8].try_into().unwrap());
    let rdata_len = usize::from(u16::from_be_bytes([pkt[next + 8], pkt[next + 9]]));
    let rdata_off = next + 10;
    if rdata_off + rdata_len > pkt.len() {
        return Err(DnsError::MalformedPacket);
    }
    Ok((RawRr { owner, rtype, rclass, ttl, rdata_off, rdata_len }, rdata_off + rdata_len))
}

/// Whether only mDNS answers for `name` (RFC 6762 §3).
fn is_mdns_name(name: &str) -> bool {
    name == "local" || name.ends_with(".local")
}

/// The names of one lookup, in lower case: the one asked for, then each alias it led to.
#[derive(Clone)]
struct AliasChain(Vec<String>);

impl AliasChain {
    fn new(host: &str) -> Self {
        Self(vec![host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()])
    }

    /// The name whose address is wanted now.
    fn current(&self) -> &str { &self.0[self.0.len() - 1] }

    /// A chain that loops or is too long has no address. Nor has one that leaves DNS for mDNS:
    /// a DNS server does not get to name a host of the local link.
    fn follow(&mut self, alias: String) -> Result<(), DnsError> {
        let enters_link = is_mdns_name(&alias) && !is_mdns_name(self.current());
        if enters_link || self.0.len() > MAX_CNAME_HOPS || self.0.contains(&alias) { return Err(DnsError::NxDomain); }
        self.0.push(alias);
        Ok(())
    }
}

/// Strict RFC 1035 response decoder: rejects compression loops, enforces `expected_id` & `expected_qname`,
/// follows up to 8 CNAME hops inside Answer section, and returns all A records + minimum TTL.
/// An alias whose address the server left out comes back without addresses: `cname` is the name to ask next.
pub fn decode_response(pkt: &[u8], expected_id: u16, expected_qname: &str) -> Result<DnsAnswer, DnsError> {
    decode_chain(pkt, expected_id, &mut AliasChain::new(expected_qname))
}

/// [`decode_response`] to the question for the last name of `chain`, which takes on the aliases
/// of an answer that decodes.
fn decode_chain(pkt: &[u8], expected_id: u16, chain: &mut AliasChain) -> Result<DnsAnswer, DnsError> {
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

    let mut pos = 12usize;
    for q_idx in 0..qdcount {
        let (qname, next) = decode_name(pkt, pos)?;
        if next + 4 > pkt.len() {
            return Err(DnsError::MalformedPacket);
        }
        if q_idx == 0 && qname != chain.current() {
            return Err(DnsError::MalformedPacket);
        }
        pos = next + 4;
    }

    let mut rrs = Vec::with_capacity(ancount.min(64));
    for _ in 0..ancount {
        let (mut rr, next) = read_rr(pkt, pos)?;
        rr.owner.make_ascii_lowercase();
        rrs.push(rr);
        pos = next;
    }

    let mut names = chain.clone();
    let mut min_ttl = u32::MAX;
    while let Some(rr) = rrs.iter().find(|rr| rr.rclass == QCLASS_IN && rr.rtype == QTYPE_CNAME && rr.owner == names.current()) {
        let (target, end) = decode_name(pkt, rr.rdata_off)?;
        if end != rr.rdata_off + rr.rdata_len {
            return Err(DnsError::MalformedPacket);
        }
        names.follow(target)?;
        min_ttl = min_ttl.min(rr.ttl);
    }
    let is_alias = names.0.len() > chain.0.len();

    let mut ips = Vec::new();
    for rr in &rrs {
        if rr.rclass == QCLASS_IN && rr.rtype == QTYPE_A && rr.rdata_len == 4 && rr.owner == names.current() {
            let ip: [u8; 4] = pkt[rr.rdata_off..rr.rdata_off + 4].try_into().unwrap();
            if !ips.contains(&ip) {
                ips.push(ip);
            }
            min_ttl = min_ttl.min(rr.ttl);
        }
    }
    if ips.is_empty() && !is_alias {
        return Err(DnsError::NxDomain);
    }
    *chain = names;
    Ok(DnsAnswer {
        ips,
        ttl_secs: if min_ttl == u32::MAX { 60 } else { min_ttl },
        cname: is_alias.then(|| chain.current().to_string()),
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
    state: Mutex<ResolverState>,
}

struct ResolverState {
    servers: Arc<[[u8; 4]]>,
    cache: Vec<CacheEntry>,
}

impl ResolverState {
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
}

impl DnsResolver {
    pub fn new(servers: &[[u8; 4]]) -> Self {
        Self { state: Mutex::new(ResolverState { servers: servers.into(), cache: Vec::new() }) }
    }

    pub fn set_servers(&self, servers: &[[u8; 4]]) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if &*state.servers != servers {
            state.servers = servers.into();
            state.cache.clear();
        }
    }

    pub fn servers(&self) -> Arc<[[u8; 4]]> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).servers.clone()
    }

    /// Resolves `host` to IPv4 addresses: IPv4 literal -> `"localhost"` -> cache -> `.local` mDNS
    /// -> recursive DNS servers (UDP, TCP fallback on `TC=1`, 3 attempts across servers).
    pub fn resolve_a(
        &self,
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
        &self,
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
        let servers = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = state.cache_lookup(&key, now_ms) {
                return hit;
            }
            state.servers.clone()
        };

        // Socket I/O (including flush and TCP fallback) owns only this snapshot.
        let result = query_chain(stack, &servers, &key, rand_u16, &mut flush);
        let (ips, ttl) = match &result {
            Ok(ans) => (Some(ans.ips.clone()), ans.ttl_secs),
            Err(DnsError::NxDomain) => (None, NEGATIVE_CACHE_CAP_SECS),
            Err(e) => return Err(*e),
        };
        // A DHCP change invalidates both cached and in-flight answers.
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if Arc::ptr_eq(&state.servers, &servers) {
            state.cache_insert(key, ips, ttl, now_ms);
        }
        result.map(|ans| ans.ips)
    }
}

/// Asks for `host`, then for the name each answer without an address says it is an alias of.
fn query_chain(stack: &NetStack, servers: &[[u8; 4]], host: &str, rand_u16: u16, flush: &mut impl FnMut()) -> Result<DnsAnswer, DnsError> {
    let mut chain = AliasChain::new(host);
    let mut ttl_secs = u32::MAX;
    let mut txid = rand_u16;
    loop {
        let answer = if is_mdns_name(chain.current()) {
            query_mdns(stack, &mut chain, flush)
        } else {
            query_servers(stack, servers, &mut chain, &mut txid, flush)
        }?;
        ttl_secs = ttl_secs.min(answer.ttl_secs);
        // An answer without an address made the chain longer, so this ends.
        if !answer.ips.is_empty() { return Ok(DnsAnswer { ttl_secs, ..answer }); }
    }
}

/// Up to 3 attempts across the servers; `txid` moves on with each.
fn query_servers(stack: &NetStack, servers: &[[u8; 4]], chain: &mut AliasChain, txid: &mut u16, flush: &mut impl FnMut()) -> Result<DnsAnswer, DnsError> {
    let mut result = Err(DnsError::NoServers);
    for &server in servers.iter().cycle().take(3) {
        result = query_dns_udp_or_tcp(stack, server, chain, *txid, flush);
        *txid = txid.wrapping_add(1);
        if matches!(result, Ok(_) | Err(DnsError::NxDomain)) { break; }
    }
    result
}

/// Asks on the default link first, then on the others.
fn query_mdns(stack: &NetStack, chain: &mut AliasChain, flush: &mut impl FnMut()) -> Result<DnsAnswer, DnsError> {
    let first = stack.default_iface();
    let others = IfId::ALL.into_iter().filter(|&i| i != first && stack.is_configured(i));
    let mut result = Err(DnsError::Timeout);
    for iface in std::iter::once(first).chain(others) {
        result = query_mdns_on(stack, iface, chain, flush);
        if result.is_ok() { break; }
    }
    result
}

fn query_mdns_on(stack: &NetStack, iface: IfId, chain: &mut AliasChain, flush: &mut impl FnMut()) -> Result<DnsAnswer, DnsError> {
    let query = encode_query(0, chain.current(), QTYPE_A, false, true)?;
    let sock = stack.open(2, 2, 17);
    if sock < 0 {
        return Err(DnsError::Timeout);
    }
    let id = sock as u32;
    let _ = stack.set_opt(id, OPT_BIND_IFACE, iface as i64);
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
                if let Ok(ans) = decode_chain(&buf[..n as usize], 0, chain) {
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
    chain: &mut AliasChain,
    txid: u16,
    flush: &mut impl FnMut(),
) -> Result<DnsAnswer, DnsError> {
    let query = encode_query(txid, chain.current(), QTYPE_A, true, false)?;
    let sock = stack.open(2, 2, 17);
    if sock < 0 {
        return Err(DnsError::Timeout);
    }
    let id = sock as u32;
    // Connected: only the server itself can answer.
    let _ = stack.connect(id, u32::from_ne_bytes(server), DNS_PORT);
    let _ = stack.send(id, &query, None);
    flush();
    let mut buf = [0u8; 1500];
    let until = Instant::now() + UDP_ANSWER_WAIT;
    let udp_res = loop {
        let left = until.saturating_duration_since(Instant::now()).as_millis() as i32;
        if left == 0 || stack.wait(id, POLLIN, left) & POLLIN == 0 { break Err(DnsError::Timeout); }
        let n = stack.recv(id, &mut buf, 0, &mut (0, 0));
        if n < 0 { break Err(DnsError::Timeout); }
        match decode_chain(&buf[..n as usize], txid, chain) {
            // Not an answer to this query (RFC 5452 9.1): the real one may still come.
            Err(DnsError::MalformedPacket | DnsError::CompressionLoop) => {}
            answer => break answer,
        }
    };
    let _ = stack.close(id);
    match udp_res {
        Err(DnsError::Truncated) => query_dns_tcp(stack, server, &query, chain, txid, flush),
        other => other,
    }
}

fn query_dns_tcp(
    stack: &NetStack,
    server: [u8; 4],
    query: &[u8],
    chain: &mut AliasChain,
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
                return decode_chain(&rx[2..2 + need], txid, chain);
            }
        }
    }
    let _ = stack.close(id);
    Err(DnsError::Timeout)
}

// ----------------------------------------------------------------------
// DNS-SD (RFC 6763) over mDNS (RFC 6762)
// ----------------------------------------------------------------------

/// `name` as a lowercase host label of at most `max` bytes, perhaps none: other characters
/// become single hyphens.
fn host_label(name: &str, max: usize) -> String {
    let mut label = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            label.push(c.to_ascii_lowercase());
        } else if !label.is_empty() && !label.ends_with('-') {
            label.push('-');
        }
    }
    label.truncate(max);
    label.truncate(label.trim_end_matches('-').len());
    label
}

/// `<name>.local` for a machine's host name, whose domain does not count. `None` without a name.
pub fn local_hostname(name: &str) -> Option<String> {
    let label = host_label(name.trim().split('.').next()?, 63);
    (!label.is_empty()).then(|| format!("{label}.local"))
}

/// `<prefix>-<last two MAC bytes as hex>.local`.
pub fn device_local_hostname(prefix: &str, mac: [u8; 6]) -> String {
    let label = host_label(prefix, 63 - "-0000".len());
    let label = if label.is_empty() { "makepad" } else { &label };
    format!("{label}-{:02x}{:02x}.local", mac[4], mac[5])
}

/// One service instance a device offers on the local link.
#[derive(Clone, Copy, Debug)]
pub struct MdnsService<'a> {
    /// Shown to people, one label: `"Makepad Scope A4F2"`.
    pub instance_name: &'a str,
    /// `"_makepad-scope._tcp.local"`.
    pub service_type: &'a str,
    /// `"makepad-scope-a4f2.local"`.
    pub hostname_local: &'a str,
    pub port: u16,
    /// RFC 6763 §6 `key=value` strings.
    pub txt: &'a [(&'a str, &'a str)],
    pub ttl_secs: u32,
}

/// Encodes `<instance>.<service_type>`. The instance is a single label of 1..=63 UTF-8
/// bytes that may hold spaces and dots (RFC 6763 §4.1.1) but no control characters.
pub fn encode_service_instance_name(instance: &str, service_type: &str, out: &mut Vec<u8>) -> Result<(), DnsError> {
    if instance.is_empty() || instance.len() > 63 || instance.chars().any(char::is_control) {
        return Err(DnsError::InvalidName);
    }
    let mut suffix = Vec::new();
    encode_name(service_type, &mut suffix)?;
    out.push(instance.len() as u8);
    out.extend_from_slice(instance.as_bytes());
    out.extend_from_slice(&suffix);
    Ok(())
}

fn encode_txt(txt: &[(&str, &str)]) -> Result<Vec<u8>, DnsError> {
    let mut out = Vec::new();
    for (key, value) in txt {
        let len = key.len() + 1 + value.len();
        let key_ok = !key.is_empty() && key.bytes().all(|b| (0x20..=0x7E).contains(&b) && b != b'=');
        if !key_ok || len > 255 {
            return Err(DnsError::InvalidName);
        }
        out.push(len as u8);
        out.extend_from_slice(key.as_bytes());
        out.push(b'=');
        out.extend_from_slice(value.as_bytes());
    }
    if out.is_empty() {
        out.push(0); // RFC 6763 §6.1: a TXT record is never empty
    }
    Ok(out)
}

fn rr(owner: &[u8], rtype: u16, class: u16, ttl: u32, rdata: &[u8]) -> Result<Vec<u8>, DnsError> {
    let len = u16::try_from(rdata.len()).map_err(|_| DnsError::InvalidName)?;
    let mut out = owner.to_vec();
    out.extend_from_slice(&rtype.to_be_bytes());
    out.extend_from_slice(&class.to_be_bytes());
    out.extend_from_slice(&ttl.to_be_bytes());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(rdata);
    Ok(out)
}

fn wire_name(name: &str) -> Result<Vec<u8>, DnsError> {
    let mut out = Vec::new();
    encode_name(name, &mut out)?;
    Ok(out)
}

/// One response holding the service-type enumeration `PTR` (`meta`), the instance's
/// `PTR`/`SRV`/`TXT` (`instance`) and the records of the host (`host`), as asked.
fn encode_service_records(
    svc: &MdnsService<'_>,
    ip: [u8; 4],
    ttl: u32,
    meta: bool,
    instance: bool,
    host: HostAsked,
) -> Result<Vec<u8>, DnsError> {
    let service = wire_name(svc.service_type)?;
    let mut full = Vec::new();
    encode_service_instance_name(svc.instance_name, svc.service_type, &mut full)?;

    let mut msg = MdnsMessage::default();
    // PTR records are shared between responders, so they carry no cache-flush bit.
    if meta {
        msg.answers.push(rr(&wire_name(DNS_SD_META_QUERY)?, QTYPE_PTR, QCLASS_IN, ttl, &service)?);
    }
    let unique = QCLASS_IN | CACHE_FLUSH;
    if instance {
        msg.answers.push(rr(&service, QTYPE_PTR, QCLASS_IN, ttl, &full)?);
        let mut srv = vec![0, 0, 0, 0]; // priority, weight
        srv.extend_from_slice(&svc.port.to_be_bytes());
        srv.extend_from_slice(&wire_name(svc.hostname_local)?);
        msg.answers.push(rr(&full, QTYPE_SRV, unique, ttl, &srv)?);
        msg.answers.push(rr(&full, QTYPE_TXT, unique, ttl, &encode_txt(svc.txt)?)?);
    }
    msg.host(svc.hostname_local, ip, ttl, host)?;
    Ok(msg.encode())
}

/// The unsolicited announcement (RFC 6762 §8.3): `PTR`, `SRV`, `TXT` and `A`, with the host's `NSEC`.
pub fn encode_mdns_service_announce(svc: &MdnsService<'_>, ip: [u8; 4]) -> Result<Vec<u8>, DnsError> {
    encode_service_records(svc, ip, svc.ttl_secs, false, true, HostAsked { address: true, other: false })
}

/// The announcement with TTL 0, sent when the service goes away (RFC 6762 §10.1).
pub fn encode_mdns_service_goodbye(svc: &MdnsService<'_>, ip: [u8; 4]) -> Result<Vec<u8>, DnsError> {
    encode_service_records(svc, ip, 0, false, true, HostAsked { address: true, other: false })
}

/// All `(qname, qtype)` questions of an mDNS query, up to 32. A response or a
/// malformed packet yields none.
pub fn decode_mdns_queries(pkt: &[u8]) -> Vec<(String, u16)> {
    decode_mdns_questions(pkt).into_iter().map(|(name, qtype, _)| (name, qtype)).collect()
}

/// [`decode_mdns_queries`] with each question's class.
fn decode_mdns_questions(pkt: &[u8]) -> Vec<(String, u16, u16)> {
    let mut out = Vec::new();
    if pkt.len() < 12 || pkt[2] & 0x80 != 0 {
        return out;
    }
    let count = usize::from(u16::from_be_bytes([pkt[4], pkt[5]]));
    let mut pos = 12;
    for _ in 0..count.min(MAX_MDNS_QUESTIONS) {
        let Ok((name, next)) = decode_name(pkt, pos) else { return Vec::new() };
        let Some(&[t0, t1, c0, c1]) = pkt.get(next..next + 4) else { return Vec::new() };
        out.push((name, u16::from_be_bytes([t0, t1]), u16::from_be_bytes([c0, c1])));
        pos = next + 4;
    }
    out
}

/// The reply to an mDNS query about `svc`, or `None` when it asks about something else.
/// Send it to [`mdns_reply_to`].
pub fn answer_mdns_service_query(svc: &MdnsService<'_>, ip: [u8; 4], pkt: &[u8]) -> Option<Vec<u8>> {
    let service = svc.service_type.trim_end_matches('.').to_ascii_lowercase();
    let host = svc.hostname_local.trim_end_matches('.').to_ascii_lowercase();
    let full = format!("{}.{service}", svc.instance_name.to_ascii_lowercase());
    let queries = decode_mdns_queries(pkt);
    let mut asked = HostAsked::of(&host, &queries);
    let (mut meta, mut instance) = (false, false);
    for (name, qtype) in queries {
        let any = qtype == QTYPE_ANY;
        let ptr = any || qtype == QTYPE_PTR;
        meta |= ptr && name == DNS_SD_META_QUERY;
        instance |= ptr && name == service;
        instance |= (any || qtype == QTYPE_SRV || qtype == QTYPE_TXT) && name == full;
    }
    if !(meta || instance || asked.address || asked.other) {
        return None;
    }
    // The announcement already carries the address.
    asked.address |= instance;
    encode_service_records(svc, ip, svc.ttl_secs, meta, instance, asked).ok()
}

/// A service instance read back from a response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MdnsServiceRecord {
    pub instance: String,
    pub service_type: String,
    pub hostname: String,
    pub ip: Option<[u8; 4]>,
    pub port: u16,
    pub txt: Vec<(String, String)>,
    /// The `SRV` record's TTL; 0 is a goodbye.
    pub ttl_secs: u32,
}

/// The first service instance a response describes with both `PTR` and `SRV`.
pub fn parse_mdns_service_response(pkt: &[u8]) -> Option<MdnsServiceRecord> {
    if pkt.len() < 12 || pkt[2] & 0x80 == 0 {
        return None;
    }
    let word = |at: usize| usize::from(u16::from_be_bytes([pkt[at], pkt[at + 1]]));
    let mut pos = 12;
    for _ in 0..word(4) {
        pos = decode_name(pkt, pos).ok()?.1 + 4;
    }
    let mut rrs = Vec::new();
    for _ in 0..word(6) + word(8) + word(10) {
        let (rr, next) = read_rr(pkt, pos).ok()?;
        rrs.push(rr);
        pos = next;
    }
    let find = |rtype: u16, owner: &str| {
        rrs.iter().find(|rr| rr.rclass == QCLASS_IN && rr.rtype == rtype && rr.owner.eq_ignore_ascii_case(owner))
    };

    for ptr in rrs.iter().filter(|rr| rr.rclass == QCLASS_IN && rr.rtype == QTYPE_PTR) {
        let (full, _) = decode_name_keep_case(pkt, ptr.rdata_off).ok()?;
        let Some(srv) = find(QTYPE_SRV, &full).filter(|srv| srv.rdata_len > 6) else { continue };
        let port = word(srv.rdata_off + 4) as u16;
        let (hostname, _) = decode_name_keep_case(pkt, srv.rdata_off + 6).ok()?;
        let split = full.len().checked_sub(ptr.owner.len() + 1)?;
        let instance = full.get(..split)?.to_string();
        let ip = find(QTYPE_A, &hostname)
            .filter(|a| a.rdata_len == 4)
            .map(|a| pkt[a.rdata_off..a.rdata_off + 4].try_into().unwrap());
        let mut txt = Vec::new();
        if let Some(rr) = find(QTYPE_TXT, &full) {
            let mut data = &pkt[rr.rdata_off..rr.rdata_off + rr.rdata_len];
            while let Some((&len, rest)) = data.split_first() {
                let entry = rest.get(..usize::from(len))?;
                data = &rest[usize::from(len)..];
                if let Ok(entry) = core::str::from_utf8(entry) {
                    if !entry.is_empty() {
                        let (key, value) = entry.split_once('=').unwrap_or((entry, ""));
                        txt.push((key.to_string(), value.to_string()));
                    }
                }
            }
        }
        return Some(MdnsServiceRecord {
            instance,
            service_type: ptr.owner.clone(),
            hostname,
            ip,
            port,
            txt,
            ttl_secs: srv.ttl,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_udp_lookup_allows_other_queries_cache_hits_and_dhcp() {
        let lo = [127, 0, 0, 1];
        let resolver = DnsResolver::new(&[lo]);
        let stack = NetStack::new(crate::tcp::NetConfig::static_ipv4([1; 6], lo, [0; 6], lo), [7; 32]);
        let server = stack.open(2, 2, 17) as u32;
        assert_eq!(stack.bind(server, 0, DNS_PORT), 0);
        let reply = |ip: [u8; 4], before_send: &mut dyn FnMut()| {
            let mut buf = [0; 512];
            let mut from = (0, 0);
            let n = stack.recv(server, &mut buf, 0, &mut from);
            assert!(n > 12);
            let mut response = buf[..n as usize].to_vec();
            response[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
            response[7] = 1;
            response.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
            response.extend_from_slice(&ip);
            before_send();
            assert_eq!(stack.send(server, &response, Some(from)), response.len() as isize);
        };
        std::thread::scope(|scope| {
            let (started, waiting) = std::sync::mpsc::channel();
            let (release, resume) = std::sync::mpsc::channel();
            let (dns, net) = (&resolver, &stack);
            let slow = scope.spawn(move || dns.resolve_a_with_flush(net, "slow.test", 1, 1, || {
                reply(lo, &mut || {
                    started.send(()).unwrap();
                    resume.recv().unwrap();
                });
            }));
            waiting.recv().unwrap();
            assert!(resolver.state.try_lock().is_ok());
            let ip = [192, 0, 2, 1];
            let fast = resolver.resolve_a_with_flush(&stack, "fast.test", 2, 2, || reply(ip, &mut || {}));
            assert_eq!(fast, Ok(vec![ip]));
            assert_eq!(resolver.resolve_a_with_flush(&stack, "FAST.test.", 3, 3, || panic!("cache miss")), fast);
            resolver.set_servers(&[]);
            release.send(()).unwrap();
            assert_eq!(slow.join().unwrap(), Ok(vec![lo]));
            assert_eq!(resolver.resolve_a(&stack, "slow.test", 4, 4), Err(DnsError::NoServers));
        });
    }

    #[test]
    fn a_stray_reply_does_not_end_the_query_and_failures_say_whether_to_retry() {
        let lo = [127, 0, 0, 1];
        let resolver = DnsResolver::new(&[lo]);
        let stack = NetStack::new(crate::tcp::NetConfig::static_ipv4([1; 6], lo, [0; 6], lo), [7; 32]);
        let server = stack.open(2, 2, 17) as u32;
        assert_eq!(stack.bind(server, 0, DNS_PORT), 0);
        let mut asked = 0;
        let ip = [192, 0, 2, 9];
        // Header flags, answers: NOERROR with an address, SERVFAIL, NXDOMAIN.
        let mut lookup = |name: &str, flags: u16, answers: u8| resolver.resolve_a_with_flush(&stack, name, 1, 9, || {
            asked += 1;
            let mut buf = [0; 512];
            let mut from = (0, 0);
            let n = stack.recv(server, &mut buf, 0, &mut from) as usize;
            let mut reply = buf[..n].to_vec();
            reply[2..4].copy_from_slice(&flags.to_be_bytes());
            reply[7] = answers;
            if answers == 1 {
                reply.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
                reply.extend_from_slice(&ip);
            }
            let mut stray = reply.clone();
            stray[0] ^= 0x55;
            for packet in [&stray, &reply] { stack.send(server, packet, Some(from)); }
        });
        assert_eq!(lookup("cdn.test", 0x8180, 1), Ok(vec![ip]));
        assert_eq!(lookup("busy.test", 0x8182, 0).map_err(DnsError::resolve_code), Err(-EAGAIN));
        assert_eq!(lookup("gone.test", 0x8183, 0).map_err(DnsError::resolve_code), Err(0));
        assert_eq!(asked, 1 + 3 + 1, "only a server failure is asked again");
        assert_eq!(DnsError::Timeout.resolve_code(), -EAGAIN);
    }

    /// A server that tells of an alias only some of the way: `zone` maps a name asked for to the
    /// names that lead on from it, one after the other, and maybe an address at the end.
    /// Answers one lookup of `host`, with the names the server was asked for.
    fn lookup_aliases(host: &str, zone: impl Fn(&str) -> Vec<Result<[u8; 4], String>>) -> (Result<Vec<[u8; 4]>, DnsError>, Vec<String>) {
        let lo = [127, 0, 0, 1];
        let resolver = DnsResolver::new(&[lo]);
        let stack = NetStack::new(crate::tcp::NetConfig::static_ipv4([1; 6], lo, [0; 6], lo), [7; 32]);
        let server = stack.open(2, 2, 17) as u32;
        assert_eq!(stack.bind(server, 0, DNS_PORT), 0);
        let mut asked = Vec::new();
        let result = resolver.resolve_a_with_flush(&stack, host, 1, 0xffff, || {
            let mut buf = [0; 512];
            let mut from = (0, 0);
            let n = stack.recv(server, &mut buf, 0, &mut from) as usize;
            let name = decode_name(&buf[..n], 12).unwrap().0;
            let records = zone(&name);
            asked.push(name);
            let mut reply = buf[..n].to_vec();
            reply[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
            reply[7] = records.len() as u8;
            let mut owner = vec![0xc0, 12];
            for record in records {
                let (rtype, rdata) = match record {
                    Ok(ip) => (QTYPE_A, ip.to_vec()),
                    Err(alias) => (QTYPE_CNAME, wire_name(&alias).unwrap()),
                };
                reply.extend(super::rr(&owner, rtype, QCLASS_IN, 60, &rdata).unwrap());
                owner = rdata;
            }
            stack.send(server, &reply, Some(from));
        });
        // The whole lookup is cached under the name asked for, whether or not it has an address.
        assert_eq!(resolver.resolve_a_with_flush(&stack, host, 2, 2, || panic!("cache miss")), result);
        (result, asked)
    }

    #[test]
    fn an_alias_without_its_address_is_asked_for_next() {
        let ip = [192, 0, 2, 7];
        let zone = |name: &str| match name {
            "video.test" => vec![Err("Edge.CDN.test".to_string())],
            "edge.cdn.test" => vec![Err("node.cdn.test".to_string())],
            _ => vec![Ok(ip)],
        };
        let (result, asked) = lookup_aliases("video.test", zone);
        assert_eq!((result, asked.join(" ").as_str()), (Ok(vec![ip]), "video.test edge.cdn.test node.cdn.test"));

        // `n0 -> n1 -> ...`: eight links lead to an address, a ninth is not followed, in however
        // many answers they come.
        for per_answer in [1, 3, 8, 9] {
            let chain = |links: usize| lookup_aliases("n0", move |name| {
                let i: usize = name[1..].parse().unwrap();
                if i == links { return vec![Ok(ip)]; }
                (i + 1..=links).take(per_answer).map(|next| Err(format!("n{next}"))).collect()
            });
            let (result, asked) = chain(8);
            assert_eq!((result, asked.len()), (Ok(vec![ip]), 8usize.div_ceil(per_answer) + 1), "{per_answer} an answer");
            let (result, asked) = chain(9);
            assert_eq!((result, asked.len()), (Err(DnsError::NxDomain), 9usize.div_ceil(per_answer)), "{per_answer} an answer");
        }
    }

    #[test]
    fn an_alias_loop_ends_without_an_address() {
        let (result, asked) = lookup_aliases("a.test", |name| vec![Err(if name == "a.test" { "b.test" } else { "A.test" }.into())]);
        assert_eq!((result, asked.join(" ").as_str()), (Err(DnsError::NxDomain), "a.test b.test"));
        let (result, asked) = lookup_aliases("self.test", |name| vec![Err(name.into())]);
        assert_eq!((result, asked.len()), (Err(DnsError::NxDomain), 1));
        // Back to a name that was only passed through in the first answer, never asked for.
        let (result, asked) = lookup_aliases("a.test", |name| match name {
            "a.test" => vec![Err("b.test".into()), Err("c.test".into())],
            _ => vec![Err("b.test".into())],
        });
        assert_eq!((result, asked.join(" ").as_str()), (Err(DnsError::NxDomain), "a.test c.test"));
    }

    #[test]
    fn a_dns_server_cannot_name_a_host_of_the_local_link() {
        let ip = [192, 0, 2, 8];
        for records in [
            vec![Err("printer.local".to_string())],
            vec![Err("PRINTER.Local".to_string()), Ok(ip)],
            vec![Err("edge.test".to_string()), Err("local".to_string())],
        ] {
            let (result, asked) = lookup_aliases("cdn.test", |_| records.clone());
            assert_eq!((result, asked.len()), (Err(DnsError::NxDomain), 1), "{records:?}");
        }
        let (result, _) = lookup_aliases("cdn.test", |name| vec![if name == "cdn.test" { Err("my-local".into()) } else { Ok(ip) }]);
        assert_eq!(result, Ok(vec![ip]));
        // One host of the link may name another, or a DNS name, but there is no way back.
        let mut chain = AliasChain::new("nas.local");
        for alias in ["disk.local", "disk.test"] { chain.follow(alias.into()).unwrap(); }
        assert_eq!(chain.follow("printer.local".into()), Err(DnsError::NxDomain));
    }

    #[test]
    fn an_alias_fills_its_record() {
        let decode = |rdata: &[u8], rest: &[u8]| {
            let mut pkt = encode_query(7, "www.cdn.test", QTYPE_A, true, false).unwrap();
            pkt[2..4].copy_from_slice(&0x8180u16.to_be_bytes());
            pkt[7] = 1;
            pkt.extend(super::rr(&[0xc0, 12], QTYPE_CNAME, QCLASS_IN, 60, rdata).unwrap());
            pkt.extend_from_slice(rest);
            decode_response(&pkt, 7, "www.cdn.test").map(|answer| (answer.ips.len(), answer.cname))
        };
        // Offset 16 is the question's `cdn.test`; the pointer counts from the packet's start.
        let alias = Ok((0, Some("edge.cdn.test".to_string())));
        assert_eq!(decode(b"\x04edge\xc0\x10", b""), alias);
        assert_eq!(decode(b"\x04edge\x03cdn\x04test\0", b""), alias);
        assert_eq!(decode(b"\xc0\x10", b""), Ok((0, Some("cdn.test".to_string()))));
        let malformed = Err(DnsError::MalformedPacket);
        assert_eq!(decode(b"\x04edge\xc0\x10\0", b""), malformed, "bytes behind the name");
        assert_eq!(decode(b"\x04edge", b"\xc0\x10"), malformed, "a name longer than its record");
        assert_eq!(decode(b"", b"\xc0\x10"), malformed, "no name");
    }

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
        assert_eq!(decode_mdns_queries(&mdns_q), [("makepad.local".to_string(), QTYPE_A)]);
        let mdns_r = encode_mdns_a_response("makepad.local", [192, 0, 2, 77], 120).unwrap();
        assert_eq!(&mdns_r[0..4], &[0x00, 0x00, 0x84, 0x00]); // id=0, QR=1, AA=1
        let mdns_ans = decode_response(&mdns_r, 0, "makepad.local").unwrap();
        assert_eq!(mdns_ans.ips, vec![[192, 0, 2, 77]]);
        assert_eq!(mdns_ans.ttl_secs, 120);
    }

    fn query(questions: &[(&[u8], u16)]) -> Vec<u8> {
        let mut pkt = vec![0, 0, 0, 0];
        pkt.extend_from_slice(&(questions.len() as u16).to_be_bytes());
        pkt.extend_from_slice(&[0; 6]);
        for (name, qtype) in questions {
            pkt.extend_from_slice(name);
            pkt.extend_from_slice(&qtype.to_be_bytes());
            pkt.extend_from_slice(&[0x80, 1]); // QU, IN
        }
        pkt
    }

    /// An asker that also wants `AAAA` or `HTTPS` is told at once that there is none.
    #[test]
    fn a_host_says_which_records_it_does_not_have() {
        let ip = [192, 0, 2, 77];
        let host: &[u8] = b"\x05scope\x05local\0";
        let a = [host, &[0, 1, 0x80, 1, 0, 0, 0, 120, 0, 4], &ip].concat();
        let nsec = [host, &[0, 47, 0x80, 1, 0, 0, 0, 120, 0, 16], host, &[0, 1, 0x40]].concat();
        let reply = |answers: u8, additional: u8, records: &[&[u8]]| {
            Some([&[0, 0, 0x84, 0, 0, 0, 0, answers, 0, 0, 0, additional][..], &records.concat()].concat())
        };
        let svc = MdnsService {
            instance_name: "Scope", service_type: "_http._tcp.local", hostname_local: "scope.local", port: 80, txt: &[], ttl_secs: 120,
        };
        let ask = |types: &[u16]| {
            let pkt = query(&types.iter().map(|&qtype| (host, qtype)).collect::<Vec<_>>());
            let alone = answer_mdns_host_query("scope.local", ip, 120, &pkt);
            assert_eq!(answer_mdns_service_query(&svc, ip, &pkt), alone);
            alone
        };
        for qtype in [QTYPE_A, QTYPE_ANY] {
            assert_eq!(ask(&[qtype]), reply(1, 1, &[&a, &nsec]));
        }
        assert_eq!(ask(&[QTYPE_A]), encode_mdns_a_response("scope.local", ip, 120).ok());
        for qtype in [QTYPE_AAAA, QTYPE_HTTPS, QTYPE_SVCB, QTYPE_SRV] {
            assert_eq!(ask(&[qtype]), reply(1, 1, &[&nsec, &a]), "type {qtype}");
            assert_eq!(ask(&[QTYPE_A, qtype]), reply(2, 0, &[&a, &nsec]), "type {qtype}");
        }
        assert_eq!(answer_mdns_host_query("makepad.local", ip, 120, &query(&[(host, QTYPE_AAAA)])), None);
        assert_eq!(decode_response(&ask(&[QTYPE_A, QTYPE_AAAA]).unwrap(), 0, "scope.local").unwrap().ips, [ip]);
    }

    #[test]
    fn mdns_answers_go_to_the_asker_or_to_the_group() {
        let (asker, group) = ([192, 0, 2, 5], (MDNS_ADDR, MDNS_PORT));
        let ask = |qu| encode_query(0, "scope.local", QTYPE_A, false, qu).unwrap();
        assert_eq!(mdns_reply_to(&ask(true), (asker, MDNS_PORT)), (asker, MDNS_PORT));
        assert_eq!(mdns_reply_to(&ask(false), (asker, MDNS_PORT)), group);
        for qu in [true, false] {
            assert_eq!(mdns_reply_to(&ask(qu), (asker, 50_000)), (asker, 50_000));
        }
        // One question for the whole group is answered to it.
        let mut mixed = [ask(true), ask(false)[12..].to_vec()].concat();
        mixed[5] = 2;
        assert_eq!(decode_mdns_queries(&mixed).len(), 2);
        assert_eq!(mdns_reply_to(&mixed, (asker, MDNS_PORT)), group);
    }

    #[test]
    fn dns_sd_announce_answers_and_round_trip() {
        assert_eq!(device_local_hostname("makepad-scope", [0, 1, 2, 3, 0xA4, 0xF2]), "makepad-scope-a4f2.local");
        assert_eq!(device_local_hostname(" My_Scope! ", [0; 6]), "my-scope-0000.local");
        assert_eq!(local_hostname("Test_Node.lan\n").as_deref(), Some("test-node.local"));
        assert_eq!((local_hostname(" \n"), local_hostname("-.x")), (None, None));
        assert_eq!(device_local_hostname("", [0; 6]), "makepad-0000.local");
        assert_eq!(device_local_hostname(&"a".repeat(80), [0; 6]).find('.'), Some(63));

        let svc = MdnsService {
            instance_name: "Scope A4F2",
            service_type: "_makepad-scope._tcp.local",
            hostname_local: "makepad-scope-a4f2.local",
            port: 5560,
            txt: &[("v", "1")],
            ttl_secs: 120,
        };
        let ip = [192, 0, 2, 77];
        let announce = encode_mdns_service_announce(&svc, ip).unwrap();
        // `libs/device_pair` parses these same bytes: the two sides of the wire.
        let service: &[u8] = b"\x0e_makepad-scope\x04_tcp\x05local\0";
        let full: &[u8] = b"\x0aScope A4F2\x0e_makepad-scope\x04_tcp\x05local\0";
        let host: &[u8] = b"\x12makepad-scope-a4f2\x05local\0";
        let expected = [
            &[0, 0, 0x84, 0, 0, 0, 0, 4, 0, 0, 0, 1][..],
            service, &[0, 12, 0, 1, 0, 0, 0, 120, 0, 38], full,
            full, &[0, 33, 0x80, 1, 0, 0, 0, 120, 0, 32, 0, 0, 0, 0, 0x15, 0xB8], host,
            full, &[0, 16, 0x80, 1, 0, 0, 0, 120, 0, 4], b"\x03v=1",
            host, &[0, 1, 0x80, 1, 0, 0, 0, 120, 0, 4, 192, 0, 2, 77],
            host, &[0, 47, 0x80, 1, 0, 0, 0, 120, 0, 29], host, &[0, 1, 0x40],
        ]
        .concat();
        assert_eq!(announce, expected);

        let record = parse_mdns_service_response(&announce).unwrap();
        assert_eq!(record.instance, "Scope A4F2");
        assert_eq!(record.service_type, svc.service_type);
        assert_eq!(record.hostname, svc.hostname_local);
        assert_eq!((record.ip, record.port, record.ttl_secs), (Some(ip), 5560, 120));
        assert_eq!(record.txt, vec![("v".to_string(), "1".to_string())]);
        let goodbye = encode_mdns_service_goodbye(&svc, ip).unwrap();
        assert_eq!(goodbye.len(), announce.len());
        assert_eq!(parse_mdns_service_response(&goodbye).unwrap().ttl_secs, 0);
        for cut in 0..announce.len() {
            assert_eq!(parse_mdns_service_response(&announce[..cut]), None);
        }

        // Questions: every one is decoded, and only ours are answered.
        let meta: &[u8] = b"\x09_services\x07_dns-sd\x04_udp\x05local\0";
        let other: &[u8] = b"\x05other\x05local\0";
        let two = query(&[(other, QTYPE_A), (service, QTYPE_PTR)]);
        assert_eq!(decode_mdns_queries(&two).len(), 2);
        assert_eq!(decode_mdns_queries(&announce), vec![]);
        assert_eq!(decode_mdns_queries(&query(&[(other, QTYPE_A); 40])).len(), 32);
        assert_eq!(answer_mdns_service_query(&svc, ip, &two), Some(announce.clone()));
        for (name, qtype) in [(full, QTYPE_SRV), (full, QTYPE_TXT), (service, QTYPE_ANY)] {
            assert_eq!(answer_mdns_service_query(&svc, ip, &query(&[(name, qtype)])), Some(announce.clone()));
        }
        assert_eq!(
            answer_mdns_service_query(&svc, ip, &query(&[(host, QTYPE_A)])),
            Some(encode_mdns_a_response(svc.hostname_local, ip, 120).unwrap())
        );
        let listed = answer_mdns_service_query(&svc, ip, &query(&[(meta, QTYPE_PTR)])).unwrap();
        assert_eq!(&listed[6..8], &[0, 1]);
        assert_eq!(listed[12..], [meta, &[0, 12, 0, 1, 0, 0, 0, 120, 0, 27], service].concat());
        let both = answer_mdns_service_query(&svc, ip, &query(&[(meta, QTYPE_PTR), (service, QTYPE_PTR)])).unwrap();
        assert_eq!(&both[6..8], &[0, 5]);
        assert_eq!(parse_mdns_service_response(&both).unwrap().instance, "Scope A4F2");
        assert_eq!(answer_mdns_service_query(&svc, ip, &query(&[(other, QTYPE_ANY), (service, QTYPE_A)])), None);

        // Non-ASCII instance names survive; empty TXT is one zero byte.
        let accented = MdnsService { instance_name: "Café. Scope", txt: &[], ..svc };
        let pkt = encode_mdns_service_announce(&accented, ip).unwrap();
        let record = parse_mdns_service_response(&pkt).unwrap();
        assert_eq!((record.instance.as_str(), record.txt.len()), ("Café. Scope", 0));
        assert!(pkt.windows(3).any(|w| w == [0, 1, 0]));

        let long = "x".repeat(64);
        for bad in ["", "a\0b", "a\nb", long.as_str()] {
            let bad = MdnsService { instance_name: bad, ..svc };
            assert_eq!(encode_mdns_service_announce(&bad, ip), Err(DnsError::InvalidName));
        }
        let bad = MdnsService { txt: &[("a=b", "1")], ..svc };
        assert_eq!(encode_mdns_service_announce(&bad, ip), Err(DnsError::InvalidName));
        // Ordinary host names stay strict.
        assert_eq!(encode_query(0, "a b.local", QTYPE_A, false, false), Err(DnsError::InvalidName));
    }
}
