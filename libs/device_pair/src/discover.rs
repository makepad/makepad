//! Finds DNS-SD service instances on the local link (RFC 6762 / 6763).

use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;

const MDNS: (Ipv4Addr, u16) = (Ipv4Addr::new(224, 0, 0, 251), 5353);
const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_TXT: u16 = 16;
const TYPE_SRV: u16 = 33;
/// The most records one browse holds; a flooded link stops adding instead of growing.
const MAX_RECORDS: usize = 4096;
const MAX_NAME_BYTES: usize = 255;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredService {
    /// The instance's own label: `"Makepad Scope A4F2"`.
    pub instance: String,
    pub service_type: String,
    pub host: String,
    pub ip: Option<Ipv4Addr>,
    pub port: u16,
    pub txt: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Data {
    Ptr(String),
    Srv { port: u16, host: String },
    Txt(Vec<(String, String)>),
    A(Ipv4Addr),
}

#[derive(Clone, Debug)]
struct Record {
    owner: String,
    data: Data,
    ttl: u32,
}

fn word(pkt: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*pkt.get(at)?, *pkt.get(at + 1)?]))
}

/// The name at `pos` and the offset after it. Names with control characters are
/// refused: they end up in terminals and logs.
fn name(pkt: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    let (mut end, mut jumps) = (None, 0);
    loop {
        let len = usize::from(*pkt.get(pos)?);
        match len & 0xC0 {
            0x00 if len == 0 => return Some((out, end.unwrap_or(pos + 1))),
            0x00 => {
                let label = std::str::from_utf8(pkt.get(pos + 1..pos + 1 + len)?).ok()?;
                if label.chars().any(char::is_control) || out.len() + len >= MAX_NAME_BYTES {
                    return None;
                }
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(label);
                pos += 1 + len;
            }
            0xC0 => {
                jumps += 1;
                if jumps > 16 {
                    return None;
                }
                end.get_or_insert(pos + 2);
                pos = usize::from(word(pkt, pos)? & 0x3FFF);
            }
            _ => return None,
        }
    }
}

fn txt(mut data: &[u8]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    while let Some((&len, rest)) = data.split_first() {
        let Some(entry) = rest.get(..usize::from(len)) else { break };
        data = &rest[usize::from(len)..];
        let Ok(entry) = std::str::from_utf8(entry) else { continue };
        if entry.is_empty() || entry.chars().any(char::is_control) {
            continue;
        }
        let (key, value) = entry.split_once('=').unwrap_or((entry, ""));
        // RFC 6763 §6.4: the first of a repeated key counts.
        if !out.iter().any(|(k, _)| k.eq_ignore_ascii_case(key)) {
            out.push((key.to_string(), value.to_string()));
        }
    }
    out
}

/// The records of a response; `None` for a query or a malformed packet.
fn records(pkt: &[u8]) -> Option<Vec<Record>> {
    if pkt.len() < 12 || pkt[2] & 0x80 == 0 {
        return None;
    }
    let mut pos = 12;
    // A unicast reply to us may repeat the question.
    for _ in 0..word(pkt, 4)? {
        pos = name(pkt, pos)?.1 + 4;
    }
    let count = usize::from(word(pkt, 6)?) + usize::from(word(pkt, 8)?) + usize::from(word(pkt, 10)?);
    let mut out = Vec::new();
    for _ in 0..count {
        let (owner, at) = name(pkt, pos)?;
        let kind = word(pkt, at)?;
        let class = word(pkt, at + 2)? & 0x7FFF;
        let ttl = u32::from(word(pkt, at + 4)?) << 16 | u32::from(word(pkt, at + 6)?);
        let len = usize::from(word(pkt, at + 8)?);
        let start = at + 10;
        let rdata = pkt.get(start..start + len)?;
        pos = start + len;
        if class != 1 {
            continue;
        }
        let data = match kind {
            TYPE_PTR => Data::Ptr(name(pkt, start)?.0),
            TYPE_SRV if len > 6 => Data::Srv { port: word(pkt, start + 4)?, host: name(pkt, start + 6)?.0 },
            TYPE_TXT => Data::Txt(txt(rdata)),
            TYPE_A if len == 4 => Data::A(Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3])),
            _ => continue,
        };
        out.push(Record { owner, data, ttl });
    }
    Some(out)
}

