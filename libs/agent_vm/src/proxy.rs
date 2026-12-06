//! The secretless egress proxy.
//!
//! The guest has no network device. Every connection an agent makes arrives
//! on the host as a `ProxyConnect { host, port }`, and this module decides
//! what happens to it:
//!
//! 1. **Allow-list.** The host name must match the policy's domain list and
//!    the port its port list. IP literals are never allowed.
//! 2. **SSRF / LAN guard.** The name is resolved here, on the host, and
//!    *every* address it resolves to must be a public unicast address:
//!    loopback, the RFC 1918 ranges (10/8, 172.16/12, 192.168/16),
//!    link-local and cloud metadata (169.254/16, fe80::/10), carrier NAT,
//!    unique-local, multicast and reserved ranges are refused, as are IPv6
//!    forms that embed such an IPv4 address. The connection then goes to the
//!    vetted address, never through a second lookup.
//! 3. **Credential injection.** API keys stay on the host: an
//!    [`InjectRule`] adds headers to the request head of a plain-HTTP stream
//!    after it left the guest, so the guest never holds the key.
//! 4. **Audit.** Every decision and the bytes each connection moved go into
//!    a bounded ring the UI shows live.

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ---- host names and the allow-list ----

/// A host name in the one form the policy compares: lower case, no trailing
/// dot. `None` for anything that is not a plain DNS name (empty, too long,
/// characters outside `a-z 0-9 . -`, an empty label).
pub fn normalize_host(host: &str) -> Option<String> {
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    host.split('.').all(label_ok).then_some(host)
}

/// Whether `host` is an IP address written out, in any of the forms resolvers
/// accept as one: dotted quad, IPv6, or all-numeric labels (`127.1`,
/// `2130706433`, `0x7f.1`).
pub fn is_ip_literal(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() || host.contains(':') {
        return true;
    }
    host.split('.').all(|label| {
        let digits = label.strip_prefix("0x").unwrap_or(label);
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit())
            && (label.starts_with("0x") || label.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Whether the allow-list entry `rule` covers `host` (both normalized).
/// `api.example.com` covers that name alone; `*.example.com` covers every
/// name under `example.com`, not `example.com` itself and not
/// `notexample.com`.
pub fn host_matches(rule: &str, host: &str) -> bool {
    match rule.strip_prefix("*.") {
        Some(suffix) => host
            .strip_suffix(suffix)
            .is_some_and(|prefix| prefix.len() > 1 && prefix.ends_with('.')),
        None => rule == host,
    }
}

/// An allow-list entry in normalized form, or `None` when it is not one.
pub fn normalize_rule(rule: &str) -> Option<String> {
    let rule = rule.trim();
    match rule.strip_prefix("*.") {
        Some(suffix) => {
            // A wildcard needs a registrable name under it: `*.com` is refused.
            let suffix = normalize_host(suffix)?;
            (suffix.contains('.') && !is_ip_literal(&suffix)).then(|| format!("*.{suffix}"))
        }
        None => normalize_host(rule).filter(|host| !is_ip_literal(host)),
    }
}

/// The hosts agents may reach before the user changes the list.
pub const DEFAULT_ALLOW_LIST: [&str; 5] = [
    "generativelanguage.googleapis.com",
    "api.openai.com",
    "api.anthropic.com",
    "chatgpt.com",
    "oauth2.googleapis.com",
];

// ---- the address guard ----

/// Why a resolved address may not be connected to, `None` for a public
/// unicast address.
pub fn blocked_reason(ip: IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => blocked_v6(v6),
    }
}

fn blocked_v4(ip: Ipv4Addr) -> Option<&'static str> {
    let [a, b, c, _] = ip.octets();
    Some(match (a, b, c) {
        (0, ..) => "this-network address",
        (10, ..) => "private LAN address (RFC 1918)",
        (100, 64..=127, _) => "carrier-grade NAT address",
        (127, ..) => "loopback address",
        (169, 254, _) => "link-local / cloud metadata address",
        (172, 16..=31, _) => "private LAN address (RFC 1918)",
        (192, 0, 0) => "protocol-assignment address",
        (192, 0, 2) | (198, 51, 100) | (203, 0, 113) => "documentation address",
        (192, 88, 99) => "6to4 relay address",
        (192, 168, _) => "private LAN address (RFC 1918)",
        (198, 18..=19, _) => "benchmarking address",
        (224..=239, ..) => "multicast address",
        (240..=255, ..) => "reserved or broadcast address",
        _ => return None,
    })
}

fn blocked_v6(ip: Ipv6Addr) -> Option<&'static str> {
    let seg = ip.segments();
    let embedded = |hi: u16, lo: u16| Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
    if ip.is_unspecified() {
        return Some("unspecified address");
    }
    if ip.is_loopback() {
        return Some("loopback address");
    }
    if seg[..5] == [0; 5] && seg[5] == 0xffff {
        // IPv4-mapped: judged as the IPv4 address it is.
        return blocked_v4(embedded(seg[6], seg[7]));
    }
    if seg[..6] == [0; 6] {
        return Some("IPv4-compatible IPv6 address");
    }
    if seg[0] == 0x64 && seg[1] == 0xff9b {
        if seg[2..6] == [0; 4] {
            // NAT64: reaches the embedded IPv4 address.
            return blocked_v4(embedded(seg[6], seg[7]));
        }
        return Some("local NAT64 address");
    }
    if seg[0] == 0x2002 {
        // 6to4: reaches the embedded IPv4 address.
        return blocked_v4(embedded(seg[1], seg[2])).or(Some("6to4 address"));
    }
    if seg[0] == 0x2001 && seg[1] == 0 {
        return Some("Teredo address");
    }
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return Some("documentation address");
    }
    match seg[0] {
        s if s & 0xfe00 == 0xfc00 => Some("unique-local address"),
        s if s & 0xffc0 == 0xfe80 => Some("link-local address"),
        s if s & 0xffc0 == 0xfec0 => Some("site-local address"),
        s if s & 0xff00 == 0xff00 => Some("multicast address"),
        _ => None,
    }
}

