//! The browser's byte stream to an origin: plain TCP, or TCP under the pure-Rust TLS 1.3 client
//! of `makepad_os_net::tls13` (RFC 8446, Web PKI with the embedded Mozilla roots, ALPN).
//!
//! There is no platform TLS and no TLS 1.2: every `https` connection is TLS 1.3 from this
//! crate's own code on every platform. A handshake that fails, a certificate error above all,
//! fails the connection; nothing is retried with weaker settings.
//!
//! The TCP connect races the resolved addresses with both families interleaved (RFC 8305: the
//! first address's family, then the other, alternating). The next address joins when one fails,
//! or after `ATTEMPT_DELAY` next to those still connecting, so a dead IPv6 path costs that delay
//! instead of the whole timeout. One deadline holds for the lookup, the connect and the TLS
//! handshake together.
//!
//! Every address is judged after the lookup that connects to it, and before a packet leaves
//! ([`with_initiator`]): a name that answers differently the second time gains nothing.
//!
//! Concurrent lookups share a resolver job and short-lived results. The address filter
//! still runs for every dial. Native poll can race TCP candidates on the calling thread.
//! The winning socket carries a TLS 1.3 handshake and then one AEAD pass per record.
#![forbid(unsafe_code)]
use crate::timing::{micros, ConnectTiming};
use crate::CancelToken;
use makepad_network::os_random;
use makepad_os_net::tls13::{TlsClientConfig, TlsHelloProfile, TlsSessionCache, TlsSessionKey, TlsStream};
use std::cell::{Cell, RefCell};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// How long the addresses being connected to have before the next one joins (RFC 8305 §5).
const ATTEMPT_DELAY: Duration = Duration::from_millis(250);
/// How long a closing TLS stream may wait to send its close_notify.
const CLOSE_WAIT: Duration = Duration::from_secs(1);

// The native TCP race reports only the last error. Check the family once
// before racing mixed addresses, so an IPv4 success cannot hide EAFNOSUPPORT.
pub(crate) struct Ipv6Support(AtomicU8);
pub(crate) static IPV6: Ipv6Support = Ipv6Support(AtomicU8::new(0));

impl Ipv6Support {
    const AVAILABLE: u8 = 1;
    const UNSUPPORTED: u8 = 2;

    pub(crate) fn allows(&self, addr: &SocketAddr) -> bool {
        addr.is_ipv4() || self.0.load(Ordering::Relaxed) != Self::UNSUPPORTED
    }

    pub(crate) fn observe<T>(&self, addr: &SocketAddr, result: &io::Result<T>) {
        if addr.is_ipv4() { return; }
        match result {
            Ok(_) => {
                let _ = self.0.compare_exchange(0, Self::AVAILABLE, Ordering::Relaxed, Ordering::Relaxed);
            }
            Err(e) if unsupported_family(e) => self.0.store(Self::UNSUPPORTED, Ordering::Relaxed),
            Err(_) => {}
        }
    }

    fn tcp_candidates(&self, addrs: &mut Vec<SocketAddr>, probe: impl FnOnce() -> io::Result<()>) {
        if self.0.load(Ordering::Relaxed) == 0 && addrs.iter().any(SocketAddr::is_ipv4) {
            if let Some(addr) = addrs.iter().find(|a| a.is_ipv6()) {
                self.observe(addr, &probe());
            }
        }
        if self.0.load(Ordering::Relaxed) == Self::UNSUPPORTED {
            addrs.retain(SocketAddr::is_ipv4);
        }
    }

    fn observe_race<T>(&self, addrs: &[SocketAddr], result: &io::Result<T>) {
        // A mixed race can finish on either family, in any order.
        if let Some(addr) = addrs.first().filter(|a| a.is_ipv6()) {
            if addrs.iter().all(SocketAddr::is_ipv6) { self.observe(addr, result); }
        }
    }
}

fn unsupported_family(error: &io::Error) -> bool {
    let code = error.raw_os_error();
    if cfg!(any(target_os = "linux", target_os = "android")) { code == Some(97) }
    else if cfg!(any(target_vendor = "apple", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd")) { code == Some(47) }
    else if cfg!(target_os = "windows") { code == Some(10047) }
    else { false }
}

/// How close an address is to the user, closest first (Private Network Access §2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AddressSpace {
    /// This machine and its link: loopback, "this network", link-local with the cloud metadata
    /// services.
    Local,
    /// Networks the public internet does not route to.
    Private,
    Public,
}

impl AddressSpace {
    pub fn of(ip: IpAddr) -> Self {
        if let Some(space) = SPACES.with_borrow(|classify| classify.as_ref().and_then(|classify| classify(ip))) {
            return space;
        }
        match ip {
            IpAddr::V4(ip) => Self::of_v4(ip),
            IpAddr::V6(ip) => Self::of_v6(ip),
        }
    }

    fn of_v4(ip: Ipv4Addr) -> Self {
        match ip.octets() {
            [0 | 127, ..] | [169, 254, ..] => Self::Local,
            // RFC 1918, shared address space (RFC 6598), protocol assignments (RFC 6890),
            // benchmarking (RFC 2544), multicast and reserved.
            [10, ..] | [172, 16..=31, ..] | [192, 168, ..] | [100, 64..=127, ..] | [192, 0, 0, _]
                | [198, 18 | 19, ..] | [224..=255, ..] => Self::Private,
            _ => Self::Public,
        }
    }

    fn of_v6(ip: Ipv6Addr) -> Self {
        let v4 = |high: u16, low: u16| Self::of_v4(Ipv4Addr::from(u32::from(high) << 16 | u32::from(low)));
        match ip.segments() {
            [0, 0, 0, 0, 0, 0, 0, 0 | 1] => Self::Local,
            // An IPv4 address in another notation: mapped, translated (RFC 6052), compatible, 6to4.
            [0, 0, 0, 0, 0, 0 | 0xffff, high, low] | [0, 0, 0, 0, 0xffff, 0, high, low]
                | [0x64, 0xff9b, 0, 0, 0, 0, high, low] | [0x2002, high, low, ..] => v4(high, low),
            [0xfe80..=0xfebf, ..] => Self::Local,
            // Unique local, the former site-local, multicast, local-use translation (RFC 8215), and
            // Teredo (RFC 4380), which tunnels to a machine behind a NAT.
            [0xfc00..=0xfdff | 0xfec0..=0xfeff | 0xff00..=0xffff, ..] | [0x64, 0xff9b, 1, ..] | [0x2001, 0, ..] => Self::Private,
            _ => Self::Public,
        }
    }
}

/// The policy error of a connection that was never tried: every address of the host is closer to
/// the user than what asks for it. Inside an [`io::Error`] of kind `PermissionDenied`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalNetworkBlocked {
    pub initiator: AddressSpace,
    pub target: AddressSpace,
}

