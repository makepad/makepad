//! DNS-SD printer browsing. Packet processing is independent of the multicast socket.
use makepad_core_util::{netif, udp::bind_reuse_udp};
use makepad_network::lan;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket},
    time::{Duration, Instant},
};

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const PORT: u16 = 5353;
const SERVICES: [&str; 4] = [
    "_ipps._tcp.local", "_ipp._tcp.local",
    "_universal._sub._ipps._tcp.local", "_universal._sub._ipp._tcp.local",
];
const A: u16 = 1;
const PTR: u16 = 12;
const TXT: u16 = 16;
const AAAA: u16 = 28;
const SRV: u16 = 33;

/// Labels are kept separate because a printer's display name may contain dots.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Name(pub Vec<String>);

impl From<&str> for Name {
    fn from(name: &str) -> Self {
        Self(name.trim_end_matches('.').split('.').map(str::to_owned).collect())
    }
}

impl Name {
    fn lower(&self) -> Self {
        Self(self.0.iter().map(|s| s.to_ascii_lowercase()).collect())
    }

    fn is_instance(&self) -> bool {
        let [_, service, proto, domain] = self.0.as_slice() else { return false };
        matches!(service.as_str(), "_ipp" | "_ipps") && proto == "_tcp" && domain == "local"
    }

    fn points_to(&self, instance: &Name) -> bool {
        let service = match self.0.as_slice() {
            [prefix, sub, base @ ..] if prefix == "_universal" && sub == "_sub" => base,
            base => base,
        };
        instance.is_instance() && service == &instance.0[1..]
    }

    fn encode(&self, out: &mut Vec<u8>) -> Option<()> {
        let start = out.len();
        for label in &self.0 {
            if !(1..=63).contains(&label.len()) { return None }
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
        out.push(0);
        (out.len() - start <= 255).then_some(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Data {
    Ptr(Name),
    Srv { priority: u16, weight: u16, port: u16, target: Name },
    Txt(Vec<Vec<u8>>),
    Address(IpAddr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub owner: Name,
    pub data: Data,
    pub ttl: u32,
    pub cache_flush: bool,
}

fn take<'a>(packet: &'a [u8], at: &mut usize, count: usize) -> Option<&'a [u8]> {
    let end = at.checked_add(count)?;
    let bytes = packet.get(*at..end)?;
    *at = end;
    Some(bytes)
}

fn word(packet: &[u8], at: &mut usize) -> Option<u16> {
    Some(u16::from_be_bytes(take(packet, at, 2)?.try_into().ok()?))
}

fn name(packet: &[u8], at: &mut usize) -> Option<Name> {
    let mut pos = *at;
    let mut boundary = *at;
    let mut limit = packet.len();
    let mut jumps = 0;
    let mut wire_len = 1;
    let mut labels = Vec::new();
    loop {
        let len = take(&packet[..limit], &mut pos, 1)?[0] as usize;
        match len {
            0 => {
                if jumps == 0 { *at = pos }
                return Some(Name(labels));
            }
            1..=63 => {
                wire_len += 1 + len;
                if wire_len > 255 { return None }
                let bytes = take(&packet[..limit], &mut pos, len)?;
                labels.push(std::str::from_utf8(bytes).ok()?.to_owned());
            }
            192..=255 => {
                let ptr = ((len & 63) << 8) | take(&packet[..limit], &mut pos, 1)?[0] as usize;
                if ptr < 12 || ptr >= boundary || jumps == 16 { return None }
                if jumps == 0 { *at = pos }
                // Referenced labels must end before this segment. Each jump shrinks the slice.
                limit = boundary;
                boundary = ptr;
                pos = ptr;
                jumps += 1;
            }
            _ => return None,
        }
    }
}

/// Parse the complete response before changing any cached data.
pub fn decode_response(packet: &[u8]) -> Option<Vec<Record>> {
    let mut at = 2;
    if word(packet, &mut at)? & 0xf80f != 0x8000 { return None }
    let questions = word(packet, &mut at)?;
    let answers = word(packet, &mut at)? as usize;
    let authority = word(packet, &mut at)? as usize;
    let additional = word(packet, &mut at)? as usize;
    for _ in 0..questions {
        name(packet, &mut at)?;
        take(packet, &mut at, 4)?;
    }
    let mut records = Vec::new();
    for index in 0..answers + authority + additional {
        let owner = name(packet, &mut at)?;
        let kind = word(packet, &mut at)?;
        let class = word(packet, &mut at)?;
        let ttl = u32::from_be_bytes(take(packet, &mut at, 4)?.try_into().ok()?);
        let len = word(packet, &mut at)? as usize;
        let mut start = at;
        let bytes = take(packet, &mut at, len)?;
        if class & 0x7fff != 1 || (answers..answers + authority).contains(&index) { continue }
        let data = match kind {
            PTR => Data::Ptr(name(&packet[..at], &mut start)?),
            SRV => {
                let data = &packet[..at];
                Data::Srv {
                    priority: word(data, &mut start)?,
                    weight: word(data, &mut start)?,
                    port: word(data, &mut start)?,
                    target: name(data, &mut start)?,
                }
            }
            TXT => {
                let mut fields = Vec::new();
                while start < at {
                    let len = take(packet, &mut start, 1)?[0] as usize;
                    fields.push(take(&packet[..at], &mut start, len)?.to_vec());
                }
                Data::Txt(fields)
            }
            A => Data::Address(IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(bytes).ok()?))),
            AAAA => Data::Address(IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(bytes).ok()?))),
            _ => continue,
        };
        if matches!(kind, PTR | SRV) && start != at { return None }
        records.push(Record { owner, data, ttl, cache_flush: class & 0x8000 != 0 });
    }
    Some(records)
}