// ---- credential injection ----

/// Where an injected stream's upstream connection goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InjectUpstream {
    /// Port 443 over TLS, through the proxy's dialer. Refused when the dialer
    /// has no TLS: a key is never sent in clear text by default.
    Tls,
    /// The port the guest named, in clear text. For a TLS-terminating
    /// gateway the user runs, or a test endpoint: the key crosses the
    /// network unencrypted.
    PlainHttp,
}

/// Headers the host adds to requests for one host. The guest sends a plain
/// HTTP proxy request (`http://host/...`) without credentials; the proxy
/// removes any header of the same name the guest sent and adds these.
#[derive(Clone, PartialEq, Eq)]
pub struct InjectRule {
    host: String,
    headers: Vec<(String, String)>,
    upstream: InjectUpstream,
}

impl InjectRule {
    /// A rule for `host`. Refuses a host that is not a DNS name and header
    /// names or values that could break out of a header line.
    pub fn new(
        host: &str,
        headers: Vec<(String, String)>,
        upstream: InjectUpstream,
    ) -> Result<Self, &'static str> {
        let host = normalize_host(host).filter(|h| !is_ip_literal(h)).ok_or("not a DNS host name")?;
        for (name, value) in &headers {
            let name_ok = !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
            if !name_ok {
                return Err("header name is not a token");
            }
            if value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
                return Err("header value holds a line break");
            }
        }
        Ok(Self { host, headers, upstream })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn upstream(&self) -> InjectUpstream {
        self.upstream
    }

    /// The names of the headers this rule adds (never their values).
    pub fn header_names(&self) -> Vec<&str> {
        self.headers.iter().map(|(name, _)| name.as_str()).collect()
    }
}

impl fmt::Debug for InjectRule {
    /// Header values are secrets: only their names are ever printed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InjectRule")
            .field("host", &self.host)
            .field("headers", &self.header_names())
            .field("upstream", &self.upstream)
            .finish()
    }
}

/// The largest request head the injector buffers.
const MAX_INJECT_HEAD: usize = 64 * 1024;

/// Rewrites the first request head of a guest-to-upstream byte stream: the
/// rule's headers go in, the guest's headers of the same names come out.
/// Everything after that head passes through untouched (the guest's shim
/// sends one request per stream).
pub struct HeaderInjector {
    headers: Vec<(String, String)>,
    head: Vec<u8>,
    done: bool,
}

impl HeaderInjector {
    pub fn new(rule: &InjectRule) -> Self {
        Self { headers: rule.headers.clone(), head: Vec::new(), done: false }
    }

    /// Takes bytes from the guest and returns the bytes to send upstream:
    /// nothing while the head is incomplete, the rewritten head and whatever
    /// followed it once it is. An error means the stream is not HTTP or its
    /// head is too large; the stream is then closed, nothing is forwarded.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<u8>, &'static str> {
        if self.done {
            return Ok(data.to_vec());
        }
        let scan_from = self.head.len().saturating_sub(3);
        self.head.extend_from_slice(data);
        let Some(pos) = self.head[scan_from..].windows(4).position(|w| w == b"\r\n\r\n") else {
            if self.head.len() > MAX_INJECT_HEAD {
                return Err("request head too large to inject into");
            }
            return Ok(Vec::new());
        };
        let head_end = scan_from + pos + 2;
        let body = self.head.split_off(head_end + 2);
        let head = std::mem::take(&mut self.head);
        self.done = true;

        let mut lines = head[..head_end].split(|b| *b == b'\n');
        let request_line = lines.next().unwrap_or_default();
        let request_line = request_line.strip_suffix(b"\r").unwrap_or(request_line);
        let is_request = request_line.iter().filter(|b| **b == b' ').count() == 2
            && (request_line.ends_with(b" HTTP/1.1") || request_line.ends_with(b" HTTP/1.0"));
        if !is_request {
            return Err("not an HTTP request: nothing to inject into");
        }
        let mut out = Vec::with_capacity(head.len() + 256);
        out.extend_from_slice(request_line);
        out.extend_from_slice(b"\r\n");
        for line in lines {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                continue;
            }
            let name = line.split(|b| *b == b':').next().unwrap_or_default();
            let replaced = self.headers.iter().any(|(n, _)| name.eq_ignore_ascii_case(n.as_bytes()));
            if !replaced {
                out.extend_from_slice(line);
                out.extend_from_slice(b"\r\n");
            }
        }
        for (name, value) in &self.headers {
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(value.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&body);
        Ok(out)
    }
}