impl std::fmt::Display for LocalNetworkBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "local network access refused: {:?} content may not reach a {:?} address", self.initiator, self.target)
    }
}
impl std::error::Error for LocalNetworkBlocked {}

impl LocalNetworkBlocked {
    /// The refusal inside `error`, if that is what it is.
    pub fn in_error(error: &io::Error) -> Option<Self> {
        error.get_ref()?.downcast_ref().copied()
    }
}

type Lookup = Rc<dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>>>;
type Classify = Rc<dyn Fn(IpAddr) -> Option<AddressSpace>>;

#[derive(Clone)]
struct TicketScope {
    cache: Arc<TlsSessionCache>,
    site: Option<Arc<crate::origin::SchemefulSite>>,
}

thread_local! {
    static TICKET_SCOPE: RefCell<Option<TicketScope>> = const { RefCell::new(None) };
    static INITIATOR: Cell<Option<AddressSpace>> = const { Cell::new(None) };
    static LOOKUP: RefCell<Option<Lookup>> = const { RefCell::new(None) };
    static SPACES: RefCell<Option<Classify>> = const { RefCell::new(None) };
}

/// A Web PKI handshake without a browser-issued partition cannot borrow
/// previous authentication from an arbitrary top-level site.
pub(crate) fn with_ticket_scope<R>(cache: Arc<TlsSessionCache>, f: impl FnOnce() -> R) -> R {
    scoped(Some(TicketScope { cache, site: None }), f)
}

pub(crate) fn with_site<R>(
    cache: Arc<TlsSessionCache>, site: Arc<crate::origin::SchemefulSite>, f: impl FnOnce() -> R,
) -> R {
    scoped(Some(TicketScope { cache, site: Some(site) }), f)
}

/// Whether the running code chose a resumption partition.
pub(crate) fn ticket_scoped() -> bool {
    TICKET_SCOPE.with_borrow(Option::is_some)
}

fn scoped<R>(scope: Option<TicketScope>, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<TicketScope>);
    impl Drop for Restore {
        fn drop(&mut self) { TICKET_SCOPE.set(self.0.take()); }
    }
    let _restore = Restore(TICKET_SCOPE.replace(scope));
    f()
}

/// A background upgrade inherits the caller's address and ticket restrictions.
/// A thread-local resolver cannot move to another thread.
pub(crate) struct DialPolicy {
    space: Option<AddressSpace>,
    tickets: Option<TicketScope>,
}

impl DialPolicy {
    pub(crate) fn capture() -> Option<Self> {
        LOOKUP.with_borrow(Option::is_none).then(|| Self { space: initiator(), tickets: TICKET_SCOPE.with_borrow(Option::clone) })
    }

    pub(crate) fn enter<R>(self, f: impl FnOnce() -> R) -> R {
        scoped(self.tickets, || match self.space {
            Some(space) => with_initiator(space, f),
            None => f(),
        })
    }
}

/// TCP and QUIC share verification policy. Different ALPN families must
/// never consume each other's single-use ticket, even on the same port.
pub(crate) fn session(
    host: &str, port: u16, cfg: &mut TlsClientConfig, tickets: &Arc<TlsSessionCache>, quic: bool,
) -> Option<(Arc<TlsSessionCache>, TlsSessionKey)> {
    let (cache, site) = if matches!(cfg.verify, makepad_os_net::tls13::TlsVerifyMode::WebPki { .. }) {
        cfg.resumption_ticket = None;
        let scope = TICKET_SCOPE.with_borrow(Option::clone)?;
        (scope.cache, scope.site)
    } else {
        if cfg.resumption_ticket.is_some() { return None; }
        (tickets.clone(), None)
    };
    let mut key = trust::session(host, port, cfg)?;
    if quic || site.is_some() {
        let domain = if quic { b"h3" } else { b"h2" };
        let site = site.as_deref().map_or("", crate::origin::SchemefulSite::as_str);
        key.verify_tag = makepad_os_net::crypto::sha256(&[domain.as_slice(), &key.verify_tag, site.as_bytes()].concat());
    }
    cfg.resumption_ticket = cache.take(&key);
    Some((cache, key))
}

/// Runs `f`, whose connections on this thread reach only addresses as far from the user as
/// `initiator` or further. Outside of any such call a transport connects wherever it is told to.
pub fn with_initiator<R>(initiator: AddressSpace, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<AddressSpace>);
    impl Drop for Restore {
        fn drop(&mut self) { INITIATOR.set(self.0); }
    }
    let _restore = Restore(INITIATOR.replace(Some(initiator)));
    f()
}

/// What [`with_initiator`] set for the running code.
pub(crate) fn initiator() -> Option<AddressSpace> {
    INITIATOR.get()
}

/// Runs `f` with `lookup` as this thread's name resolution, so that a test can let a name change
/// its answer.
#[doc(hidden)]
pub fn with_lookup<R>(lookup: impl Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + 'static, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Lookup>);
    impl Drop for Restore {
        fn drop(&mut self) { LOOKUP.set(self.0.take()); }
    }
    let _restore = Restore(LOOKUP.replace(Some(Rc::new(lookup))));
    f()
}

/// Runs `f` with `classify` deciding the address space of the addresses it names on this
/// thread, so that a test can put a loopback server on the public internet.
#[doc(hidden)]
pub fn with_peer_spaces<R>(classify: impl Fn(IpAddr) -> Option<AddressSpace> + 'static, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Classify>);
    impl Drop for Restore {
        fn drop(&mut self) { SPACES.set(self.0.take()); }
    }
    let _restore = Restore(SPACES.replace(Some(Rc::new(classify))));
    f()
}

mod dns;

pub(crate) fn lookup(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    lookup_until(host, port, None, None)
}

/// Those of `addrs` the running initiator may reach; an error when it may reach none.
pub(crate) fn admit(mut addrs: Vec<SocketAddr>) -> io::Result<Vec<SocketAddr>> {
    let Some(initiator) = initiator() else { return Ok(addrs) };
    let mut refused = None;
    addrs.retain(|addr| {
        let target = AddressSpace::of(addr.ip());
        if target < initiator { refused.get_or_insert(target); }
        target >= initiator
    });
    match refused {
        Some(target) if addrs.is_empty() => Err(io::Error::new(io::ErrorKind::PermissionDenied, LocalNetworkBlocked { initiator, target })),
        _ => Ok(addrs),
    }
}

