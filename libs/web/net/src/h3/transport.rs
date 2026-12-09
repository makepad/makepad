//! HTTP/3 upgrade for `https` origins that advertise `h3` in `Alt-Svc` (RFC 7838, RFC 9114 §3.1.1).
//!
//! `AltSvcTransport` wraps the TCP transport. Every `https` response it sees updates its
//! `AltSvcCache`. A later request to an origin with a live `h3` alternative first tries QUIC with
//! a bounded handshake; a dial that fails or times out, or a GET or HEAD that fails before its
//! response head, marks the alternative broken for a while and goes over the wrapped
//! transport instead, so a blocked or silent UDP path never fails a request. Any other method
//! (a POST) goes out again only when the server provably never processed it: nothing was sent,
//! a GOAWAY left its stream out, or the stream was reset with `H3_REQUEST_REJECTED`.
//!
//! The alternative's name may resolve to several addresses: up to `MAX_CANDIDATES` are tried,
//! the families interleaved (RFC 8305 §4), each with its share of the handshake budget, so a
//! host whose IPv6 path drops UDP is still reached over IPv4 before the alternative is marked
//! broken. A certificate or protocol error ends the dial at once.
//!
//! One dial per origin publishes a multiplexed session. Its network worker owns the UDP
//! socket, polls before admitting streams, and drains outstanding responses after GOAWAY.
#![forbid(unsafe_code)]
use super::session::H3Session;
use super::{connect_or_fallback, AltSvcCache, Alternative, H3Connection};
use crate::quic::{QuicEndpoint, TlsClientConfig, TransportParams};
use crate::timing::{micros, ConnectTiming};
use crate::tls_stream::{default_tls_config_for_profile, interleave_families, is_loopback_host};
use makepad_os_net::tls13::{TlsHelloProfile, TlsSessionCache, TlsSessionKey};
use crate::{NetError, NetLimits, NetTiming, NetTransport, Origin, RawHttpRequest, RawHttpResponse};
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The TLS client config for the QUIC handshake to an origin host (its SNI and verification).
pub type TlsForHost = Box<dyn Fn(&str) -> TlsClientConfig + Send + Sync>;
/// The addresses of an alternative's host and port.
pub type Resolve = Box<dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync>;

/// The most addresses one dial tries.
const MAX_CANDIDATES: usize = 4;

/// How long a failed alternative is first skipped; each further failure doubles it, up to
/// `BROKEN_MAX` (RFC 7838 §2.4 leaves this to the client). A retry costs one bounded handshake,
/// never a failed request.
const BROKEN_FOR: Duration = Duration::from_secs(300);
const BROKEN_MAX: Duration = Duration::from_secs(48 * 3600);
#[derive(Default)]
struct OriginSlot {
    dialing: bool,
    session: Option<H3Session>,
}

// Clearing the dial flag and waking siblings also happens when the resolver or TLS callback unwinds.
struct DialGuard<'a> {
    sessions: &'a Mutex<HashMap<Origin, OriginSlot>>,
    ready: &'a Condvar,
    origin: &'a Origin,
}
impl Drop for DialGuard<'_> {
    fn drop(&mut self) {
        let mut slots = lock(self.sessions);
        if let Some(slot) = slots.get_mut(self.origin) {
            slot.dialing = false;
            if slot.session.is_none() { slots.remove(self.origin); }
        }
        self.ready.notify_all();
    }
}

/// Why an HTTP/3 attempt ended without a response.
enum Attempt {
    Unavailable,
    /// Nothing reached the server's application, or the request is safe to replay over TCP.
    Fallback(io::Error),
    /// The request may have taken effect; the error goes to the caller.
    Fatal(NetError),
}

pub struct AltSvcTransport<T: NetTransport> {
    pub inner: T,
    tls: Option<TlsForHost>,
    hello_profile: TlsHelloProfile,
    resolve: Resolve,
    /// The QUIC handshake budget before a request falls back.
    pub handshake_timeout: Duration,
    /// How long an HTTP/3 exchange may wait for its response to end.
    pub response_timeout: Duration,
    cache: Mutex<AltSvcCache>,
    /// Alternatives that failed: skipped until the instant, and how often they failed.
    broken: Mutex<HashMap<Origin, (Instant, u32)>>,
    sessions: Mutex<HashMap<Origin, OriginSlot>>,
    ready: Condvar,
    last_fallback: Mutex<Option<ErrorKind>>,
}