// ---- policy ----

/// What the proxy lets through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyPolicy {
    allow: Vec<String>,
    /// Ports a connection may name.
    pub ports: Vec<u16>,
    inject: Vec<InjectRule>,
}

impl Default for ProxyPolicy {
    fn default() -> Self {
        Self {
            allow: DEFAULT_ALLOW_LIST.iter().map(|s| s.to_string()).collect(),
            ports: vec![443, 80],
            inject: Vec::new(),
        }
    }
}

impl ProxyPolicy {
    /// A policy that allows nothing.
    pub fn deny_all() -> Self {
        Self { allow: Vec::new(), ports: vec![443, 80], inject: Vec::new() }
    }

    /// The allow-list, normalized.
    pub fn allow_list(&self) -> &[String] {
        &self.allow
    }

    /// Replaces the allow-list. Entries that are not host names or
    /// `*.domain` wildcards are left out and returned.
    pub fn set_allow_list<I, S>(&mut self, entries: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut rejected = Vec::new();
        self.allow.clear();
        for entry in entries {
            let entry = entry.as_ref().trim();
            if entry.is_empty() {
                continue;
            }
            match normalize_rule(entry) {
                Some(rule) if !self.allow.contains(&rule) => self.allow.push(rule),
                Some(_) => {}
                None => rejected.push(entry.to_string()),
            }
        }
        rejected
    }

    /// Adds an injection rule, replacing an earlier one for the same host.
    /// The rule's host is allowed too: a rule for a host agents cannot reach
    /// would never run.
    pub fn add_inject_rule(&mut self, rule: InjectRule) {
        self.inject.retain(|r| r.host != rule.host);
        if !self.allows_host(&rule.host) {
            self.allow.push(rule.host.clone());
        }
        self.inject.push(rule);
    }

    pub fn inject_rules(&self) -> &[InjectRule] {
        &self.inject
    }

    pub fn allows_host(&self, host: &str) -> bool {
        self.allow.iter().any(|rule| host_matches(rule, host))
    }
}

// ---- resolver and dialer ----

/// Turns a host name into addresses. On the host only: the guest has no DNS.
pub trait Resolver: Send + Sync {
    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>>;
}

/// The operating system's resolver.
pub struct SystemResolver;

impl Resolver for SystemResolver {
    fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        Ok((host, port).to_socket_addrs()?.collect())
    }
}

/// An open upstream connection, as halves two threads can own.
pub struct UpstreamConn {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    /// Shuts the connection down in both directions, so a read blocked on
    /// `reader` returns.
    pub closer: Box<dyn Fn() + Send + Sync>,
}

impl UpstreamConn {
    pub fn from_tcp(stream: TcpStream) -> io::Result<Self> {
        let reader = stream.try_clone()?;
        let closer = stream.try_clone()?;
        Ok(Self {
            reader: Box::new(reader),
            writer: Box::new(stream),
            closer: Box::new(move || {
                let _ = closer.shutdown(Shutdown::Both);
            }),
        })
    }
}

/// Opens the upstream connection to an address the guard already vetted.
pub trait Dialer: Send + Sync {
    /// `host` is for TLS server names; the connection goes to `addr`. With
    /// `tls` the dialer speaks TLS to the server and hands back clear text.
    fn dial(&self, host: &str, addr: SocketAddr, tls: bool) -> io::Result<UpstreamConn>;

    /// Whether [`dial`](Self::dial) can do TLS.
    fn supports_tls(&self) -> bool {
        false
    }
}

/// Plain TCP. It has no TLS: tunnels (`CONNECT`) carry the guest's own TLS
/// and need none; injection rules with [`InjectUpstream::Tls`] need a dialer
/// that has it.
pub struct TcpDialer {
    pub connect_timeout: Duration,
}

impl Default for TcpDialer {
    fn default() -> Self {
        Self { connect_timeout: Duration::from_secs(15) }
    }
}

impl Dialer for TcpDialer {
    fn dial(&self, _host: &str, addr: SocketAddr, tls: bool) -> io::Result<UpstreamConn> {
        if tls {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "this dialer has no TLS"));
        }
        let stream = TcpStream::connect_timeout(&addr, self.connect_timeout)?;
        stream.set_nodelay(true)?;
        UpstreamConn::from_tcp(stream)
    }
}

// ---- audit ----

/// One connection attempt, as the UI's firewall log shows it. An allowed
/// connection's byte counts go up while it is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EgressAuditEvent {
    /// The event's number, counting up from 1.
    pub id: u64,
    /// Milliseconds since the Unix epoch.
    pub timestamp_ms: u64,
    pub host: String,
    pub port: u16,
    pub allowed: bool,
    /// Why it was denied, or how it was allowed.
    pub reason: String,
    /// Bytes sent from the guest to the upstream.
    pub bytes_tx: u64,
    /// Bytes sent from the upstream to the guest.
    pub bytes_rx: u64,
}