fn put(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

pub fn encode_response(records: &[Record]) -> Option<Vec<u8>> {
    let mut out = vec![0, 0, 0x84, 0, 0, 0];
    put(&mut out, records.len().try_into().ok()?);
    out.extend_from_slice(&[0; 4]);
    for record in records {
        record.owner.encode(&mut out)?;
        let kind = match &record.data {
            Data::Ptr(_) => PTR,
            Data::Srv { .. } => SRV,
            Data::Txt(_) => TXT,
            Data::Address(IpAddr::V4(_)) => A,
            Data::Address(IpAddr::V6(_)) => AAAA,
        };
        put(&mut out, kind);
        put(&mut out, if record.cache_flush { 0x8001 } else { 1 });
        out.extend_from_slice(&record.ttl.to_be_bytes());
        let mark = out.len();
        put(&mut out, 0);
        match &record.data {
            Data::Ptr(target) => target.encode(&mut out)?,
            Data::Srv { priority, weight, port, target } => {
                for n in [priority, weight, port] { put(&mut out, *n) }
                target.encode(&mut out)?;
            }
            Data::Txt(fields) => {
                for field in fields {
                    out.push(field.len().try_into().ok()?);
                    out.extend_from_slice(field);
                }
            }
            Data::Address(IpAddr::V4(ip)) => out.extend_from_slice(&ip.octets()),
            Data::Address(IpAddr::V6(ip)) => out.extend_from_slice(&ip.octets()),
        }
        let len = u16::try_from(out.len() - mark - 2).ok()?;
        out[mark..mark + 2].copy_from_slice(&len.to_be_bytes());
    }
    Some(out)
}

fn query(questions: &[(Name, u16)], unicast: bool) -> Vec<u8> {
    let mut out = vec![0; 12];
    out[4..6].copy_from_slice(&(questions.len() as u16).to_be_bytes());
    for (owner, kind) in questions {
        owner.encode(&mut out).expect("constant service or validated DNS name");
        put(&mut out, *kind);
        put(&mut out, if unicast { 0x8001 } else { 1 });
    }
    out
}

pub fn browse_query(unicast: bool) -> Vec<u8> {
    query(&SERVICES.map(|service| (Name::from(service), PTR)), unicast)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredPrinter {
    pub name: String,
    pub host: String,
    pub ipp_uri: Option<String>,
    pub ipps_uri: Option<String>,
    pub addresses: Vec<IpAddr>,
    pub rp: String,
    pub ty: String,
    pub product: String,
    pub uuid: String,
    pub tls: String,
    pub note: String,
    pub adminurl: String,
    pub air: String,
    pub pdl: Vec<String>,
    pub urf: Vec<String>,
    pub color: Option<bool>,
    pub duplex: Option<bool>,
    pub qtotal: Option<u16>,
    pub priority: Option<u16>,
}

impl DiscoveredPrinter {
    pub fn uri(&self) -> Option<&str> {
        self.ipps_uri.as_deref().or(self.ipp_uri.as_deref())
    }

    fn from_txt(fields: &[Vec<u8>]) -> Self {
        let mut txt = BTreeMap::new();
        for field in fields {
            let Ok(text) = std::str::from_utf8(field) else { continue };
            let Some((key, value)) = text.split_once('=') else { continue };
            if !value.chars().any(char::is_control) {
                txt.entry(key.to_ascii_lowercase()).or_insert(value);
            }
        }
        let get = |key: &str| txt.get(key).copied().unwrap_or_default();
        let list = |key| get(key).split(',').map(str::trim).filter(|s| !s.is_empty())
            .map(str::to_owned).collect();
        let flag = |key| match get(key).to_ascii_lowercase().as_str() {
            "t" | "true" | "1" => Some(true),
            "f" | "false" | "0" => Some(false),
            _ => None,
        };
        let mut uuid = get("uuid").to_ascii_lowercase();
        if !uuid.is_empty() && !uuid.starts_with("urn:uuid:") { uuid.insert_str(0, "urn:uuid:") }
        let rp = txt.get("rp").copied().unwrap_or("ipp/print").trim_start_matches('/').to_owned();
        Self {
            rp, uuid, ty: get("ty").into(), product: get("product").into(),
            tls: get("tls").into(), note: get("note").into(), adminurl: get("adminurl").into(),
            air: get("air").into(), pdl: list("pdl"), urf: list("urf"),
            color: flag("color"), duplex: flag("duplex"),
            qtotal: get("qtotal").parse().ok(), priority: get("priority").parse().ok(),
            ..Self::default()
        }
    }
}

#[derive(Default)]
struct Instance {
    display: String,
    pointers: BTreeMap<Name, Instant>,
    srv: Option<(Instant, Data)>,
    txt: Option<(Instant, Data)>,
}

struct Lease {
    received: Instant,
    expires: Instant,
}

/// Records from PTR, SRV, TXT and address answers may arrive in different datagrams.
#[derive(Default)]
pub struct Discovery {
    instances: BTreeMap<Name, Instance>,
    hosts: BTreeMap<Name, BTreeMap<IpAddr, Lease>>,
}

impl Discovery {
    pub fn ingest(&mut self, packet: &[u8], now: Instant) -> bool {
        let Some(records) = decode_response(packet) else { return false };
        let mut flushed = BTreeSet::new();
        for record in records {
            let owner = record.owner.lower();
            let Some(expires) = now.checked_add(Duration::from_secs(record.ttl.into())) else { continue };
            match record.data {
                Data::Ptr(target) => {
                    let key = target.lower();
                    if !owner.points_to(&key) { continue }
                    let instance = self.instances.entry(key).or_default();
                    if record.ttl == 0 {
                        instance.pointers.remove(&owner);
                    } else {
                        instance.display = target.0[0].clone();
                        instance.pointers.insert(owner, expires);
                    }
                }
                Data::Address(ip) => {
                    if !valid_host(&owner) { continue }
                    let addresses = self.hosts.entry(owner.clone()).or_default();
                    if record.ttl == 0 {
                        addresses.remove(&ip);
                        continue
                    }
                    if record.cache_flush && flushed.insert((owner, ip.is_ipv4())) {
                        addresses.retain(|other, lease| other.is_ipv4() != ip.is_ipv4()
                            || now.saturating_duration_since(lease.received) < Duration::from_secs(1));
                    }
                    addresses.insert(ip, Lease { received: now, expires });
                }
                data => {
                    if !owner.is_instance() { continue }
                    let instance = self.instances.entry(owner).or_default();
                    let slot = if matches!(data, Data::Srv { .. }) { &mut instance.srv } else { &mut instance.txt };
                    if record.ttl > 0 {
                        *slot = Some((expires, data));
                    } else if slot.as_ref().is_some_and(|(_, stored)| *stored == data) {
                        *slot = None;
                    }
                }
            }
        }
        true
    }

    fn expire(&mut self, now: Instant) {
        self.instances.retain(|_, instance| {
            instance.pointers.retain(|_, until| now < *until);
            if instance.srv.as_ref().is_some_and(|(until, _)| now >= *until) { instance.srv = None }
            if instance.txt.as_ref().is_some_and(|(until, _)| now >= *until) { instance.txt = None }
            !(instance.pointers.is_empty() && instance.srv.is_none() && instance.txt.is_none())
        });
        self.hosts.retain(|_, addresses| {
            addresses.retain(|_, lease| now < lease.expires);
            !addresses.is_empty()
        });
    }

    pub fn printers(&mut self, now: Instant) -> Vec<DiscoveredPrinter> {
        self.expire(now);
        let mut candidates = Vec::new();
        let mut ids = BTreeMap::new();
        for (owner, instance) in &self.instances {
            if instance.pointers.is_empty() { continue }
            let Some((_, Data::Srv { port, target, .. })) = &instance.srv else { continue };
            let target = target.lower();
            if *port == 0 || !valid_host(&target) { continue }
            let fields: &[Vec<u8>] = match &instance.txt {
                Some((_, Data::Txt(fields))) => fields,
                _ => &[],
            };
            let mut printer = DiscoveredPrinter::from_txt(fields);
            printer.name = instance.display.clone();
            printer.host = target.0.join(".");
            if let Some(addresses) = self.hosts.get(&target) {
                printer.addresses.extend(addresses.keys().copied());
            }
            let mut resource = String::new();
            for byte in printer.rp.bytes() {
                if byte.is_ascii_graphic() && !matches!(byte, b'#' | b'?' | b'\\') {
                    resource.push(byte as char);
                } else {
                    resource.push_str(&format!("%{byte:02X}"));
                }
            }
            let endpoint = format!("{}:{port}/{resource}", printer.host);
            if owner.0[1] == "_ipps" {
                printer.ipps_uri = Some(format!("ipps://{endpoint}"));
            } else {
                printer.ipp_uri = Some(format!("ipp://{endpoint}"));
            }
            let key = format!("{}/{}", printer.host, printer.rp);
            if !printer.uuid.is_empty() { ids.insert(key.clone(), printer.uuid.clone()); }
            candidates.push((key, printer));
        }
        // Prefer IPPS metadata, then the lowest advertised queue priority per protocol.
        candidates.sort_by_key(|(_, p)| (p.ipps_uri.is_none(), p.priority.unwrap_or(50)));
        let mut merged = BTreeMap::<String, DiscoveredPrinter>::new();
        for (key, mut printer) in candidates {
            if printer.uuid.is_empty() {
                if let Some(id) = ids.get(&key) { printer.uuid = id.clone() }
            }
            let key = if printer.uuid.is_empty() { key } else { printer.uuid.clone() };
            if let Some(existing) = merged.get_mut(&key) {
                if existing.ipp_uri.is_none() { existing.ipp_uri = printer.ipp_uri }
                if existing.ty.is_empty() { existing.ty = printer.ty }
                if existing.product.is_empty() { existing.product = printer.product }
                if existing.note.is_empty() { existing.note = printer.note }
                if existing.adminurl.is_empty() { existing.adminurl = printer.adminurl }
                if existing.tls.is_empty() { existing.tls = printer.tls }
                if existing.air.is_empty() { existing.air = printer.air }
                if existing.pdl.is_empty() { existing.pdl = printer.pdl }
                if existing.urf.is_empty() { existing.urf = printer.urf }
                existing.qtotal = existing.qtotal.or(printer.qtotal);
                existing.color = existing.color.or(printer.color);
                existing.duplex = existing.duplex.or(printer.duplex);
            } else {
                merged.insert(key, printer);
            }
        }
        merged.into_values().collect()
    }
}

fn valid_host(name: &Name) -> bool {
    name.0.len() > 1 && name.0.last().map(String::as_str) == Some("local")
        && name.0.iter().all(|label| label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
}

pub struct Browser {
    socket: UdpSocket,
    unicast_only: bool,
    cache: Discovery,
    buffer: Vec<u8>,
    refresh: Instant,
    interval: u64,
}

impl Browser {
    /// Returns before interface enumeration or any socket operation when the LAN is off.
    pub fn open() -> io::Result<Option<Self>> {
        if cfg!(test) || !lan::allowed() { return Ok(None) }
        let (socket, unicast_only) = match bind_reuse_udp(PORT) {
            Ok(socket) => (socket, false),
            Err(error) if error.kind() == io::ErrorKind::AddrInUse || cfg!(windows) => {
                (bind_reuse_udp(0)?, true)
            }
            Err(error) => return Err(error),
        };
        socket.set_nonblocking(true)?;
        socket.set_multicast_ttl_v4(255)?;
        if !unicast_only {
            let mut joined = false;
            for interface in netif::interfaces() {
                joined |= socket.join_multicast_v4(&GROUP, &interface.addr).is_ok();
            }
            if !joined {
                socket.join_multicast_v4(&GROUP, &Ipv4Addr::UNSPECIFIED)?;
            }
        }
        Ok(Some(Self {
            socket, unicast_only, cache: Discovery::default(), buffer: vec![0; u16::MAX as usize],
            refresh: Instant::now(), interval: 0,
        }))
    }

    fn send_queries(&self) -> io::Result<()> {
        let unicast = self.unicast_only || self.interval == 0;
        self.socket.send_to(&browse_query(unicast), (GROUP, PORT))?;
        // A responder may return just the PTR without the usual additional records.
        let mut missing_hosts = BTreeSet::new();
        for (owner, instance) in &self.cache.instances {
            if instance.pointers.is_empty() { continue }
            let mut missing = Vec::new();
            if instance.txt.is_none() { missing.push((owner.clone(), TXT)) }
            if let Some((_, Data::Srv { target, .. })) = &instance.srv {
                let key = target.lower();
                if valid_host(&key) && !self.cache.hosts.contains_key(&key) {
                    missing_hosts.insert(key);
                }
            } else {
                missing.push((owner.clone(), SRV));
            }
            if !missing.is_empty() {
                self.socket.send_to(&query(&missing, unicast), (GROUP, PORT))?;
            }
        }
        for host in missing_hosts {
            let packet = query(&[(host.clone(), A), (host, AAAA)], unicast);
            self.socket.send_to(&packet, (GROUP, PORT))?;
        }
        Ok(())
    }

    /// Drive from the print worker. Leave time for commands even under continuous traffic.
    pub fn poll(&mut self) -> io::Result<Vec<DiscoveredPrinter>> {
        let now = Instant::now();
        while now.elapsed() < Duration::from_millis(10) {
            match self.socket.recv_from(&mut self.buffer) {
                Ok((size, source)) if source.port() == PORT => {
                    self.cache.ingest(&self.buffer[..size], now);
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }
        let printers = self.cache.printers(now);
        if now >= self.refresh {
            match self.send_queries() {
                Ok(()) => {
                    self.interval = match self.interval { 0 => 2, 2 => 6, 6 => 18, _ => 60 };
                    self.refresh = now + Duration::from_secs(self.interval);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        Ok(printers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // PTR points into the owner at offset 28. SRV and TXT point at the
    // instance at 55, and both address records at the SRV target at 83.
    const RESPONSE: &[u8] = b"\0\0\x84\0\0\0\0\x01\0\0\0\x04\
        \x0a_universal\x04_sub\x04_ipp\x04_tcp\x05local\0\
        \0\x0c\0\x01\0\0\0\x78\0\x0a\x07Ink.Jet\xc0\x1c\
        \xc0\x37\0\x21\x80\x01\0\0\0\x78\0\x0e\0\0\0\0\x02\x77\x05photo\xc0\x26\
        \xc0\x37\0\x10\x80\x01\0\0\0\x78\0\x1e\x0crp=ipp/print\x07Color=T\x08Duplex=F\
        \xc0\x53\0\x01\x80\x01\0\0\0\x0a\0\x04\xc0\0\x02\x01\
        \xc0\x53\0\x1c\x80\x01\0\0\0\x78\0\x10\x20\x01\x0d\xb8\0\0\0\0\0\0\0\0\0\0\0\x01";

    #[test]
    fn browse_questions_and_compressed_airprint_reply() {
        let expected = b"\0\0\0\0\0\x04\0\0\0\0\0\0\
            \x05_ipps\x04_tcp\x05local\0\0\x0c\x80\x01\
            \x04_ipp\x04_tcp\x05local\0\0\x0c\x80\x01\
            \x0a_universal\x04_sub\x05_ipps\x04_tcp\x05local\0\0\x0c\x80\x01\
            \x0a_universal\x04_sub\x04_ipp\x04_tcp\x05local\0\0\x0c\x80\x01";
        assert_eq!(browse_query(true).as_slice(), expected);
        let mut multicast = *expected;
        for byte in &mut multicast {
            if *byte == 0x80 { *byte = 0 }
        }
        assert_eq!(browse_query(false).as_slice(), multicast);
        let records = decode_response(RESPONSE).unwrap();
        assert_eq!(records.len(), 5);
        assert_eq!(decode_response(&encode_response(&records).unwrap()), Some(records.clone()));
        let mut cache = Discovery::default();
        let now = Instant::now();
        assert!(cache.ingest(RESPONSE, now));
        let printers = cache.printers(now);
        assert_eq!(printers.len(), 1);
        let p = &printers[0];
        assert_eq!(p.name, "Ink.Jet");
        assert_eq!(p.uri(), Some("ipp://photo.local:631/ipp/print"));
        assert_eq!((p.color, p.duplex), (Some(true), Some(false)));
        assert_eq!(p.addresses, ["192.0.2.1".parse::<IpAddr>().unwrap(), "2001:db8::1".parse().unwrap()]);
        let later = now + Duration::from_secs(10);
        assert_eq!(cache.printers(later)[0].addresses, &p.addresses[1..]);
        assert!(cache.printers(now + Duration::from_secs(120)).is_empty());
    }

    #[test]
    fn split_replies_merge_transports_and_withdraw_only_matching_ptr() {
        let mut records = decode_response(RESPONSE).unwrap();
        records[2].data = Data::Txt([
            "Ty=Ink", "pdl=application/pdf, image/urf", "URF=CP1,RS300-600", "UUID=ABCD",
            "TLS=1.3", "note=Desk", "adminurl=https://example.invalid/", "qtotal=1",
            "product=(Ink)", "priority=12", "air=none", "ty=ignored",
        ].iter().map(|s| s.as_bytes().to_vec()).collect());
        let mut secure = records[..3].to_vec();
        let service = Name::from("Ink._ipps._tcp.local");
        secure[0].owner = Name::from("_ipps._tcp.local");
        secure[0].data = Data::Ptr(service.clone());
        secure[1].owner = service.clone();
        secure[2].owner = service;
        if let Data::Srv { target, .. } = &mut secure[1].data {
            *target = Name::from("other.local");
        }
        let mut cache = Discovery::default();
        let now = Instant::now();
        for record in records.iter().chain(&secure).rev() {
            assert!(cache.ingest(&encode_response(std::slice::from_ref(record)).unwrap(), now));
        }
        let printers = cache.printers(now);
        assert_eq!(printers.len(), 1);
        let p = &printers[0];
        assert_eq!(p.uuid, "urn:uuid:abcd");
        assert_eq!(p.uri(), Some("ipps://other.local:631/ipp/print"));
        assert_eq!(p.ipp_uri.as_deref(), Some("ipp://photo.local:631/ipp/print"));
        assert_eq!(p.pdl, ["application/pdf", "image/urf"]);
        assert_eq!(p.urf, ["CP1", "RS300-600"]);
        assert_eq!((p.qtotal, p.priority), (Some(1), Some(12)));
        assert_eq!((&*p.ty, &*p.product, &*p.tls, &*p.air), ("Ink", "(Ink)", "1.3", "none"));
        assert_eq!(p.note, "Desk");
        assert_eq!(p.adminurl, "https://example.invalid/");
        records[0].ttl = 0;
        assert!(cache.ingest(&encode_response(&records[..1]).unwrap(), now));
        assert_eq!(cache.printers(now)[0].ipp_uri, None);
        secure[0].ttl = 0;
        assert!(cache.ingest(&encode_response(&secure[..1]).unwrap(), now));
        assert!(cache.printers(now).is_empty());
    }

    #[test]
    fn host_and_resource_identify_queues_when_uuid_is_missing() {
        let mut records = decode_response(RESPONSE).unwrap();
        let mut secure = records[..2].to_vec();
        let owner = Name::from("Secure._ipps._tcp.local.");
        secure[0].owner = Name::from("_universal._sub._ipps._tcp.local.");
        secure[0].data = Data::Ptr(owner.clone());
        secure[1].owner = owner;
        if let Data::Srv { target, .. } = &mut secure[1].data {
            *target = Name::from("PHOTO.local");
        }
        let now = Instant::now();
        let mut cache = Discovery::default();
        assert!(cache.ingest(RESPONSE, now));
        assert!(cache.ingest(&encode_response(&secure).unwrap(), now));
        let printers = cache.printers(now);
        assert_eq!(printers.len(), 1);
        assert_eq!(printers[0].uri(), Some("ipps://photo.local:631/ipp/print"));
        assert_eq!(printers[0].color, Some(true));
        records[2].data = Data::Txt(vec![b"rp=/photo tray".to_vec()]);
        assert!(cache.ingest(&encode_response(&records).unwrap(), now));
        let printers = cache.printers(now);
        assert_eq!(printers.len(), 2);
        assert!(printers.iter().any(|p| p.uri() == Some("ipp://photo.local:631/photo%20tray")));
        if let Data::Srv { target, .. } = &mut secure[1].data {
            *target = Name::from("spoof@photo.local");
        }
        assert!(cache.ingest(&encode_response(&secure).unwrap(), now));
        assert_eq!(cache.printers(now).len(), 1);
    }

    #[test]
    fn hostile_compression_cycles_and_truncation() {
        for end in 0..RESPONSE.len() {
            assert!(decode_response(&RESPONSE[..end]).is_none());
        }
        for invalid in [&b"\xc0\x0c"[..], b"\x01x\xc0\x0c", b"\xc0\x0e", b"\xc0\0", b"\x40"] {
            let mut packet = RESPONSE[..12].to_vec();
            packet.extend_from_slice(invalid);
            assert!(name(&packet, &mut 12).is_none());
        }
        let mut packet = vec![0; 13];
        let mut start = 12;
        for _ in 0..16 {
            packet.extend_from_slice(&[0xc0, start as u8]);
            start = packet.len() - 2;
        }
        let mut at = start;
        assert!(name(&packet, &mut at).is_some());
        packet.extend_from_slice(&[0xc0, start as u8]);
        assert!(name(&packet, &mut at).is_none());
        let mut long = vec![0; 12];
        for _ in 0..4 {
            long.push(63);
            long.extend_from_slice(&[b'x'; 63]);
        }
        long.push(0);
        assert!(name(&long, &mut 12).is_none());
        for i in 12..RESPONSE.len() - 1 {
            for target in [12, i - 1, i, i + 1, 255] {
                let mut packet = RESPONSE.to_vec();
                packet[i..i+2].copy_from_slice(&[0xc0, target as u8]);
                let _ = decode_response(&packet);
            }
        }
    }
}