/// The addresses of `host` that content of the address space `initiator` may reach. Connect to
/// these and not to the name, which may answer differently the next time.
pub fn reachable_addrs(host: &str, port: u16, initiator: AddressSpace) -> io::Result<Vec<SocketAddr>> {
    with_initiator(initiator, || admit(lookup(host, port)?))
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

const MAX_CERT_UNCOMPRESSED: usize = 256 << 10;

pub(crate) fn decompress_tls_cert(alg: u16, compressed: &[u8], uncompressed_len: usize) -> Option<Vec<u8>> {
    use brotli_decompressor::{BrotliDecompressStream, BrotliResult, BrotliState, StandardAlloc};
    if !(1..=MAX_CERT_UNCOMPRESSED).contains(&uncompressed_len) { return None; }
    match alg {
        1 => {
            let mut out = vec![0; uncompressed_len];
            let (used, written) = makepad_fast_inflate::zlib_decompress(compressed, &mut out).ok()?;
            (used == compressed.len() && written == uncompressed_len).then_some(out)
        }
        2 if !compressed.first().is_some_and(|b| b & 0x7f == 0x11) => {
            let mut out = vec![0; uncompressed_len];
            let mut state = BrotliState::new_strict(StandardAlloc::default(), StandardAlloc::default(), StandardAlloc::default());
            let (mut available_in, mut available_out) = (compressed.len(), out.len());
            let (mut input_offset, mut output_offset, mut total_out) = (0, 0, 0);
            let result = BrotliDecompressStream(
                &mut available_in, &mut input_offset, compressed,
                &mut available_out, &mut output_offset, &mut out, &mut total_out, &mut state,
            );
            (matches!(result, BrotliResult::ResultSuccess) && available_in == 0 && input_offset == compressed.len()
                && output_offset == uncompressed_len && available_out == 0 && total_out == uncompressed_len).then_some(out)
        }
        _ => None,
    }
}

pub(crate) fn apply_browser_tls_compress(cfg: &mut TlsClientConfig) {
    if cfg.cert_decompressor.is_none() {
        cfg.cert_compress_algs = match cfg.hello_profile {
            TlsHelloProfile::Safari => vec![1],
            TlsHelloProfile::Chromium => vec![2],
        };
        cfg.cert_decompressor = Some(decompress_tls_cert);
    }
}

pub(crate) fn tls_hello_profile(profile: crate::H2Profile) -> TlsHelloProfile {
    match profile {
        crate::H2Profile::Safari => TlsHelloProfile::Safari,
        crate::H2Profile::Chromium => TlsHelloProfile::Chromium,
    }
}

pub(crate) fn default_tls_config(host: &str, local_route: bool) -> TlsClientConfig {
    default_tls_config_for_profile(host, local_route, TlsHelloProfile::Safari)
}

/// The inspector pin applies to a local origin reached over a local route.
pub(crate) fn default_tls_config_for_profile(
    host: &str, local_route: bool, hello_profile: TlsHelloProfile,
) -> TlsClientConfig {
    let mut cfg = config_with_pin(host, local_route, || std::env::var("MAKEPAD_NATIVE_LOOPBACK_PIN_SHA256").ok());
    trust::configure(&mut cfg);
    cfg.hello_profile = hello_profile;
    apply_browser_tls_compress(&mut cfg);
    cfg
}

fn config_with_pin(host: &str, local_route: bool, read_pin: impl FnOnce() -> Option<String>) -> TlsClientConfig {
    if local_route && is_loopback_host(host) {
        if let Some(hex) = read_pin().filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())) {
            let mut pin = [0; 32];
            for (i, byte) in pin.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("two ASCII hex digits");
            }
            return TlsClientConfig::pinned(Some(host.into()), pin);
        }
    }
    TlsClientConfig::webpki(host)
}

/// A TCP socket whose blocking calls all end by one instant, while it has one.
pub(crate) struct Socket {
    tcp: TcpStream,
    until: Cell<Option<Instant>>,
}

impl Socket {
    fn left(&self) -> io::Result<Option<Duration>> {
        let Some(until) = self.until.get() else { return Ok(None) };
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() { Err(io::ErrorKind::TimedOut.into()) } else { Ok(Some(left)) }
    }

    fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> { unless_closed(self.tcp.set_read_timeout(t)) }
    fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> { unless_closed(self.tcp.set_write_timeout(t)) }
}

/// macOS refuses options with `EINVAL` on a socket that is closed both ways. No call on it waits
/// any more, and the next read or write says how it ended.
fn unless_closed(set: io::Result<()>) -> io::Result<()> {
    match set {
        Err(e) if e.kind() == io::ErrorKind::InvalidInput && e.raw_os_error().is_some() => Ok(()),
        set => set,
    }
}
impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let left @ Some(_) = self.left()? { self.set_read_timeout(left)?; }
        self.tcp.read(buf)
    }
}
impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let left @ Some(_) = self.left()? { self.set_write_timeout(left)?; }
        self.tcp.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> { self.tcp.flush() }
}

/// Where a connection goes, and what it may take and use on the way.
pub(crate) struct Dial<'a> {
    pub host: &'a str,
    pub port: u16,
    /// For the name lookup, the TCP connect and the TLS handshake together.
    pub timeout: Duration,
    /// The TLS sessions to resume, and where this connection's tickets go.
    pub tickets: &'a Arc<TlsSessionCache>,
    /// Takes the DNS, TCP and TLS phases.
    pub timing: Option<&'a mut ConnectTiming>,
    /// Ends the attempt at once, wherever it is.
    pub cancel: Option<&'a CancelToken>,
}