/// Events the ring keeps; the oldest leaves first.
pub const AUDIT_CAPACITY: usize = 1024;

#[derive(Default)]
struct AuditRing {
    events: VecDeque<EgressAuditEvent>,
    next_id: u64,
    generation: u64,
}

impl AuditRing {
    fn record(&mut self, host: &str, port: u16, allowed: bool, reason: &str) -> u64 {
        self.next_id += 1;
        self.generation += 1;
        if self.events.len() >= AUDIT_CAPACITY {
            self.events.pop_front();
        }
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or_default();
        // A hostile guest picks the host string: keep the log line short and
        // free of control characters.
        let host: String = host.chars().filter(|c| !c.is_control()).take(253).collect();
        self.events.push_back(EgressAuditEvent {
            id: self.next_id,
            timestamp_ms,
            host,
            port,
            allowed,
            reason: reason.to_string(),
            bytes_tx: 0,
            bytes_rx: 0,
        });
        self.next_id
    }

    fn event_mut(&mut self, id: u64) -> Option<&mut EgressAuditEvent> {
        let first = self.events.front()?.id;
        self.events.get_mut(id.checked_sub(first)? as usize)
    }
}

/// Counts the bytes of one allowed connection into its audit event.
#[derive(Clone)]
pub struct AuditHandle {
    ring: Arc<Mutex<AuditRing>>,
    id: u64,
}

impl AuditHandle {
    pub fn add_tx(&self, bytes: usize) {
        let mut ring = lock(&self.ring);
        ring.generation += 1;
        if let Some(event) = ring.event_mut(self.id) {
            event.bytes_tx += bytes as u64;
        }
    }

    pub fn add_rx(&self, bytes: usize) {
        let mut ring = lock(&self.ring);
        ring.generation += 1;
        if let Some(event) = ring.event_mut(self.id) {
            event.bytes_rx += bytes as u64;
        }
    }
}

// ---- the proxy ----

/// A connection the policy and the guard let through, not yet opened.
#[derive(Debug)]
pub struct Authorized {
    pub host: String,
    /// The port the upstream connection goes to (443 for a TLS-upgraded
    /// injection, else the one the guest named).
    pub port: u16,
    /// Every address the name resolved to; all passed the guard.
    pub addrs: Vec<SocketAddr>,
    pub inject: Option<InjectRule>,
    pub tls: bool,
}

/// An open, audited upstream connection.
pub struct EgressStream {
    pub conn: UpstreamConn,
    /// Set when the stream's request head gets host-side headers.
    pub injector: Option<HeaderInjector>,
    pub audit: AuditHandle,
}

/// The egress proxy. One per VM, shared by every proxied stream.
pub struct EgressProxy {
    policy: RwLock<ProxyPolicy>,
    resolver: Box<dyn Resolver>,
    dialer: Box<dyn Dialer>,
    audit: Arc<Mutex<AuditRing>>,
}

impl EgressProxy {
    /// A proxy over the system resolver and plain TCP.
    pub fn new(policy: ProxyPolicy) -> Self {
        Self::with_parts(policy, Box::new(SystemResolver), Box::new(TcpDialer::default()))
    }

    pub fn with_parts(policy: ProxyPolicy, resolver: Box<dyn Resolver>, dialer: Box<dyn Dialer>) -> Self {
        Self { policy: RwLock::new(policy), resolver, dialer, audit: Arc::default() }
    }

