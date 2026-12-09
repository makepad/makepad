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
#[path = "proxy_tests.rs"]
pub(crate) mod tests;