impl Dial<'_> {
    pub(crate) fn plain(mut self) -> io::Result<BrowserStream> {
        if crate::security_headers::preloaded(self.host) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "HSTS requires HTTPS"));
        }
        self.tcp(Instant::now().checked_add(self.timeout)).map(|tcp| BrowserStream::Plain(Socket { tcp, until: Cell::new(None) }))
    }

    /// TLS offering `protocols` in ALPN, under Web PKI or the local inspector pin.
    pub(crate) fn https(self, protocols: &[&[u8]], hello_profile: TlsHelloProfile) -> io::Result<BrowserStream> {
        let host = self.host;
        self.tls_with(|tcp| {
            let local = is_loopback_host(host) && tcp.peer_addr()?.ip().is_loopback();
            let mut cfg = match hello_profile {
                TlsHelloProfile::Safari => default_tls_config(host, local),
                TlsHelloProfile::Chromium => default_tls_config_for_profile(host, local, hello_profile),
            };
            cfg.alpn = protocols.iter().map(|p| p.to_vec()).collect();
            Ok(cfg)
        })
    }

    /// TLS 1.3 under `cfg` (its server name, verification and ALPN).
    pub(crate) fn tls(self, cfg: TlsClientConfig) -> io::Result<BrowserStream> {
        self.tls_with(|_| Ok(cfg))
    }

    fn tls_with(mut self, config: impl FnOnce(&TcpStream) -> io::Result<TlsClientConfig>) -> io::Result<BrowserStream> {
        let until = Instant::now().checked_add(self.timeout);
        let tcp = self.tcp(until)?;
        let mut cfg = config(&tcp)?;
        let web_pki = matches!(cfg.verify, makepad_os_net::tls13::TlsVerifyMode::WebPki { .. });
        let session = session(self.host, self.port, &mut cfg, self.tickets, false);
        let resuming = cfg.resumption_ticket.is_some();
        let mut random = [0u8; 96];
        os_random(&mut random)?;
        let started = self.timing.is_some().then(Instant::now);
        let _hook = match self.cancel {
            Some(cancel) => {
                let tcp = tcp.try_clone()?;
                Some(cancel.on_cancel(move || { let _ = tcp.shutdown(Shutdown::Both); }))
            }
            None => None,
        };
        cfg.aes128_gcm = makepad_network::makepad_os_tls::aes128_gcm_backend().or(cfg.aes128_gcm);
        cfg.aes256_gcm = makepad_web_net_aes::aes256_gcm().or(cfg.aes256_gcm);
        let tls = TlsStream::connect(Socket { tcp, until: Cell::new(until) }, cfg, &random).map_err(|e| timed_out(e, "TLS handshake timed out"))?;
        if web_pki && (!resuming || !tls.conn().peer_cert_chain_der().is_empty()) {
            trust::validate(tls.conn().peer_cert_chain_der())?;
        }
        if let (Some(timing), Some(started)) = (self.timing.take(), started) {
            timing.tls_us = micros(started.elapsed());
        }
        let stream = BrowserStream::PureTls13(tls, session);
        stream.set_deadline(None);
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        Ok(stream)
    }

    /// A TCP connection to whichever of the host's addresses answers first, with Nagle off
    /// (requests and HTTP/2 frames go out whole).
    fn tcp(&mut self, until: Option<Instant>) -> io::Result<TcpStream> {
        let started = Instant::now();
        let mut addrs = admit(lookup_until(self.host, self.port, until, self.cancel)?)?;
        IPV6.tcp_candidates(&mut addrs, || std::net::UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).map(drop));
        let addrs = interleave_families(addrs);
        if let Some(timing) = &mut self.timing {
            timing.dns_us = micros(started.elapsed());
        }
        let result = race(&addrs, until, self.cancel);
        IPV6.observe_race(&addrs, &result);
        let tcp = result?;
        tcp.set_nodelay(true)?;
        if let Some(timing) = &mut self.timing {
            timing.tcp_us = micros(started.elapsed()).saturating_sub(timing.dns_us);
        }
        Ok(tcp)
    }
}

/// `error` as a plain `TimedOut` that says what took too long, if that is what it is. A socket
/// timeout has another kind on every platform.
pub(crate) fn timed_out(error: io::Error, what: &'static str) -> io::Error {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => io::Error::new(io::ErrorKind::TimedOut, what),
        _ => error,
    }
}

pub(crate) enum BrowserStream {
    Plain(Socket),
    /// With the cache and the key its session tickets are kept under.
    PureTls13(TlsStream<Socket>, Option<(Arc<TlsSessionCache>, TlsSessionKey)>),
}

impl BrowserStream {
    pub(crate) fn peer_ip(&self) -> io::Result<std::net::IpAddr> {
        Ok(self.tcp().peer_addr()?.ip())
    }

    pub(crate) fn tls_info(&self) -> (u16, u16) {
        match self {
            Self::PureTls13(tls, _) => tls.conn().cipher_suite().map_or((0, 0), |s| (0x0304, s as u16)),
            Self::Plain(_) => (0, 0),
        }
    }

    #[cfg(test)]
    pub(crate) fn connect_plain(host: &str, port: u16, timeout: Duration) -> io::Result<Self> {
        Dial { host, port, timeout, tickets: &Arc::default(), timing: None, cancel: None }.plain()
    }

    /// The certificate the peer proved to hold in this handshake; `None` for plain TCP or a
    /// resumed session, which shows none.
    pub(crate) fn peer_leaf(&self) -> Option<&[u8]> {
        match self {
            Self::Plain(_) => None,
            Self::PureTls13(tls, _) => tls.conn().peer_cert_chain_der().first().map(Vec::as_slice),
        }
    }

    /// The protocol the server chose in ALPN; `None` for plain TCP or no ALPN.
    pub(crate) fn negotiated_alpn(&self) -> Option<&[u8]> {
        match self {
            Self::Plain(_) => None,
            Self::PureTls13(tls, _) => tls.conn().negotiated_alpn(),
        }
    }

    /// A second handle to the TCP socket, for readiness polling (`peek`) and non-blocking reads.
    pub(crate) fn try_clone_tcp(&self) -> io::Result<TcpStream> {
        self.tcp().try_clone()
    }

    /// Plaintext already decrypted and waiting to be read.
    pub(crate) fn buffered(&self) -> usize {
        match self {
            Self::Plain(_) => 0,
            Self::PureTls13(tls, _) => tls.buffered(),
        }
    }

    pub(crate) fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.socket().set_read_timeout(t)
    }

    pub(crate) fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.socket().set_write_timeout(t)
    }

    /// Until `until`, whatever was set before, every blocking call ends by it. Afterwards the
    /// timeouts of single calls are to be set again.
    pub(crate) fn set_deadline(&self, until: Option<Instant>) {
        self.socket().until.set(until);
    }

    fn store_tickets(tls: &mut TlsStream<Socket>, session: &Option<(Arc<TlsSessionCache>, TlsSessionKey)>) {
        let tickets = tls.take_session_tickets();
        if let Some((cache, key)) = session {
            for ticket in tickets { cache.put(key.clone(), ticket); }
        }
    }

    /// Sends close_notify when it can within `CLOSE_WAIT`, then shuts the socket both ways.
    pub(crate) fn shutdown(&mut self) {
        if let Self::PureTls13(tls, key) = self {
            Self::store_tickets(tls, key);
            let _ = tls.get_ref().tcp.set_write_timeout(Some(CLOSE_WAIT));
            let _ = tls.close();
        }
        let _ = self.tcp().shutdown(Shutdown::Both);
    }

    fn socket(&self) -> &Socket {
        match self {
            Self::Plain(socket) => socket,
            Self::PureTls13(tls, _) => tls.get_ref(),
        }
    }

    fn tcp(&self) -> &TcpStream {
        &self.socket().tcp
    }
}