    pub fn policy(&self) -> ProxyPolicy {
        self.policy.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Replaces the policy. Open connections stay; new ones see the change.
    pub fn set_policy(&self, policy: ProxyPolicy) {
        *self.policy.write().unwrap_or_else(|p| p.into_inner()) = policy;
    }

    /// Replaces the allow-list, keeping the rest of the policy. Returns the
    /// entries that were not valid.
    pub fn set_allow_list<I, S>(&self, entries: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.policy.write().unwrap_or_else(|p| p.into_inner()).set_allow_list(entries)
    }

    /// The firewall log, oldest first.
    pub fn audit_snapshot(&self) -> Vec<EgressAuditEvent> {
        lock(&self.audit).events.iter().cloned().collect()
    }

    /// Goes up whenever the log changed.
    pub fn audit_generation(&self) -> u64 {
        lock(&self.audit).generation
    }

    /// Policy, resolution and the address guard for one `ProxyConnect`, with
    /// no connection made and nothing logged.
    pub fn authorize(&self, host: &str, port: u16) -> Result<Authorized, String> {
        let policy = self.policy();
        if is_ip_literal(host.strip_suffix('.').unwrap_or(host)) {
            return Err("IP address literals are not allowed; name an allow-listed host".to_string());
        }
        let host = normalize_host(host).ok_or_else(|| "not a valid host name".to_string())?;
        if !policy.allows_host(&host) {
            return Err(format!("{host} is not on the allow-list"));
        }
        if !policy.ports.contains(&port) {
            return Err(format!("port {port} is not allowed"));
        }
        let inject = (port == 80)
            .then(|| policy.inject.iter().find(|rule| rule.host == host).cloned())
            .flatten();
        let tls = inject.as_ref().is_some_and(|rule| rule.upstream == InjectUpstream::Tls);
        if tls && !self.dialer.supports_tls() {
            return Err(format!(
                "{host} has a credential rule that needs TLS and the proxy has no TLS dialer; refusing to send the credential in clear text"
            ));
        }
        let port = if tls { 443 } else { port };
        let addrs = self
            .resolver
            .resolve(&host, port)
            .map_err(|err| format!("cannot resolve {host}: {err}"))?;
        if addrs.is_empty() {
            return Err(format!("{host} resolves to no address"));
        }
        // Every answer must be public: one private address among public ones
        // is how a rebinding answer looks.
        for addr in &addrs {
            if let Some(reason) = blocked_reason(addr.ip()) {
                return Err(format!("{host} resolves to a {reason}"));
            }
        }
        Ok(Authorized { host, port, addrs, inject, tls })
    }

    /// Decides on one `ProxyConnect`, opens the connection when allowed, and
    /// logs the outcome either way. The error text is what the guest sees.
    pub fn open(&self, host: &str, port: u16) -> Result<EgressStream, String> {
        let authorized = match self.authorize(host, port) {
            Ok(authorized) => authorized,
            Err(reason) => {
                lock(&self.audit).record(host, port, false, &reason);
                return Err(reason);
            }
        };
        let mut last_error = String::new();
        for addr in &authorized.addrs {
            match self.dialer.dial(&authorized.host, *addr, authorized.tls) {
                Ok(conn) => {
                    let how = match &authorized.inject {
                        Some(rule) => format!(
                            "allowed; host-side credentials injected ({})",
                            rule.header_names().join(", ")
                        ),
                        None => "allowed".to_string(),
                    };
                    let id = lock(&self.audit).record(&authorized.host, port, true, &how);
                    return Ok(EgressStream {
                        conn,
                        injector: authorized.inject.as_ref().map(HeaderInjector::new),
                        audit: AuditHandle { ring: self.audit.clone(), id },
                    });
                }
                Err(err) => last_error = err.to_string(),
            }
        }
        let reason = format!("cannot connect to {}: {last_error}", authorized.host);
        lock(&self.audit).record(&authorized.host, port, false, &reason);
        Err(reason)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("an address")
    }

    fn v4(bits: u32) -> IpAddr {
        IpAddr::V4(Ipv4Addr::from(bits))
    }

    #[test]
    fn ssrf_guard_blocks_loopback_rfc1918_link_local_metadata_and_multicast() {
        let blocked = [
            "127.0.0.1",
            "127.255.255.254",
            "10.77.0.5",
            "172.16.77.1",
            "192.168.77.1",
            "169.254.169.254",
            "169.254.0.1",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.251",
            "239.255.255.250",
            "255.255.255.255",
            "240.0.0.1",
            "198.18.0.1",
            "::1",
            "::",
            "fe80::1",
            "febf::1",
            "fc00::1",
            "fd12:3456:789a::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "64:ff9b::7f00:1",
            "64:ff9b:1::1",
            "2002:7f00:1::1",
            "2001:0:1234::1",
            "2001:db8::1",
            "fec0::1",
        ];
        for text in blocked {
            assert!(blocked_reason(ip(text)).is_some(), "{text} must be refused");
        }
        // The RFC 1918 ranges, edge to edge, and the addresses just outside.
        for (bits, is_blocked) in [
            (0x0a00_0000, true),
            (0x0aff_ffff, true),
            (0x09ff_ffff, false),
            (0x0b00_0000, false),
            (0xac10_0000, true),
            (0xac1f_ffff, true),
            (0xac0f_ffff, false),
            (0xac20_0000, false),
            (0xc0a8_0000, true),
            (0xc0a8_ffff, true),
            (0xc0a7_ffff, false),
            (0xc0a9_0000, false),
            (0xa9fe_0000, true),
            (0xa9fe_ffff, true),
            (0xa9fd_ffff, false),
            (0xa9ff_0000, false),
        ] {
            assert_eq!(blocked_reason(v4(bits)).is_some(), is_blocked, "{}", v4(bits));
        }
        let metadata = blocked_reason(ip("169.254.169.254")).unwrap();
        assert!(metadata.contains("metadata"), "the reason names the range: {metadata}");

        for text in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.215.14",
            "2606:4700:4700::1111",
            "2a00:1450:4001::200e",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
        ] {
            assert_eq!(blocked_reason(ip(text)), None, "{text} is a public address");
        }
    }