fn lock<V>(m: &Mutex<V>) -> MutexGuard<'_, V> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

pub(super) fn h3_session_cache() -> &'static TlsSessionCache {
    static CACHE: std::sync::OnceLock<TlsSessionCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(TlsSessionCache::new)
}

/// Requests that may go out again over TCP after reaching an HTTP/3 server, as the TCP pool
/// replays them on a dropped keep-alive connection.
fn replayable(method: &str) -> bool {
    matches!(method, "GET" | "HEAD")
}

impl<T: NetTransport> AltSvcTransport<T> {
    /// Use the TCP path's certificate policy. A local pin also requires a loopback alternative.
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            tls: None,
            hello_profile: TlsHelloProfile::Safari,
            resolve: Box::new(|host, port| Ok((host, port).to_socket_addrs()?.collect())),
            handshake_timeout: Duration::from_millis(1500),
            response_timeout: Duration::from_secs(30),
            cache: Mutex::default(),
            broken: Mutex::default(),
            sessions: Mutex::default(),
            ready: Condvar::new(),
            last_fallback: Mutex::default(),
        }
    }

    pub fn with_tls(inner: T, tls: impl Fn(&str) -> TlsClientConfig + Send + Sync + 'static) -> Self {
        Self { tls: Some(Box::new(tls)), ..Self::new(inner) }
    }

    pub fn with_tls_profile(mut self, profile: TlsHelloProfile) -> Self {
        self.hello_profile = profile;
        self
    }

    /// Resolves alternatives' host names with `resolve` instead of the system resolver.
    pub fn with_resolver(mut self, resolve: impl Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync + 'static) -> Self {
        self.resolve = Box::new(resolve);
        self
    }

    /// The live `h3` alternative a request to `origin` would try now, if any.
    pub fn alternative(&self, origin: &Origin) -> Option<Alternative> {
        if lock(&self.broken).get(origin).is_some_and(|(until, _)| Instant::now() < *until) {
            return None;
        }
        lock(&self.cache).get(origin, now_secs()).cloned()
    }

    /// Why the last HTTP/3 attempt fell back to the wrapped transport.
    pub fn last_fallback(&self) -> Option<ErrorKind> {
        *lock(&self.last_fallback)
    }

    fn record(&self, origin: &Origin, res: &RawHttpResponse) {
        for (name, value) in &res.headers {
            if name.eq_ignore_ascii_case("alt-svc") {
                lock(&self.cache).update(origin, value, now_secs());
            }
        }
    }

    fn mark_broken(&self, origin: &Origin, cause: io::ErrorKind) {
        let mut broken = lock(&self.broken);
        if broken.get(origin).is_some_and(|(until, _)| *until > Instant::now()) { return; }
        let failures = broken.get(origin).map_or(0, |b| b.1).saturating_add(1);
        let wait = BROKEN_FOR.saturating_mul(1 << (failures - 1).min(16)).min(BROKEN_MAX);
        broken.insert(origin.clone(), (Instant::now() + wait, failures));
        drop(broken);
        if crate::diag::diag_enabled() {
            crate::diag::emit(format_args!("h3-fallback origin={origin} cause={cause:?} broken_for={}s", wait.as_secs()));
        }
        let mut slots = lock(&self.sessions);
        if let Some(slot) = slots.get_mut(origin) {
            if let Some(session) = slot.session.take() { session.retire(); }
            if !slot.dialing { slots.remove(origin); }
        }
    }

    fn session(&self, origin: &Origin, host: &str, limits: &NetLimits, dial: Option<&mut ConnectTiming>)
        -> Result<(H3Session, bool), Attempt>
    {
        loop {
            let mut slots = lock(&self.sessions);
            let slot = slots.entry(origin.clone()).or_default();
            if let Some(session) = slot.session.as_ref().filter(|s| s.accepting()) {
                return Ok((session.clone(), true));
            }
            if slot.dialing {
                drop(self.ready.wait(slots).unwrap_or_else(|e| e.into_inner()));
                if self.alternative(origin).is_none() { return Err(Attempt::Unavailable); }
                continue;
            }
            slot.session = None;
            slot.dialing = true;
            drop(slots);
            let _guard = DialGuard { sessions: &self.sessions, ready: &self.ready, origin };
            let alt = self.alternative(origin).ok_or(Attempt::Unavailable)?;
            let Origin::Tuple { port, .. } = origin else { return Err(Attempt::Unavailable) };
            match self.dial(host, *port, &alt, limits, dial) {
                Ok(session) => {
                    let mut slots = lock(&self.sessions);
                    slots.get_mut(origin).expect("dial owns its slot").session = Some(session.clone());
                    return Ok((session, false));
                }
                Err(cause) => {
                    *lock(&self.last_fallback) = Some(cause.kind());
                    self.mark_broken(origin, cause.kind());
                    return Err(Attempt::Fallback(cause));
                }
            }
        }
    }

    /// A QUIC connection to the first of the alternative's addresses that completes the
    /// handshake, within `handshake_timeout` in all. `dial` takes the lookup and the QUIC
    /// handshake (which carries TLS 1.3; failed addresses included) apart.
    fn dial(&self, host: &str, port: u16, alt: &Alternative, limits: &NetLimits, dial: Option<&mut ConnectTiming>) -> io::Result<H3Session> {
        let name = alt.host.trim_start_matches('[').trim_end_matches(']');
        let started = dial.is_some().then(Instant::now);
        let mut addrs = interleave_families((self.resolve)(name, alt.port)?);
        addrs.truncate(MAX_CANDIDATES);
        let resolved = Instant::now();
        let conn = self.dial_addrs(host, port, is_loopback_host(name), &addrs, resolved + self.handshake_timeout, limits)?;
        if let (Some(dial), Some(started)) = (dial, started) {
            dial.dns_us = micros(resolved.duration_since(started));
            dial.tls_us = micros(resolved.elapsed());
        }
        Ok(conn)
    }

    fn dial_addrs(&self, host: &str, port: u16, local_name: bool, addrs: &[SocketAddr], deadline: Instant, limits: &NetLimits) -> io::Result<H3Session> {
        let mut last = io::Error::new(ErrorKind::NotFound, "no address for HTTP/3 alternative");
        for (i, &addr) in addrs.iter().enumerate() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            // The first address and the other family's get about half the budget each; later
            // ones share what is left. Never a zero timeout.
            let budget = (left / (addrs.len() - i).min(2) as u32).max(Duration::from_millis(1));
            let mut tls = self.tls.as_ref().map_or_else(
                || default_tls_config_for_profile(host, local_name && addr.ip().is_loopback(), self.hello_profile),
                |config| config(host),
            );
            let key = tls.resumption_ticket.is_none().then(|| TlsSessionKey::for_config(host, port, &tls)).flatten();
            if let Some(key) = &key { tls.resumption_ticket = h3_session_cache().take(key); }
            match self.dial_addr(tls, key, addr, budget, limits) {
                Ok(conn) => return Ok(conn),
                // The server answered and refused: another address of it would too.
                Err(e) if e.kind() == ErrorKind::InvalidData => return Err(e),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn dial_addr(&self, tls: TlsClientConfig, key: Option<TlsSessionKey>, addr: SocketAddr, budget: Duration, limits: &NetLimits) -> io::Result<H3Session> {
        let bind = if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
        let socket = UdpSocket::bind(bind)?;
        let mut ep = QuicEndpoint::client(socket, addr, tls, TransportParams::browser(), budget)?;
        while !connect_or_fallback(&mut ep).map_err(|f| f.cause)? {
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut h3 = H3Connection::browser(limits.clone());
        h3.start(ep.connection().ok_or(ErrorKind::NotConnected)?)?;
        H3Session::start(ep, h3, key)
    }

    fn attempt(
        &self, origin: &Origin, req: &RawHttpRequest, limits: &NetLimits,
        mut timing: Option<&mut NetTiming>,
    ) -> Result<RawHttpResponse, Attempt> {
        crate::http::validate_request(req, &crate::http::request_limits(limits)).map_err(Attempt::Fatal)?;
        let host = req.url.host().map(|h| h.to_string()).unwrap_or_default();
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let safe = replayable(&req.method);
        let mut retried = false;
        loop {
            let mut dial = ConnectTiming::default();
            let (session, reused) = self.session(origin, host, limits, timing.is_some().then_some(&mut dial))?;
            match session.exchange(req, limits, self.response_timeout, timing.as_deref_mut()) {
                Ok(response) => {
                    if let Some(timing) = timing { timing.set_connect(dial, reused); }
                    return Ok(response);
                }
                Err(e) if !e.head_received && (e.unprocessed || (safe && matches!(e.err, NetError::Io(_)))) => {
                    session.retire();
                    if !reused || retried { return Err(Attempt::Fallback(io_error(e.err))); }
                    retried = true;
                }
                Err(e) => return Err(Attempt::Fatal(e.err)),
            }
        }
    }
}

fn io_error(e: NetError) -> io::Error {
    match e {
        NetError::Io(e) => e,
        other => io::Error::other(other.to_string()),
    }
}

impl<T: NetTransport> AltSvcTransport<T> {
    /// HTTP/3 when the origin has a live alternative, else the wrapped transport. With `timing`
    /// the phases of whichever transport answered are reported, and no clock is read without.
    fn route(&self, req: &RawHttpRequest, limits: &NetLimits, mut timing: Option<&mut NetTiming>) -> Result<RawHttpResponse, NetError> {
        let inner = |timing: Option<&mut NetTiming>| match timing {
            Some(timing) => {
                let (res, measured) = self.inner.round_trip_timed(req, limits)?;
                *timing = measured;
                Ok(res)
            }
            None => self.inner.round_trip(req, limits),
        };
        if req.url.scheme() != "https" {
            return inner(timing);
        }
        let origin = req.url.origin();
        if self.alternative(&origin).is_some() {
            match self.attempt(&origin, req, limits, timing.as_deref_mut()) {
                Ok(res) => {
                    self.record(&origin, &res);
                    return Ok(res);
                }
                Err(Attempt::Fallback(cause)) => {
                    *lock(&self.last_fallback) = Some(cause.kind());
                    self.mark_broken(&origin, cause.kind());
                }
                Err(Attempt::Unavailable) => {}
                Err(Attempt::Fatal(e)) => return Err(e),
            }
        }
        let res = inner(timing)?;
        self.record(&origin, &res);
        Ok(res)
    }
}

impl<T: NetTransport> NetTransport for AltSvcTransport<T> {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.route(req, limits, None)
    }

    fn round_trip_timed(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<(RawHttpResponse, NetTiming), NetError> {
        let started = Instant::now();
        let mut timing = NetTiming::default();
        let res = self.route(req, limits, Some(&mut timing))?;
        // A failed HTTP/3 attempt before a TCP answer is part of what the request waited.
        timing.total_us = micros(started.elapsed());
        Ok((res, timing))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h3::{client::H3_REQUEST_REJECTED, frame::GOAWAY, H3Event};
    use crate::quic::TlsServerConfig;
    use crate::{MockTransport, Url};
    use makepad_os_net::crypto::{build_p256_x509_cert, p256_key_from_secret, sha256};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    use std::sync::Arc;
    use std::thread::JoinHandle;

    /// What a loopback HTTP/3 server does with every request.
    #[derive(Clone, Copy)]
    enum Serve {
        Answer(&'static [u8]),
        ValidationCases,
        /// Resets the request stream with this code as soon as the request head arrives.
        Reset(u64),
    }

    #[derive(Default)]
    struct Flags {
        stop: AtomicBool,
        /// Set by a test: send a GOAWAY that leaves every further request out.
        goaway: AtomicBool,
        goaway_sent: AtomicBool,
        requests: AtomicUsize,
    }

    type Server = (SocketAddr, Arc<Flags>, JoinHandle<io::Result<()>>);

    fn identity() -> (TlsClientConfig, TlsServerConfig) {
        let key = p256_key_from_secret(&[7; 32]).unwrap();
        let cert = build_p256_x509_cert(&key, "localhost", None);
        (TlsClientConfig::pinned(Some("localhost".into()), sha256(&cert)), TlsServerConfig { cert_der: cert, key_x963: key })
    }

    /// A one-connection HTTP/3 server on loopback.
    fn server(serve: Serve) -> io::Result<Server> {
        let mut ep = QuicEndpoint::server(UdpSocket::bind("127.0.0.1:0")?, identity().1, Default::default(), Duration::from_secs(5))?;
        let addr = ep.local_addr()?;
        let flags = Arc::new(Flags::default());
        let f = flags.clone();
        let thread = std::thread::spawn(move || -> io::Result<()> {
            let mut settings = crate::h3::H3SettingsConfig::webtransport();
            if matches!(serve, Serve::ValidationCases) {
                settings.max_field_section_size = Some(256);
            }
            let mut h3 = H3Connection::with_settings(NetLimits::default(), settings);
            let mut announced = false;
            while !f.stop.load(Relaxed) {
                ep.poll()?;
                if let Some(c) = ep.connection().filter(|c| c.connected()) {
                    h3.start(c)?;
                    h3.poll(c)?;
                    while let Some(event) = h3.next_event() {
                        match (event, serve) {
                            (H3Event::Headers { id, .. }, Serve::Reset(code)) => {
                                f.requests.fetch_add(1, Relaxed);
                                c.reset_stream(id, code)?;
                                c.stop_sending(id, code)?;
                            }
                            (H3Event::Headers { id, fields }, Serve::ValidationCases) => {
                                use crate::h3::{frame, qpack};
                                f.requests.fetch_add(1, Relaxed);
                                let path = fields.iter().find(|(k, _)| k == ":path").unwrap().1.as_str();
                                match path {
                                    "/bad-204" => {
                                        let fields = vec![(":status".into(), "204".into()), ("content-length".into(), "5".into())];
                                        let block = qpack::encode(&fields).map_err(io::Error::other)?;
                                        c.send_stream(id, &frame::encode(frame::HEADERS, &block)?, true)?;
                                    }
                                    "/many-headers" => {
                                        let extra = (0..4).map(|i| (format!("x-{i}"), "a".into())).collect();
                                        h3.respond(c, id, 200, &extra, true)?;
                                    }
                                    "/huge-header" => {
                                        h3.respond(c, id, 200, &vec![("x-huge".into(), "0123456789".repeat(60))], true)?;
                                    }
                                    _ => {
                                        h3.respond(c, id, 200, &vec![], false)?;
                                        h3.data(c, id, if path == "/ok" { b"healthy" } else { b"ok" }, true)?;
                                    }
                                }
                            }
                            (H3Event::Finished(id), Serve::Answer(body)) => {
                                f.requests.fetch_add(1, Relaxed);
                                h3.respond(c, id, 200, &vec![("content-length".into(), body.len().to_string())], false)?;
                                h3.data(c, id, body, true)?;
                            }
                            _ => {}
                        }
                    }
                    if f.goaway.load(Relaxed) && !announced {
                        announced = true;
                        // Stream 0 was answered: every later request (4, 8, ...) is left out.
                        h3.control_id(c, GOAWAY, 4)?;
                        ep.poll()?;
                        f.goaway_sent.store(true, Relaxed);
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        });
        Ok((addr, flags, thread))
    }

    fn request(method: &str, path: &str) -> RawHttpRequest {
        let body = if method == "POST" { b"consent=1".to_vec() } else { vec![] };
        RawHttpRequest { method: method.into(), url: Url::parse(&format!("https://localhost{path}")).unwrap(), headers: vec![], body }
    }

    #[test]
    fn chromium_profile_propagates_to_tcp_and_quic_tls_client_hello() -> io::Result<()> {
        use crate::quic::{crypto::initial_keys, wire::{Frame, Header, Kind}};
        use crate::{H2Profile, TcpTransport};
        use std::{io::Read, net::TcpListener};

        fn vector<'a>(input: &mut &'a [u8], width: usize) -> &'a [u8] {
            let (len, rest) = input.split_at(width);
            let n = len.iter().fold(0usize, |n, &b| (n << 8) | usize::from(b));
            let (value, rest) = rest.split_at(n);
            *input = rest;
            value
        }

        fn check_hello(mut input: &[u8], suites: &[u16], alg: u8) {
            assert_eq!(input[0], 1, "ClientHello");
            input = &input[1..];
            let mut hello = vector(&mut input, 3);
            assert!(input.is_empty());
            hello = &hello[34..]; // legacy version and random
            vector(&mut hello, 1); // legacy session ID
            let offered: Vec<_> = vector(&mut hello, 2).chunks_exact(2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]])).collect();
            assert_eq!(offered[0] & 0x0f0f, 0x0a0a);
            assert!(offered[1..].starts_with(suites), "wire suites {offered:x?}");
            vector(&mut hello, 1); // compression methods
            let mut extensions = vector(&mut hello, 2);
            let mut compression = None;
            while !extensions.is_empty() {
                let id = u16::from_be_bytes([extensions[0], extensions[1]]);
                extensions = &extensions[2..];
                let data = vector(&mut extensions, 2);
                if id == 27 { assert!(compression.replace(data).is_none()); }
            }
            assert_eq!(compression, Some([2, 0, alg].as_slice()));
        }

        for (h2, tls, alg, suites) in [
            (H2Profile::Safari, TlsHelloProfile::Safari, 1, [0xc02c, 0xc02b]),
            (H2Profile::Chromium, TlsHelloProfile::Chromium, 2, [0xc02b, 0xc02f]),
        ] {
            let profile = crate::tls_stream::tls_hello_profile(h2);
            let cfg = default_tls_config_for_profile("example.test", false, profile);
            assert_eq!(cfg.hello_profile, tls);
            assert_eq!(cfg.cert_compress_algs, [u16::from(alg)]);

            let listener = TcpListener::bind("127.0.0.1:0")?;
            let mut req = request("GET", "/");
            req.url = Url::parse(&format!("https://{}/", listener.local_addr()?)).unwrap();
            let capture = std::thread::spawn(move || -> io::Result<Vec<u8>> {
                let (mut socket, _) = listener.accept()?;
                socket.set_read_timeout(Some(Duration::from_secs(2)))?;
                let mut header = [0; 5];
                socket.read_exact(&mut header)?;
                assert_eq!(header[0], 22);
                let mut record = vec![0; u16::from_be_bytes([header[3], header[4]]) as usize];
                socket.read_exact(&mut record)?;
                Ok(record)
            });
            let tcp = TcpTransport::default().with_h2_profile(h2);
            assert!(tcp.round_trip(&req, &NetLimits::default()).is_err());
            check_hello(&capture.join().unwrap()?, &[0x1301, 0x1302, 0x1303, suites[0], suites[1]], alg);

            let socket = UdpSocket::bind("127.0.0.1:0")?;
            socket.set_read_timeout(Some(Duration::from_secs(2)))?;
            let transport = AltSvcTransport::new(MockTransport::default()).with_tls_profile(profile);
            let deadline = Instant::now() + Duration::from_millis(100);
            assert!(transport.dial_addrs("example.test", 443, true, &[socket.local_addr()?], deadline, &NetLimits::default()).is_err());
            let mut packet = [0; 2048];
            let n = socket.recv(&mut packet)?;
            let header = Header::parse(&packet[..n], 0)?;
            assert_eq!(header.kind, Kind::Initial);
            let (_, _, plain) = initial_keys(header.dcid).0.open(&packet[..header.packet_len], header.pn_offset, 0)?;
            let mut frames = plain.as_slice();
            let hello = loop {
                if let Frame::Crypto { offset: 0, data } = Frame::decode(&mut frames)? { break data; }
            };
            check_hello(&hello, &[0x1301, 0x1302, 0x1303], alg);
        }
        Ok(())
    }

    /// A transport whose TCP side answers `routes` (the first with an `Alt-Svc`) and whose
    /// n-th HTTP/3 dial goes to the n-th of `servers`. Returns it with the count of dials.
    fn transport(routes: &[(&str, &str, &'static [u8])], servers: &[&Server]) -> (AltSvcTransport<MockTransport>, Arc<AtomicUsize>) {
        let mut mock = MockTransport::default();
        for (i, (method, path, body)) in routes.iter().enumerate() {
            let mut res = RawHttpResponse::new(200, body.to_vec());
            if i == 0 {
                res.headers = vec![("alt-svc".into(), "h3=\":443\"; ma=60".into())];
            }
            mock.insert(method, &request(method, path).url, res);
        }
        let addrs: Vec<SocketAddr> = servers.iter().map(|s| s.0).collect();
        let dials = Arc::new(AtomicUsize::new(0));
        let count = dials.clone();
        let cfg = identity().0;
        let mut t = AltSvcTransport::with_tls(mock, move |_| cfg.clone()).with_resolver(move |_, _| {
            addrs.get(count.fetch_add(1, Relaxed)).map(|a| vec![*a]).ok_or_else(|| ErrorKind::NotFound.into())
        });
        t.handshake_timeout = Duration::from_secs(2);
        (t, dials)
    }

    fn stop(servers: Vec<Server>) -> io::Result<()> {
        for (_, flags, _) in &servers {
            flags.stop.store(true, Relaxed);
        }
        servers.into_iter().try_for_each(|(_, _, thread)| thread.join().unwrap())
    }

    #[test]
    fn h3_post_multiplexes_on_live_session_and_falls_back_on_request_rejected() -> io::Result<()> {
        let limits = NetLimits::default();
        let origin = request("GET", "/").url.origin();
        let (a, b) = (server(Serve::Answer(b"over h3"))?, server(Serve::Reset(H3_REQUEST_REJECTED))?);
        let (t, dials) = transport(&[("GET", "/first", b"over tcp"), ("POST", "/save", b"saved over tcp")], &[&a]);
        t.round_trip(&request("GET", "/first"), &limits).map_err(io::Error::other)?;
        let second = t.round_trip(&request("GET", "/second"), &limits).map_err(io::Error::other)?;
        assert_eq!((second.body.as_slice(), dials.load(Relaxed)), (b"over h3".as_slice(), 1), "the GET goes over HTTP/3 and leaves its connection idle");
        let saved = t.round_trip(&request("POST", "/save"), &limits).map_err(io::Error::other)?;
        assert_eq!(saved.body, b"over h3");
        assert_eq!((dials.load(Relaxed), a.1.requests.load(Relaxed)), (1, 2), "POST reused the live GET connection");

        let (t, dials) = transport(&[("GET", "/first", b"over tcp"), ("POST", "/save", b"saved over tcp")], &[&b]);
        t.round_trip(&request("GET", "/first"), &limits).map_err(io::Error::other)?;
        let saved = t.round_trip(&request("POST", "/save"), &limits).map_err(io::Error::other)?;
        assert_eq!(saved.body, b"saved over tcp", "a rejected POST falls back");
        assert_eq!((dials.load(Relaxed), b.1.requests.load(Relaxed)), (1, 1));
        assert_eq!(t.last_fallback(), Some(ErrorKind::ConnectionReset));
        assert!(t.alternative(&origin).is_none(), "the rejecting alternative is skipped for a while");
        assert_eq!(t.inner.requests().iter().filter(|r| r.method == "POST").count(), 1, "the POST went out once over TCP");

        // Reset with any other code, the POST may have taken effect: it fails and is not replayed.
        let c = server(Serve::Reset(0x0102))?;
        let (t, dials) = transport(&[("GET", "/first", b"over tcp"), ("POST", "/save", b"saved over tcp")], &[&c]);
        t.round_trip(&request("GET", "/first"), &limits).map_err(io::Error::other)?;
        let failed = t.round_trip(&request("POST", "/save"), &limits);
        assert!(matches!(&failed, Err(NetError::Io(e)) if e.kind() == ErrorKind::ConnectionReset), "an ordinary reset fails the POST: {failed:?}");
        assert_eq!((dials.load(Relaxed), c.1.requests.load(Relaxed)), (1, 1));
        assert!(t.inner.requests().iter().all(|r| r.method != "POST"), "the POST was not replayed over TCP");
        assert!(t.alternative(&origin).is_some(), "a failed POST does not mark the alternative broken");
        stop(vec![a, b, c])
    }

    #[test]
    fn response_limit_and_invalid_request_preserve_live_session() -> io::Result<()> {
        let a = server(Serve::Answer(b"content"))?;
        let (t, dials) = transport(&[("GET", "/first", b"seed")], &[&a]);
        let limits = NetLimits::default();
        t.round_trip(&request("GET", "/first"), &limits).map_err(io::Error::other)?;
        let small = NetLimits { max_body_bytes: 3, ..limits.clone() };
        assert!(matches!(t.round_trip(&request("GET", "/oversize"), &small), Err(NetError::ResponseTooLarge)));
        assert!(matches!(t.round_trip(&request("bad method", "/invalid"), &limits), Err(NetError::InvalidHttp(_))));
        let next = t.round_trip(&request("GET", "/next"), &limits).map_err(io::Error::other)?;
        assert_eq!(next.body, b"content");
        assert_eq!((dials.load(Relaxed), a.1.requests.load(Relaxed)), (1, 2));
        stop(vec![a])
    }

    #[test]
    fn h3_take_idle_drains_goaway_before_reuse() -> io::Result<()> {
        let limits = NetLimits::default();
        let (a, b) = (server(Serve::Answer(b"from a"))?, server(Serve::Answer(b"from b"))?);
        let (t, dials) = transport(&[("GET", "/first", b"over tcp")], &[&a, &b]);
        t.round_trip(&request("GET", "/first"), &limits).map_err(io::Error::other)?;
        let second = t.round_trip(&request("GET", "/second"), &limits).map_err(io::Error::other)?;
        assert_eq!(second.body, b"from a");
        // The GOAWAY reaches the idle connection's socket while nothing reads it.
        a.1.goaway.store(true, Relaxed);
        let waited = Instant::now();
        while !a.1.goaway_sent.load(Relaxed) {
            assert!(waited.elapsed() < Duration::from_secs(5), "the server sends its GOAWAY");
            std::thread::sleep(Duration::from_millis(1));
        }
        let third = t.round_trip(&request("GET", "/third"), &limits).map_err(io::Error::other)?;
        assert_eq!(third.body, b"from b", "the request went to a new connection");
        assert_eq!(dials.load(Relaxed), 2, "the idle connection was read, found going away and not reused");
        assert_eq!(a.1.requests.load(Relaxed), 1, "the connection going away never saw the third request");
        assert_eq!((t.last_fallback(), t.inner.requests().len()), (None, 1), "nothing fell back to TCP");
        // The new connection has no GOAWAY: the next GET reuses it.
        let fourth = t.round_trip(&request("GET", "/fourth"), &limits).map_err(io::Error::other)?;
        assert_eq!((fourth.body.as_slice(), dials.load(Relaxed)), (b"from b".as_slice(), 2), "a healthy idle connection is reused");
        stop(vec![a, b])
    }

    fn assert_session_reused(
        t: &AltSvcTransport<MockTransport>, dials: &AtomicUsize, limits: &NetLimits,
        path: &str, body: &[u8],
    ) -> io::Result<()> {
        let req = request("GET", path);
        let res = t.round_trip(&req, limits).map_err(io::Error::other)?;
        assert_eq!((res.status, res.body.as_slice()), (200, body));
        assert_eq!(dials.load(Relaxed), 1);
        assert!(t.alternative(&req.url.origin()).is_some());
        assert_eq!((t.last_fallback(), t.inner.requests().len()), (None, 1));
        Ok(())
    }

    #[test]
    fn h3_local_message_error_surfaces_invalid_http_and_keeps_session_not_broken() -> io::Result<()> {
        let a = server(Serve::ValidationCases)?;
        let (t, dials) = transport(&[("GET", "/seed", b"seed")], &[&a]);
        let limits = NetLimits::default();
        t.round_trip(&request("GET", "/seed"), &limits).map_err(io::Error::other)?;
        let bad = t.round_trip(&request("GET", "/bad-204"), &limits);
        assert!(matches!(bad, Err(NetError::InvalidHttp("forbidden content-length"))), "{bad:?}");
        assert_session_reused(&t, &dials, &limits, "/ok", b"healthy")?;
        stop(vec![a])
    }

    #[test]
    fn h3_request_and_response_header_limits_preserve_live_session() -> io::Result<()> {
        let a = server(Serve::ValidationCases)?;
        let (t, dials) = transport(&[("GET", "/seed", b"seed")], &[&a]);
        let limits = NetLimits { max_headers: 4, max_head_bytes: 256, ..NetLimits::default() };
        t.round_trip(&request("GET", "/seed"), &limits).map_err(io::Error::other)?;
        assert_session_reused(&t, &dials, &limits, "/warm", b"ok")?;
        for method in ["GET", "POST"] {
            let mut req = request(method, "/big");
            req.headers.push(("x-big".into(), "a".repeat(300)));
            let result = t.round_trip(&req, &limits);
            assert!(matches!(result, Err(NetError::HeadersTooLarge)), "{method}: {result:?}");
        }
        let mut ctrl = request("GET", "/ctrl");
        ctrl.headers.push(("x-ctrl".into(), "\x01".into()));
        for req in [request("CONNECT", "/tunnel"), ctrl] {
            let result = t.round_trip(&req, &limits);
            assert!(matches!(result, Err(NetError::InvalidHttp(_))), "{result:?}");
        }
        assert_eq!(a.1.requests.load(Relaxed), 1, "local validation kept all four requests off the wire");
        assert_session_reused(&t, &dials, &limits, "/after", b"ok")?;
        for path in ["/many-headers", "/huge-header"] {
            let result = t.round_trip(&request("GET", path), &limits);
            assert!(matches!(result, Err(NetError::HeadersTooLarge)), "{path}: {result:?}");
        }
        assert_session_reused(&t, &dials, &limits, "/ok", b"healthy")?;
        stop(vec![a])
    }

}