impl Read for BrowserStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.read(buf),
            Self::PureTls13(tls, key) => {
                let read = tls.read(buf);
                Self::store_tickets(tls, key);
                read
            }
        }
    }
}

impl Write for BrowserStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.write(buf),
            Self::PureTls13(tls, _) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(tcp) => tcp.flush(),
            Self::PureTls13(tls, _) => tls.flush(),
        }
    }
}

/// `addrs` with the families alternating, starting with the first one's (RFC 8305 §4).
pub(crate) fn interleave_families(addrs: impl IntoIterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    let addrs: Vec<SocketAddr> = addrs.into_iter().collect();
    let Some(first_v6) = addrs.first().map(SocketAddr::is_ipv6) else { return addrs };
    let (mut same, mut other): (Vec<_>, Vec<_>) = addrs.into_iter().partition(|a| a.is_ipv6() == first_v6);
    let mut out = Vec::with_capacity(same.len() + other.len());
    same.reverse();
    other.reverse();
    while let Some(a) = same.pop() {
        out.push(a);
        out.extend(other.pop());
    }
    out.extend(other.into_iter().rev());
    out
}

/// The resolver hook is thread-local and deliberately never cached.
pub(crate) fn lookup_until(
    host: &str, port: u16, until: Option<Instant>, cancel: Option<&CancelToken>,
) -> io::Result<Vec<SocketAddr>> {
    if cancel.is_some_and(CancelToken::is_cancelled) { return Err(io::ErrorKind::Interrupted.into()); }
    if let Some(resolve) = LOOKUP.with_borrow(Option::clone) { return resolve(host, port); }
    if let Ok(ip) = host.parse::<IpAddr>() { return Ok(vec![SocketAddr::new(ip, port)]); }
    dns::lookup(host, port, until, cancel)
}