/// Adds `new` to what a browse has heard: a later record replaces an earlier one, and
/// TTL 0 (a goodbye) removes it. `PTR` records are a set, one per target.
fn ingest(heard: &mut Vec<Record>, new: Vec<Record>) {
    for record in new {
        heard.retain(|old| {
            let same_slot = old.owner.eq_ignore_ascii_case(&record.owner)
                && match (&old.data, &record.data) {
                    (Data::Ptr(a), Data::Ptr(b)) => a.eq_ignore_ascii_case(b),
                    (a, b) => std::mem::discriminant(a) == std::mem::discriminant(b),
                };
            !same_slot
        });
        if record.ttl != 0 && heard.len() < MAX_RECORDS {
            heard.push(record);
        }
    }
}

/// The instances that have both a `PTR` and an `SRV` record.
fn assemble(heard: &[Record]) -> Vec<DiscoveredService> {
    let of = |owner: &str| {
        let owner = owner.to_string();
        heard.iter().filter(move |r| r.owner.eq_ignore_ascii_case(&owner)).map(|r| &r.data)
    };
    let mut out = Vec::new();
    for record in heard {
        let Data::Ptr(full) = &record.data else { continue };
        // `<instance>.<service type>`
        let Some(split) = full.len().checked_sub(record.owner.len() + 1) else { continue };
        let (Some(instance), Some(suffix)) = (full.get(..split), full.get(split..)) else { continue };
        if instance.is_empty() || !suffix.strip_prefix('.').is_some_and(|s| s.eq_ignore_ascii_case(&record.owner)) {
            continue;
        }
        let Some((port, host)) = of(full).find_map(|d| match d {
            Data::Srv { port, host } => Some((*port, host.clone())),
            _ => None,
        }) else {
            continue;
        };
        let ip = of(&host).find_map(|d| match d {
            Data::A(ip) => Some(*ip),
            _ => None,
        });
        let txt = of(full).find_map(|d| match d {
            Data::Txt(txt) => Some(txt.clone()),
            _ => None,
        });
        out.push(DiscoveredService {
            instance: instance.to_string(),
            service_type: record.owner.clone(),
            host,
            ip,
            port,
            txt: txt.unwrap_or_default(),
        });
    }
    out
}

/// The service instances one response packet describes.
pub fn parse_mdns_discovery_packet(pkt: &[u8]) -> Vec<DiscoveredService> {
    let mut heard = Vec::new();
    ingest(&mut heard, records(pkt).unwrap_or_default());
    assemble(&heard)
}

/// A `PTR` question for `service_type` asking for a unicast reply.
fn ptr_query(service_type: &str) -> Option<Vec<u8>> {
    let mut pkt = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in service_type.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 || !label.is_ascii() {
            return None;
        }
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.extend_from_slice(&[0, 0, TYPE_PTR as u8, 0x80, 1]); // root, PTR, QU | IN
    (pkt.len() <= 12 + MAX_NAME_BYTES + 4).then_some(pkt)
}