    #[test]
    fn domain_allow_list_matches_exact_names_and_wildcards_only() {
        assert_eq!(normalize_host("API.OpenAI.com.").as_deref(), Some("api.openai.com"));
        for bad in ["", ".", "a..b", "-a.com", "a-.com", "a b.com", "a/b.com", "a.com:443", "ex ample", "é.com"] {
            assert_eq!(normalize_host(bad), None, "{bad:?} is not a host name");
        }

        assert!(host_matches("api.openai.com", "api.openai.com"));
        assert!(!host_matches("api.openai.com", "evil-api.openai.com"));
        assert!(!host_matches("api.openai.com", "api.openai.com.attacker.net"));
        assert!(!host_matches("api.openai.com", "openai.com"));
        assert!(host_matches("*.example.com", "a.example.com"));
        assert!(host_matches("*.example.com", "a.b.example.com"));
        assert!(!host_matches("*.example.com", "example.com"));
        assert!(!host_matches("*.example.com", "notexample.com"));
        assert!(!host_matches("*.example.com", ".example.com"));

        for literal in ["127.0.0.1", "::1", "[::1]", "127.1", "2130706433", "0x7f.0.0.1", "0x7f000001", "1.2.3.4"] {
            assert!(is_ip_literal(literal), "{literal} is an address, not a name");
        }
        for name in ["api.openai.com", "a1.example.com", "1e100.net", "0x.example", "cafe.example"] {
            assert!(!is_ip_literal(name), "{name} is a name");
        }

        let mut policy = ProxyPolicy::default();
        assert_eq!(policy.allow_list(), DEFAULT_ALLOW_LIST);
        let rejected = policy.set_allow_list([
            " Api.Example.com ",
            "*.example.org",
            "api.example.com",
            "",
            "*.com",
            "*",
            "127.0.0.1",
            "http://x.example",
            "*.*.example.com",
        ]);
        assert_eq!(policy.allow_list(), ["api.example.com", "*.example.org"]);
        assert_eq!(rejected, ["*.com", "*", "127.0.0.1", "http://x.example", "*.*.example.com"]);
        assert!(policy.allows_host("deep.sub.example.org"));
        assert!(!policy.allows_host("api.openai.com"), "the old list is gone");
        assert!(!ProxyPolicy::deny_all().allows_host("api.openai.com"));
    }

    /// A resolver that answers from a table and counts its lookups.
    #[derive(Default)]
    pub(crate) struct TableResolver {
        pub(crate) table: HashMap<&'static str, Vec<&'static str>>,
        pub(crate) lookups: Arc<AtomicUsize>,
    }