/// The first of `addrs`, all of them [`admit`]ted, to accept a connection by `until`. One that
/// connects after another has won is closed, as is any that does after `cancel` fired.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn race(addrs: &[SocketAddr], until: Option<Instant>, cancel: Option<&CancelToken>) -> io::Result<TcpStream> {
    let interrupt = cancel.map(|token| {
        let (stop, wake) = std::os::unix::net::UnixStream::pair()?;
        let guard = token.on_cancel(move || { let _ = wake.shutdown(Shutdown::Write); });
        Ok::<_, io::Error>((stop, guard))
    }).transpose()?;
    if cancel.is_some_and(CancelToken::is_cancelled) { return Err(io::ErrorKind::Interrupted.into()); }
    makepad_core_util::tcp::connect_race(addrs, ATTEMPT_DELAY, until, interrupt.as_ref().map(|(stop, _)| stop))
        .map_err(|e| timed_out(e, "connect timed out"))
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn race(addrs: &[SocketAddr], until: Option<Instant>, cancel: Option<&CancelToken>) -> io::Result<TcpStream> {
    let left = move || until.map_or(Duration::MAX, |until| until.saturating_duration_since(Instant::now()));
    let connect = move |addr: &SocketAddr| match left() {
        Duration::ZERO => Err(io::ErrorKind::TimedOut.into()),
        Duration::MAX => TcpStream::connect(addr),
        left => TcpStream::connect_timeout(addr, left),
    }.map_err(|e| timed_out(e, "connect timed out"));
    if let ([addr], None) = (addrs, cancel) { return connect(addr); }
    let (done, finished) = mpsc::channel();
    let _hook = cancel.map(|cancel| {
        let done = done.clone();
        cancel.on_cancel(move || { let _ = done.send(Err(io::ErrorKind::Interrupted.into())); })
    });
    let mut waiting = addrs.iter();
    let mut connecting = 0;
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no address for host");
    loop {
        if let Some(&addr) = waiting.next() {
            let done = done.clone();
            thread::Builder::new().name("tcp-connect".into()).spawn(move || { let _ = done.send(connect(&addr)); })?;
            connecting += 1;
        } else if connecting == 0 {
            return Err(last);
        }
        let wait = if waiting.len() == 0 { left() } else { left().min(ATTEMPT_DELAY) };
        let result = finished.recv_timeout(wait);
        if cancel.is_some_and(CancelToken::is_cancelled) { return Err(io::ErrorKind::Interrupted.into()); }
        match result {
            Ok(Ok(tcp)) => return Ok(tcp),
            Ok(Err(e)) => {
                connecting -= 1;
                last = e;
            }
            Err(_) if left().is_zero() => return Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out")),
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_net::tls13::TlsVerifyMode;

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple", target_os = "windows"))]
    #[test]
    fn unsupported_ipv6_is_skipped_across_tcp_and_quic() {
        let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, 443));
        let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, 443));
        let family_error = || Err::<(), _>(io::Error::from_raw_os_error(
            if cfg!(target_vendor = "apple") { 47 } else if cfg!(target_os = "windows") { 10047 } else { 97 }
        ));
        let ipv6 = Ipv6Support(AtomicU8::new(0));
        ipv6.observe(&v4, &family_error());
        ipv6.observe_race(&[v4, v6], &family_error());
        ipv6.observe_race(&[v6], &Err::<(), _>(io::ErrorKind::TimedOut.into()));
        assert!(ipv6.allows(&v6));
        let mut mixed = vec![v6, v4, v6];
        ipv6.tcp_candidates(&mut mixed, family_error);
        assert_eq!(mixed, [v4]);
        assert!(!ipv6.allows(&v6));
        assert!(ipv6.allows(&v4));
        let mut again = vec![v6, v4];
        ipv6.tcp_candidates(&mut again, || panic!("repeated IPv6 probe"));
        assert_eq!(again, [v4]);

        let ipv6 = Ipv6Support(AtomicU8::new(0));
        let mut single = vec![v6];
        ipv6.tcp_candidates(&mut single, || panic!("unnecessary IPv6 probe"));
        assert_eq!(single, [v6]);
        ipv6.observe_race(&single, &family_error());
        ipv6.tcp_candidates(&mut single, || panic!("repeated IPv6 probe"));
        assert!(single.is_empty());
    }

    #[test]
    fn client_disables_nagle_before_speaking_http_or_tls() -> io::Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut dial = Dial {
            host: "127.0.0.1", port: listener.local_addr()?.port(), timeout: Duration::from_secs(1),
            tickets: &Arc::default(), timing: None, cancel: None,
        };
        let socket = dial.tcp(Instant::now().checked_add(dial.timeout))?;
        assert!(socket.nodelay()?);
        Ok(())
    }

    #[test]
    fn webpki_tickets_survive_background_dials_only_for_the_same_context_site_and_protocol() {
        use makepad_os_net::tls13::{TlsCipherSuite, TlsSessionTicket};
        use crate::{NetworkContext, Url, origin::SchemefulSite};
        let site = |s| Arc::new(SchemefulSite::from_origin(&Url::parse(s).unwrap().origin()).unwrap());
        let owner = Arc::<NetworkContext>::default();
        let other = Arc::<NetworkContext>::default();
        let top = site("https://a.test/");
        let fallback = Arc::default();
        let config = || default_tls_config_for_profile("cdn.test", false, TlsHelloProfile::Chromium);
        let mut cfg = config();
        let mut second = config();
        let roots = |c: &TlsClientConfig| match &c.verify {
            TlsVerifyMode::WebPki { roots, .. } => Arc::as_ptr(roots),
            _ => panic!("a public host must use Web PKI"),
        };
        assert_eq!(roots(&cfg), roots(&second));
        assert!(session("cdn.test", 443, &mut cfg, &fallback, false).is_none());
        for quic in [false, true] {
            let (store, key) = owner.with_top_site(top.clone(), || session("cdn.test", 443, &mut cfg, &fallback, quic)).unwrap();
            assert!(Arc::ptr_eq(&store, &owner.tickets));
            store.put(key, TlsSessionTicket {
                ticket: vec![1, 2, 3], psk: makepad_os_net::tls13_verify::HashBuf::from_slice(&[42; 32]),
                suite: TlsCipherSuite::Aes128GcmSha256, age_add: 0, lifetime_secs: 300, received_at: Instant::now(), received_unix_ms: None, alpn: None,
            });
            for (context, site, protocol) in [(&other, top.clone(), quic), (&owner, site("https://b.test/"), quic), (&owner, top.clone(), !quic)] {
                context.with_top_site(site, || session("cdn.test", 443, &mut second, &fallback, protocol)).unwrap();
                assert!(second.resumption_ticket.is_none());
            }
            let dial = owner.with_top_site(top.clone(), DialPolicy::capture).unwrap();
            dial.enter(|| session("cdn.test", 443, &mut second, &fallback, quic)).unwrap();
            assert_eq!(second.resumption_ticket.take().unwrap().ticket, [1, 2, 3]);
            owner.with_top_site(top.clone(), || session("cdn.test", 443, &mut second, &fallback, quic)).unwrap();
            assert!(second.resumption_ticket.is_none());
        }
    }

    #[test]
    fn resolution_hook_bypasses_the_cache_and_can_change_its_answer() {
        let ip = Cell::new(0);
        with_lookup(move |_, port| {
            ip.set(ip.get() + 1);
            Ok(vec![SocketAddr::from(([127, 0, 0, ip.get()], port))])
        }, || {
            let resolve = || lookup_until("host.test", 443, Some(Instant::now() + Duration::from_secs(1)), None).unwrap();
            assert_eq!(resolve(), [SocketAddr::from(([127, 0, 0, 1], 443))]);
            assert_eq!(resolve(), [SocketAddr::from(([127, 0, 0, 2], 443))]);
            assert!(with_initiator(AddressSpace::Public, || admit(resolve())).is_err());
        });
    }

    #[test]
    fn browser_certificate_codecs_require_exact_input_and_output() {
        use makepad_os_net::tls13::{decompress_certificate, TlsError};
        let plain = b"hello\n";
        for (profile, alg, compressed) in [
            (TlsHelloProfile::Safari, 1u16, makepad_fast_inflate::zlib_compress(plain, 6)),
            (TlsHelloProfile::Chromium, 2, b"\x8f\x02\x80hello\n\x03".to_vec()),
        ] {
            let mut cfg = TlsClientConfig::insecure(None);
            cfg.hello_profile = profile;
            apply_browser_tls_compress(&mut cfg);
            assert_eq!(cfg.cert_compress_algs, [alg]);
            let message = |data: &[u8], len: usize| {
                let mut body = alg.to_be_bytes().to_vec();
                body.extend_from_slice(&(len as u32).to_be_bytes()[1..]);
                body.extend_from_slice(&(data.len() as u32).to_be_bytes()[1..]);
                body.extend_from_slice(data);
                body
            };
            let decode = |data: &[u8], len| decompress_certificate(&message(data, len), &cfg, MAX_CERT_UNCOMPRESSED);
            assert_eq!(decode(&compressed, plain.len()).unwrap(), plain);
            assert_eq!(decode(&compressed, plain.len() + 1), Err(TlsError::BadCertificate));
            assert_eq!(decode(&compressed, plain.len() - 1), Err(TlsError::BadCertificate));
            let mut trailing = compressed;
            trailing.push(0);
            assert_eq!(decode(&trailing, plain.len()), Err(TlsError::BadCertificate));
            assert_eq!(decode(&trailing, MAX_CERT_UNCOMPRESSED + 1), Err(TlsError::DecodeError));
        }
    }

    #[test]
    fn loopback_pin_ignored_for_non_loopback_hosts() {
        for (host, local) in [("example.test", true), ("localhost.example.test", true), ("localhost.", true),
            ("127.0.0.2", true), ("[::1]", true), ("localhost", false)] {
            let cfg = config_with_pin(host, local, || panic!("pin consulted for {host}, local route = {local}"));
            assert!(matches!(cfg.verify, TlsVerifyMode::WebPki { .. }));
        }
        for host in ["localhost", "LOCALhost", "127.0.0.1", "::1"] {
            let cfg = config_with_pin(host, true, || Some("aB".repeat(32)));
            assert_eq!(cfg.server_name.as_deref(), Some(host));
            assert!(matches!(cfg.verify, TlsVerifyMode::PinnedSha256(pin) if pin == [0xab; 32]));
        }
        for invalid in [None, Some("ab".repeat(31)), Some("zz".repeat(32)), Some("é".repeat(32))] {
            assert!(matches!(config_with_pin("localhost", true, || invalid).verify, TlsVerifyMode::WebPki { .. }));
        }
    }
}

/// Process-wide, immutable trust policy. A failed OS store read leaves the
/// embedded trust policy intact. Never accept peer-supplied trust anchors.
pub(crate) mod trust {
    use super::*;
    use makepad_os_net::{crypto::der_read, roots::RootStore, tls13::TlsVerifyMode, x509};
    use std::sync::OnceLock;

    static ROOTS: OnceLock<Option<Arc<RootStore>>> = OnceLock::new();

    pub(super) fn configure(cfg: &mut TlsClientConfig) {
        if let TlsVerifyMode::WebPki { roots, .. } = &mut cfg.verify {
            if let Some(system) = ROOTS.get_or_init(load) { *roots = system.clone(); }
        }
    }