/// Asks the local link for `service_type` (`"_makepad-scope._tcp.local"`) and returns
/// what answered within `timeout`. Blocks, so call it off the UI thread. Returns nothing,
/// without touching the network, when this process may not use the local network
/// ([`makepad_network::lan::allowed`]; `MAKEPAD_LAN=0`).
// The socket deadline needs the std clock; the module is not built for wasm.
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub fn browse_services(service_type: &str, timeout: Duration) -> io::Result<Vec<DiscoveredService>> {
    let query = ptr_query(service_type)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a service type"))?;
    if !makepad_network::lan::allowed() {
        return Ok(Vec::new());
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_multicast_ttl_v4(255)?;
    socket.send_to(&query, MDNS)?;

    let started = std::time::Instant::now();
    let mut resent = false;
    let mut heard = Vec::new();
    let mut buf = [0u8; 9000];
    loop {
        let elapsed = started.elapsed();
        let Some(left) = timeout.checked_sub(elapsed).filter(|left| !left.is_zero()) else { break };
        if !resent && elapsed >= timeout / 2 {
            resent = true;
            socket.send_to(&query, MDNS)?;
        }
        let wait = left.min(Duration::from_millis(100)).max(Duration::from_millis(1));
        socket.set_read_timeout(Some(wait))?;
        match socket.recv_from(&mut buf) {
            // RFC 6762 §6: a response that is not from port 5353 is ignored.
            Ok((len, SocketAddr::V4(from))) if from.port() == MDNS.1 => {
                ingest(&mut heard, records(&buf[..len]).unwrap_or_default());
            }
            Ok(_) => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted | io::ErrorKind::ConnectionReset) => {}
            Err(e) => return Err(e),
        }
    }
    let wanted = service_type.trim_end_matches('.');
    let mut found = assemble(&heard);
    found.retain(|service| service.service_type.eq_ignore_ascii_case(wanted));
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes `makepad_os_net::dns::encode_mdns_service_announce` produces, as that
    /// crate's test pins them.
    fn announcement(ttl: u8) -> Vec<u8> {
        let service: &[u8] = b"\x0e_makepad-scope\x04_tcp\x05local\0";
        let full: &[u8] = b"\x0aScope A4F2\x0e_makepad-scope\x04_tcp\x05local\0";
        let host: &[u8] = b"\x12makepad-scope-a4f2\x05local\0";
        [
            &[0, 0, 0x84, 0, 0, 0, 0, 4, 0, 0, 0, 1][..],
            service, &[0, 12, 0, 1, 0, 0, 0, ttl, 0, 38], full,
            full, &[0, 33, 0x80, 1, 0, 0, 0, ttl, 0, 32, 0, 0, 0, 0, 0x15, 0xB8], host,
            full, &[0, 16, 0x80, 1, 0, 0, 0, ttl, 0, 4], b"\x03v=1",
            host, &[0, 1, 0x80, 1, 0, 0, 0, ttl, 0, 4, 192, 0, 2, 77],
            host, &[0, 47, 0x80, 1, 0, 0, 0, ttl, 0, 29], host, &[0, 1, 0x40],
        ]
        .concat()
    }

    fn expected() -> DiscoveredService {
        DiscoveredService {
            instance: "Scope A4F2".to_string(),
            service_type: "_makepad-scope._tcp.local".to_string(),
            host: "makepad-scope-a4f2.local".to_string(),
            ip: Some(Ipv4Addr::new(192, 0, 2, 77)),
            port: 5560,
            txt: vec![("v".to_string(), "1".to_string())],
        }
    }

    #[test]
    fn parses_the_device_announcement() {
        let packet = announcement(120);
        assert_eq!(parse_mdns_discovery_packet(&packet), vec![expected()]);
        assert_eq!(parse_mdns_discovery_packet(&announcement(0)), vec![]);
        for cut in 0..packet.len() {
            assert_eq!(parse_mdns_discovery_packet(&packet[..cut]), vec![]);
        }
        let mut hostile = packet.clone();
        let at = hostile.windows(5).position(|w| w == b"Scope").unwrap();
        hostile[at] = 0x1B; // a terminal escape in the instance name
        assert_eq!(parse_mdns_discovery_packet(&hostile), vec![]);
    }

    #[test]
    fn compressed_split_replies_and_goodbyes() {
        // A legacy unicast reply: the question repeated, names compressed, records
        // spread over two packets.
        let mut ptr = vec![0, 0, 0x84, 0, 0, 1, 0, 1, 0, 0, 0, 0];
        ptr.extend_from_slice(b"\x04_svc\x04_tcp\x05local\0\0\x0c\0\x01");
        ptr.extend_from_slice(&[0xC0, 12, 0, 12, 0, 1, 0, 0, 0, 10, 0, 6, 3, b'B', b'o', b'x', 0xC0, 12]);
        let mut srv = vec![0, 0, 0x84, 0, 0, 0, 0, 0, 0, 0, 0, 1]; // in the additionals
        srv.extend_from_slice(b"\x03box\x04_svc\x04_tcp\x05local\0\0\x21\x80\x01\0\0\0\x0a\0\x0c\0\0\0\0\0\x50\x03box\xC0\x1a");

        let mut heard = Vec::new();
        ingest(&mut heard, records(&ptr).unwrap());
        assert_eq!(assemble(&heard), vec![]);
        ingest(&mut heard, records(&srv).unwrap());
        ingest(&mut heard, records(&srv).unwrap());
        let found = assemble(&heard);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].instance.as_str(), found[0].host.as_str()), ("Box", "box.local"));
        assert_eq!((found[0].port, found[0].ip), (80, None));

        let ttl_low_byte = ptr.len() - 9;
        ptr[ttl_low_byte] = 0;
        ingest(&mut heard, records(&ptr).unwrap());
        assert_eq!(assemble(&heard), vec![]);
        assert!(name(&[0xC0, 0], 0).is_none(), "a pointer loop ends");
    }

    #[test]
    fn browsing_needs_permission_and_a_service_type() {
        assert_eq!(&ptr_query("_svc._tcp.local.").unwrap()[12..], b"\x04_svc\x04_tcp\x05local\0\0\x0c\x80\x01");
        assert!(browse_services("", Duration::ZERO).is_err());
        // The only test that reads the LAN rule, which is read once per process.
        std::env::set_var("MAKEPAD_LAN", "0");
        assert_eq!(browse_services("_svc._tcp.local", Duration::from_secs(1)).unwrap(), vec![]);
    }
}