    impl Resolver for TableResolver {
        fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            match self.table.get(host) {
                Some(addrs) => Ok(addrs.iter().map(|a| SocketAddr::new(ip(a), port)).collect()),
                None => Err(io::Error::new(io::ErrorKind::NotFound, "no such host")),
            }
        }
    }

    /// A dialer that records what it was asked for and connects to a local
    /// test server instead.
    struct TestDialer {
        target: Option<SocketAddr>,
        tls: bool,
        dialed: Arc<Mutex<Vec<(String, SocketAddr, bool)>>>,
    }

    impl Dialer for TestDialer {
        fn dial(&self, host: &str, addr: SocketAddr, tls: bool) -> io::Result<UpstreamConn> {
            lock(&self.dialed).push((host.to_string(), addr, tls));
            let target = self.target.ok_or_else(|| io::Error::new(io::ErrorKind::ConnectionRefused, "refused"))?;
            UpstreamConn::from_tcp(TcpStream::connect(target)?)
        }
        fn supports_tls(&self) -> bool {
            self.tls
        }
    }

    struct Fixture {
        proxy: EgressProxy,
        lookups: Arc<AtomicUsize>,
        dialed: Arc<Mutex<Vec<(String, SocketAddr, bool)>>>,
    }

    fn fixture(target: Option<SocketAddr>, tls: bool) -> Fixture {
        let mut policy = ProxyPolicy::default();
        policy.set_allow_list([
            "api.example.com",
            "*.internal.example",
            "rebind.example.com",
            "metadata.example.com",
            "gone.example.com",
            "empty.example.com",
        ]);
        let resolver = TableResolver {
            table: HashMap::from([
                ("api.example.com", vec!["93.184.215.14", "2606:4700:4700::1111"]),
                ("lan.internal.example", vec!["192.168.77.20"]),
                ("loop.internal.example", vec!["127.0.0.1"]),
                ("rebind.example.com", vec!["93.184.215.14", "10.77.0.9"]),
                ("metadata.example.com", vec!["169.254.169.254"]),
                ("empty.example.com", vec![]),
                ("unlisted.example.net", vec!["93.184.215.14"]),
            ]),
            lookups: Arc::default(),
        };
        let lookups = resolver.lookups.clone();
        let dialed = Arc::new(Mutex::new(Vec::new()));
        let dialer = TestDialer { target, tls, dialed: dialed.clone() };
        Fixture { proxy: EgressProxy::with_parts(policy, Box::new(resolver), Box::new(dialer)), lookups, dialed }
    }

    #[test]
    fn authorize_resolves_on_the_host_and_refuses_private_answers() {
        let f = fixture(None, false);

        let ok = f.proxy.authorize("API.Example.com.", 443).expect("allowed");
        assert_eq!((ok.host.as_str(), ok.port, ok.addrs.len()), ("api.example.com", 443, 2));
        assert!(ok.inject.is_none() && !ok.tls);

        // Not on the list: refused before any lookup.
        let before = f.lookups.load(Ordering::SeqCst);
        let err = f.proxy.authorize("unlisted.example.net", 443).unwrap_err();
        assert!(err.contains("not on the allow-list"), "{err}");
        for literal in ["127.0.0.1", "169.254.169.254", "[::1]", "2130706433", "127.1"] {
            let err = f.proxy.authorize(literal, 443).unwrap_err();
            assert!(err.contains("IP address literals"), "{literal}: {err}");
        }
        let err = f.proxy.authorize("api.example.com", 22).unwrap_err();
        assert!(err.contains("port 22"), "{err}");
        assert!(f.proxy.authorize("bad host", 443).is_err());
        assert_eq!(f.lookups.load(Ordering::SeqCst), before, "no lookup for a refused name or port");

        // Allow-listed names that resolve into forbidden ranges.
        for (host, range) in [
            ("lan.internal.example", "private LAN"),
            ("loop.internal.example", "loopback"),
            ("metadata.example.com", "metadata"),
            ("rebind.example.com", "private LAN"),
        ] {
            let err = f.proxy.authorize(host, 443).unwrap_err();
            assert!(err.contains(range), "{host}: {err}");
        }
        let err = f.proxy.authorize("gone.example.com", 443).unwrap_err();
        assert!(err.contains("cannot resolve"), "{err}");
        let err = f.proxy.authorize("empty.example.com", 443).unwrap_err();
        assert!(err.contains("no address"), "{err}");

        // `authorize` alone logs nothing and dials nothing.
        assert!(f.proxy.audit_snapshot().is_empty());
        assert!(lock(&f.dialed).is_empty());
    }

    #[test]
    fn open_dials_the_vetted_address_and_audits_every_decision() {
        // The "upstream": answers one line and echoes what it got.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 5];
            stream.read_exact(&mut buf).unwrap();
            stream.write_all(b"pong:").unwrap();
            stream.write_all(&buf).unwrap();
        });
        let f = fixture(Some(target), false);

        let mut stream = f.proxy.open("api.example.com", 443).unwrap_or_else(|e| panic!("{e}"));
        assert!(stream.injector.is_none());
        {
            let dialed = lock(&f.dialed);
            assert_eq!(dialed.len(), 1, "the first vetted address connected");
            assert_eq!(dialed[0], ("api.example.com".to_string(), "93.184.215.14:443".parse().unwrap(), false));
        }
        stream.conn.writer.write_all(b"hello").unwrap();
        stream.audit.add_tx(5);
        let mut reply = [0u8; 10];
        stream.conn.reader.read_exact(&mut reply).unwrap();
        stream.audit.add_rx(reply.len());
        assert_eq!(&reply, b"pong:hello");
        (stream.conn.closer)();
        server.join().unwrap();

        assert!(f.proxy.open("unlisted.example.net", 443).is_err());
        assert!(f.proxy.open("metadata.example.com", 80).is_err());
        assert!(f.proxy.open("evil\r\nhost\x1b[31m", 443).is_err());

        let log = f.proxy.audit_snapshot();
        assert_eq!(log.len(), 4);
        assert_eq!(
            (log[0].host.as_str(), log[0].port, log[0].allowed, log[0].bytes_tx, log[0].bytes_rx),
            ("api.example.com", 443, true, 5, 10)
        );
        assert_eq!(log[0].reason, "allowed");
        assert!(log[0].timestamp_ms > 1_600_000_000_000, "a wall-clock time stamp");
        assert!(!log[1].allowed && log[1].reason.contains("allow-list"));
        assert!(!log[2].allowed && log[2].reason.contains("metadata") && log[2].port == 80);
        assert_eq!(log[3].host, "evilhost[31m", "control characters never reach the log");
        assert_eq!(log.iter().map(|e| e.id).collect::<Vec<_>>(), [1, 2, 3, 4]);

        // An upstream that refuses every address is a logged denial.
        let f = fixture(None, false);
        let err = f.proxy.open("api.example.com", 443).err().unwrap();
        assert!(err.contains("cannot connect"), "{err}");
        assert_eq!(lock(&f.dialed).len(), 2, "every vetted address was tried");
        let log = f.proxy.audit_snapshot();
        assert!(log.len() == 1 && !log[0].allowed);
    }

    #[test]
    fn audit_ring_is_bounded_and_keeps_counting_live_connections() {
        let f = fixture(None, false);
        let generation = f.proxy.audit_generation();
        for _ in 0..AUDIT_CAPACITY + 10 {
            let _ = f.proxy.open("unlisted.example.net", 443);
        }
        let log = f.proxy.audit_snapshot();
        assert_eq!(log.len(), AUDIT_CAPACITY);
        assert_eq!(log[0].id, 11, "the oldest ten left the ring");
        assert_eq!(log.last().unwrap().id, (AUDIT_CAPACITY + 10) as u64);
        assert!(f.proxy.audit_generation() > generation);

        // A handle to an event that left the ring counts into nothing; one
        // to a live event finds it wherever the ring has moved it.
        let gone = AuditHandle { ring: f.proxy.audit.clone(), id: 3 };
        gone.add_tx(100);
        let live = AuditHandle { ring: f.proxy.audit.clone(), id: 500 };
        live.add_rx(7);
        let log = f.proxy.audit_snapshot();
        assert_eq!(log.iter().map(|e| e.bytes_tx).sum::<u64>(), 0);
        assert_eq!(log.iter().find(|e| e.id == 500).unwrap().bytes_rx, 7);
    }

    #[test]
    fn credential_injection_stays_on_the_host() {
        let secret = "sk-test-0123456789";
        let rule = InjectRule::new(
            "API.Example.com",
            vec![
                ("Authorization".to_string(), format!("Bearer {secret}")),
                ("x-api-key".to_string(), secret.to_string()),
            ],
            InjectUpstream::Tls,
        )
        .unwrap();
        assert_eq!(rule.host(), "api.example.com");
        assert!(!format!("{rule:?}").contains(secret), "Debug never prints a header value");
        assert!(format!("{rule:?}").contains("Authorization"));

        // Rules that could smuggle a header line or name no host are refused.
        let bad_value = vec![("X".to_string(), "a\r\nEvil: 1".to_string())];
        assert!(InjectRule::new("api.example.com", bad_value, InjectUpstream::Tls).is_err());
        let bad_name = vec![("X: y\r\nZ".to_string(), "1".to_string())];
        assert!(InjectRule::new("api.example.com", bad_name, InjectUpstream::Tls).is_err());
        assert!(InjectRule::new("127.0.0.1", Vec::new(), InjectUpstream::Tls).is_err());

        // The head arrives in pieces; the guest's own headers of the same
        // names are dropped, whatever their case; the body passes through.
        let mut injector = HeaderInjector::new(&rule);
        let request = b"POST /v1/messages HTTP/1.1\r\nHost: api.example.com\r\nauthorization: Bearer guest-guess\r\nX-API-KEY: nope\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbody";
        let mut forwarded = Vec::new();
        for chunk in request.chunks(7) {
            forwarded.extend(injector.push(chunk).unwrap());
        }
        forwarded.extend(injector.push(b"-more").unwrap());
        assert_eq!(
            String::from_utf8(forwarded).unwrap(),
            format!(
                "POST /v1/messages HTTP/1.1\r\nHost: api.example.com\r\nContent-Length: 4\r\nConnection: close\r\nAuthorization: Bearer {secret}\r\nx-api-key: {secret}\r\n\r\nbody-more"
            )
        );

        // Not HTTP, or a head that never ends: an error, nothing forwarded.
        for not_http in [&b"\x16\x03\x01 tls client hello\r\n\r\n"[..], b"a b c d HTTP/1.0\r\n\r\n", b"HTTP/1.0\r\n\r\n"] {
            let mut injector = HeaderInjector::new(&rule);
            assert!(injector.push(not_http).is_err(), "{:?}", String::from_utf8_lossy(not_http));
        }
        let mut injector = HeaderInjector::new(&rule);
        let mut result = Ok(Vec::new());
        for _ in 0..(MAX_INJECT_HEAD / 1024 + 2) {
            result = injector.push(&[b'a'; 1024]);
            if result.is_err() {
                break;
            }
            assert_eq!(result.as_ref().unwrap().len(), 0, "nothing leaves before the head is whole");
        }
        assert!(result.is_err(), "an endless head is refused");

        // In the proxy: the rule applies to the plain-HTTP port only, goes
        // out over TLS on 443, and is refused outright without a TLS dialer.
        let with_rule = |tls: bool, upstream: InjectUpstream| {
            let f = fixture(None, tls);
            let mut policy = f.proxy.policy();
            policy.add_inject_rule(
                InjectRule::new("api.example.com", vec![("x-api-key".to_string(), secret.to_string())], upstream).unwrap(),
            );
            f.proxy.set_policy(policy);
            f
        };
        let f = with_rule(true, InjectUpstream::Tls);
        let auth = f.proxy.authorize("api.example.com", 80).unwrap();
        assert!(auth.tls && auth.port == 443 && auth.inject.is_some());
        assert!(auth.addrs.iter().all(|a| a.port() == 443));
        let tunnel = f.proxy.authorize("api.example.com", 443).unwrap();
        assert!(tunnel.inject.is_none() && !tunnel.tls, "a CONNECT tunnel is opaque: nothing injected");

        let f = with_rule(false, InjectUpstream::Tls);
        let err = f.proxy.authorize("api.example.com", 80).unwrap_err();
        assert!(err.contains("clear text"), "{err}");
        assert!(!err.contains(secret));

        let f = with_rule(false, InjectUpstream::PlainHttp);
        let auth = f.proxy.authorize("api.example.com", 80).unwrap();
        assert!(!auth.tls && auth.port == 80 && auth.inject.is_some());

        // A rule makes its host reachable; the audit line names the headers,
        // never their values.
        let mut policy = ProxyPolicy::deny_all();
        policy.add_inject_rule(
            InjectRule::new("keys.example.com", vec![("x-api-key".to_string(), secret.to_string())], InjectUpstream::PlainHttp).unwrap(),
        );
        assert!(policy.allows_host("keys.example.com"));
        assert!(!format!("{policy:?}").contains(secret));
    }
}