    pub(super) fn session(host: &str, port: u16, cfg: &TlsClientConfig) -> Option<TlsSessionKey> {
        if let TlsVerifyMode::WebPki { roots, now_utc_secs } = &cfg.verify {
            if now_utc_secs.is_some() { return None; }
            let pki = crate::security_headers::BrowserPki::current();
            // The engine omits the chain on resumption. A live revocation
            // source or a stricter proof requirement needs a fresh chain.
            if pki.verifier.is_some() || pki.policy.require_ocsp || pki.policy.min_ct_logs != 0 { return None; }
            if ROOTS.get().and_then(Option::as_ref).is_some_and(|system| Arc::ptr_eq(system, roots)) {
                if !cfg.server_name.as_deref()?.eq_ignore_ascii_case(host) { return None; }
                return Some(TlsSessionKey {
                    host: host.to_ascii_lowercase(), port, profile: cfg.hello_profile,
                    verify_tag: makepad_os_net::crypto::sha256(b"browser process system roots v1"),
                });
            }
        }
        TlsSessionKey::for_config(host, port, cfg)
    }

    fn load() -> Option<Arc<RootStore>> {
        let mut roots = RootStore::empty();
        let mut import = |bytes: &[u8]| {
            if bytes.first() == Some(&0x30) { add_root(&mut roots, bytes); return; }
            let Ok(pem) = std::str::from_utf8(bytes) else { return };
            for part in pem.split("-----BEGIN CERTIFICATE-----").skip(1) {
                let Some((encoded, _)) = part.split_once("-----END CERTIFICATE-----") else { continue };
                let bytes: Vec<_> = encoded.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
                if let Ok(der) = makepad_base64::base64_decode(&bytes) { add_root(&mut roots, &der); }
            }
        };
        #[cfg(target_os = "linux")]
        for path in ["/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/cert.pem"] {
            if let Ok(pem) = std::fs::read(path) { import(&pem); break; }
        }
        #[cfg(target_os = "android")]
        for path in ["/apex/com.android.conscrypt/cacerts", "/system/etc/security/cacerts"] {
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    if let Ok(bytes) = std::fs::read(entry.path()) { import(&bytes); }
                }
                break;
            }
        }
        #[cfg(target_os = "macos")]
        if let Ok(output) = std::process::Command::new("/usr/bin/security")
            .args(["find-certificate", "-a", "-p", "/System/Library/Keychains/SystemRootCertificates.keychain"]).output() {
            if output.status.success() { import(&output.stdout); }
        }
        #[cfg(windows)]
        if let Ok(output) = std::process::Command::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command",
                r"Get-ChildItem Cert:\LocalMachine\Root | ForEach-Object { [Convert]::ToBase64String($_.RawData) }"]).output() {
            if output.status.success() {
                for line in output.stdout.split(|b| *b == b'\n') {
                    if let Ok(der) = makepad_base64::base64_decode(line.trim_ascii()) { import(&der); }
                }
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "android", windows)))]
        if let Ok(bytes) = std::fs::read("/etc/ssl/cert.pem") { import(&bytes); }
        (!roots.is_empty()).then(|| Arc::new(roots))
    }

    fn add_root(roots: &mut RootStore, der: &[u8]) {
        let Ok(cert) = x509::parse_cert(der) else { return };
        // RootStore keeps only subject and SPKI. Do not lose constraints
        // by promoting a restricted intermediate to a trust anchor.
        if cert.is_ca && cert.subject_der == cert.issuer_der && cert.eku_server_auth != Some(false)
            && (!cert.has_key_usage || cert.key_usage & x509::KEY_USAGE_KEY_CERT_SIGN != 0)
            && cert.path_len_constraint.is_none() && extension(cert.tbs_der, NAME_CONSTRAINTS) == Ok(None) {
            let _ = roots.add_cert_der(der);
        }
    }

    const NAME_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x1e];
    const TLS_FEATURE: &[u8] = &[0x2b, 6, 1, 5, 5, 7, 1, 24];
    const SCT: &[u8] = &[0x2b, 6, 1, 4, 1, 0xd6, 0x79, 2, 4, 2];

    fn take<'a>(input: &mut &'a [u8], tag: u8) -> Result<&'a [u8], ()> {
        let (actual, content, rest) = der_read(input).ok_or(())?;
        if actual != tag { return Err(()); }
        *input = rest;
        Ok(content)
    }

    fn exact(mut input: &[u8], tag: u8) -> Result<&[u8], ()> {
        let value = take(&mut input, tag)?;
        if !input.is_empty() { return Err(()); }
        Ok(value)
    }

    // Only descend into the explicit extensions field of the parsed TBS.
    fn extension<'a>(tbs: &'a [u8], oid: &[u8]) -> Result<Option<&'a [u8]>, ()> {
        let mut body = exact(tbs, 0x30)?;
        let mut found = None;
        while !body.is_empty() {
            let (tag, content, rest) = der_read(body).ok_or(())?;
            body = rest;
            if tag != 0xa3 { continue; }
            let mut list = exact(content, 0x30)?;
            while !list.is_empty() {
                let mut ext = take(&mut list, 0x30)?;
                if take(&mut ext, 6)? != oid { continue; }
                if ext.first() == Some(&1) { take(&mut ext, 1)?; }
                if found.replace(exact(ext, 4)?).is_some() { return Err(()); }
            }
        }
        Ok(found)
    }

    fn must_staple(value: &[u8]) -> Result<bool, ()> {
        let mut features = exact(value, 0x30)?;
        let mut required = false;
        while !features.is_empty() {
            required |= matches!(take(&mut features, 2)?, [5] | [17]);
        }
        Ok(required)
    }

    #[derive(Default)]
    struct Subtrees<'a> {
        dns: Vec<&'a str>,
        ip: Vec<(&'a [u8], &'a [u8])>,
    }

    impl<'a> Subtrees<'a> {
        fn parse(mut list: &'a [u8]) -> Result<Self, ()> {
            if list.is_empty() { return Err(()); }
            let mut result = Self::default();
            while !list.is_empty() {
                let base = take(&mut list, 0x30)?;
                let (tag, value, rest) = der_read(base).ok_or(())?;
                // RFC 5280 requires default minimum and absent maximum.
                if !rest.is_empty() { return Err(()); }
                match tag {
                    0x82 => {
                        let name = std::str::from_utf8(value).map_err(|_| ())?;
                        if name.strip_prefix('.').unwrap_or(name).split('.').any(|p|
                            p.is_empty() || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
                            return Err(());
                        }
                        result.dns.push(name);
                    }
                    0x87 if matches!(value.len(), 8 | 32) => {
                        let (network, mask) = value.split_at(value.len() / 2);
                        let mut zero = false;
                        for b in mask {
                            if (zero && *b != 0) || b.leading_ones() + b.trailing_zeros() != 8 { return Err(()); }
                            zero |= *b != 255;
                        }
                        result.ip.push((network, mask));
                    }
                    0x87 => return Err(()),
                    _ => {}
                }
            }
            Ok(result)
        }

        fn matches_ip(&self, address: &[u8]) -> bool {
            self.ip.iter().any(|(base, mask)| address.len() == base.len()
                && address.iter().zip(*base).zip(*mask).all(|((&a, &b), &m)| (a ^ b) & m == 0))
        }

        fn matches_dns(&self, dns: &str, excluded: bool) -> bool {
            let dns = dns.strip_suffix('.').unwrap_or(dns);
            self.dns.iter().any(|constraint| {
                let suffix = constraint.strip_prefix('.').unwrap_or(constraint);
                if dns.eq_ignore_ascii_case(suffix) { return !constraint.starts_with('.'); }
                if dns.len() > suffix.len() {
                    let i = dns.len() - suffix.len();
                    if dns.as_bytes()[i - 1] == b'.' && dns[i..].eq_ignore_ascii_case(suffix) { return true; }
                }
                // A wildcard must not hide an explicitly excluded child.
                excluded && !constraint.starts_with('.') && dns.strip_prefix("*.").is_some_and(|parent|
                    suffix.split_once('.').is_some_and(|(_, tail)| tail.eq_ignore_ascii_case(parent)))
            })
        }
    }

    #[derive(Default)]
    struct Constraints<'a> { permitted: Subtrees<'a>, excluded: Subtrees<'a> }

    impl<'a> Constraints<'a> {
        fn parse(value: &'a [u8]) -> Result<Self, ()> {
            let mut groups = exact(value, 0x30)?;
            if groups.is_empty() { return Err(()); }
            let mut result = Self::default();
            if groups.first() == Some(&0xa0) { result.permitted = Subtrees::parse(take(&mut groups, 0xa0)?)?; }
            if groups.first() == Some(&0xa1) { result.excluded = Subtrees::parse(take(&mut groups, 0xa1)?)?; }
            if !groups.is_empty() { return Err(()); }
            Ok(result)
        }

        fn allows_ip(&self, ip: &[u8]) -> bool {
            !self.excluded.matches_ip(ip) && (self.permitted.ip.is_empty() || self.permitted.matches_ip(ip))
        }

        fn allows_dns(&self, dns: &str) -> bool {
            dns.is_ascii() && !self.excluded.matches_dns(dns, true)
                && (self.permitted.dns.is_empty() || self.permitted.matches_dns(dns, false))
        }

        fn allows(&self, cert: &x509::ParsedCert<'_>) -> bool {
            cert.san_dns.iter().all(|d| self.allows_dns(d))
                && cert.san_ips.iter().all(|ip| self.allows_ip(ip))
                && cert.san_ipv6.iter().all(|ip| self.allows_ip(ip))
        }
    }

    fn check(chain: &[Vec<u8>]) -> Result<(), ()> {
        let leaf = x509::parse_cert(chain.first().ok_or(())?).map_err(|_| ())?;
        let pki = crate::security_headers::BrowserPki::current();
        let stapling = extension(leaf.tbs_der, TLS_FEATURE)?.map(must_staple).transpose()?.unwrap_or(false);
        let scts = extension(leaf.tbs_der, SCT)?.map(|s| exact(s, 4)).transpose()?;
        // TlsConn currently exports certificate DER only. A caller cannot
        // substitute a cached status for a mandatory in-handshake staple.
        if !pki.accepts_chain(chain, scts, None, stapling) { return Err(()); }

        // The engine can build a path from unordered intermediates. Propagate
        // constraints to descendants by issuer names, never by wire position.
        let intermediates: Vec<_> = chain[1..].iter().filter_map(|der| x509::parse_cert(der).ok()).collect();
        for issuer in &intermediates {
            let Some(data) = extension(issuer.tbs_der, NAME_CONSTRAINTS)? else { continue };
            let rules = Constraints::parse(data)?;
            if !rules.allows(&leaf) { return Err(()); }
            let mut names = std::collections::HashSet::from([issuer.subject_der]);
            let mut pending = vec![issuer.subject_der];
            while let Some(parent) = pending.pop() {
                for child in intermediates.iter().filter(|c| c.issuer_der == parent && c.subject_der != parent) {
                    if !rules.allows(child) { return Err(()); }
                    if names.insert(child.subject_der) { pending.push(child.subject_der); }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn validate(chain: &[Vec<u8>]) -> io::Result<()> {
        check(chain).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "certificate violates browser policy"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use makepad_os_net::crypto::der_tlv;

        #[test]
        fn name_constraints_cover_dns_ipv4_and_ipv6() {
            let subtree = |tag, bytes: &[u8]| der_tlv(0x30, &der_tlv(tag, bytes));
            let mut v6 = [0; 32];
            v6[..4].copy_from_slice(&[0x20, 1, 0x0d, 0xb8]);
            v6[16..20].fill(255);
            let permitted = der_tlv(0xa0, &[
                subtree(0x82, b"example.test"), subtree(0x87, &[192, 0, 2, 0, 255, 255, 255, 0]),
                subtree(0x87, &v6),
            ].concat());
            let excluded = der_tlv(0xa1, &[
                subtree(0x82, b"deny.example.test"), subtree(0x87, &[192, 0, 2, 128, 255, 255, 255, 128]),
            ].concat());
            let der = der_tlv(0x30, &[permitted, excluded].concat());
            let rules = Constraints::parse(&der).unwrap();
            assert!(rules.allows_dns("a.Example.test"));
            assert!(!rules.allows_dns("otherexample.test"));
            assert!(!rules.allows_dns("deny.example.test"));
            assert!(!rules.allows_dns("*.example.test"));
            assert!(rules.allows_ip(&[192, 0, 2, 127]));
            assert!(!rules.allows_ip(&[192, 0, 2, 128]));
            assert!(!rules.allows_ip(&[192, 0, 3, 1]));
            assert!(rules.allows_ip(&v6[..16]));
            v6[3] = 0xb9;
            assert!(!rules.allows_ip(&v6[..16]));
            assert!(Constraints::parse(&der_tlv(0x30, &der_tlv(0xa0, &subtree(0x87, &[0; 7])))).is_err());
            assert!(must_staple(&[0x30, 3, 2, 1, 5]).unwrap());
        }
    }
}
